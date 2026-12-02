//! The web interface: a small HTTP server for the home network, so backups and restores
//! happen in a browser instead of with CLI flags.
//!
//! Security model (see README): the server's disk only ever holds ciphertext; anyone on the
//! network needs the login password; traffic is plain HTTP, so the network itself must be
//! trusted.

mod assets;
mod auth;
mod upload;

use crate::{backup, constants, ctx::CancelToken, space, Result};
use auth::{Auth, ConfigFile, Refused};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path as UrlPath, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::TryStreamExt;
use hyper_util::rt::{TokioIo, TokioTimer};
use rand::{rngs::OsRng, RngCore};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    fs, io,
    net::{IpAddr, SocketAddr},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::io::{StreamReader, SyncIoBridge};

pub use auth::set_password;

/// Connections served at once; more wait in the kernel's backlog.
const MAX_CONNECTIONS: usize = 64;
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const COOKIE: &str = "ys_session";
/// The header every state-changing request must carry (forms on other sites can't set it).
const CSRF_HEADER: &str = "x-requested-with";
const CSRF_VALUE: &str = "youtube-storage";

/// The state directory: `$STATE_DIRECTORY` under systemd, else
/// `$XDG_DATA_HOME/youtube-storage` or `~/.local/share/youtube-storage`. Created owner-only.
pub fn state_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("STATE_DIRECTORY") {
        Some(dir) => PathBuf::from(dir),
        None => match std::env::var_os("XDG_DATA_HOME") {
            Some(data) => PathBuf::from(data).join("youtube-storage"),
            None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?)
                .join(".local/share/youtube-storage"),
        },
    };
    private_dir(&dir)?;
    Ok(dir)
}

/// Create `dir` (mode 0700) if needed, and refuse one others can read.
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mode = fs::metadata(dir)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{dir:?} is readable by other users (mode {:o}); run `chmod 700` on it",
            mode & 0o777
        )
        .into());
    }
    Ok(())
}

/// How long an upload waits for the backup that uses it.
const UPLOAD_KEPT: Duration = Duration::from_secs(3600);

struct Pending {
    #[allow(dead_code)] // Encoded by backup jobs, next commit.
    staged: upload::Staged,
    created: Instant,
}

struct Inner {
    auth: Auth,
    hostname: String,
    /// Encrypted temporary files go here.
    tmp: PathBuf,
    uploads: Mutex<HashMap<String, Pending>>,
}

#[derive(Clone)]
struct App(Arc<Inner>);

/// Run the web interface until SIGINT or SIGTERM.
pub fn serve(listen: SocketAddr) -> Result<()> {
    // Keep other users (and core dumps) out of this process's memory, which holds keys.
    let _ = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable);
    let state = state_dir()?;
    let config_path = state.join("config.json");
    let config = ConfigFile::load(&config_path)?;
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .unwrap_or_default();
    let tmp = state.join("tmp");
    private_dir(&tmp)?;
    let app = App(Arc::new(Inner {
        auth: Auth::new(config_path, config),
        hostname,
        tmp,
        uploads: Mutex::new(HashMap::new()),
    }));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(listen, app))
}

fn router(app: App) -> Router {
    Router::new()
        .route("/", get(assets::index))
        .route("/app.js", get(assets::script))
        .route("/style.css", get(assets::style))
        .route("/api/session", get(session))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/password", post(change_password))
        .route(
            "/api/uploads",
            post(upload_backup).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/uploads/{id}", axum::routing::delete(discard_upload))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

async fn run(listen: SocketAddr, app: App) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|error| format!("Cannot listen on {listen}: {error}"))?;
    eprintln!("Web interface on http://{}", listener.local_addr()?);
    let router = router(app);
    let connections = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        let permit = tokio::select! {
            permit = connections.clone().acquire_owned() => permit?,
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
        };
        let (stream, _) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => continue,
            },
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
        };
        let service = hyper_util::service::TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_TIMEOUT)
                .serve_connection(TokioIo::new(stream), service)
                .await;
            drop(permit);
        });
    }
    eprintln!("Stopping");
    Ok(())
}

/// The host part of a Host header (no port, no brackets).
fn host_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    }
}

/// Only names this machine is reached by: IP addresses, localhost, its own name (also with
/// .local), and names from the settings file. This stops DNS-rebinding pages elsewhere.
fn host_allowed(host: &str, hostname: &str, extra: &[String]) -> bool {
    let name = host_name(host);
    let own = !hostname.is_empty()
        && (name.eq_ignore_ascii_case(hostname)
            || name.eq_ignore_ascii_case(&format!("{hostname}.local")));
    name.parse::<IpAddr>().is_ok()
        || name.eq_ignore_ascii_case("localhost")
        || own
        || extra
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(&format!("{COOKIE}=")))
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Checks every request, and adds the security headers to every response.
async fn guard(State(app): State<App>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .unwrap_or("");
    let mut response = if !host_allowed(host, &app.0.hostname, &app.0.auth.allowed_hosts()) {
        error(StatusCode::MISDIRECTED_REQUEST, "Unknown host name")
    } else if !matches!(*request.method(), Method::GET | Method::HEAD)
        && !same_origin(headers, host)
    {
        error(StatusCode::FORBIDDEN, "Request refused")
    } else if request.uri().path().starts_with("/api/")
        && !matches!(request.uri().path(), "/api/login" | "/api/session")
        && !session_token(headers).is_some_and(|token| app.0.auth.valid(token))
    {
        error(StatusCode::UNAUTHORIZED, "Log in first")
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
             connect-src 'self'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

/// A state-changing request must come from this page: our custom header (which another
/// site's form can't send, and which makes a cross-site fetch preflight, which we never
/// allow), and a matching Origin when the browser sends one.
fn same_origin(headers: &HeaderMap, host: &str) -> bool {
    let header_ok = headers
        .get(CSRF_HEADER)
        .is_some_and(|value| value == CSRF_VALUE);
    let origin_ok = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .is_none_or(|origin| origin == format!("http://{host}"));
    let site_ok = headers
        .get("sec-fetch-site")
        .and_then(|site| site.to_str().ok())
        .is_none_or(|site| site == "same-origin");
    header_ok && origin_ok && site_ok
}

async fn session(State(app): State<App>, headers: HeaderMap) -> Response {
    let logged_in = session_token(&headers).is_some_and(|token| app.0.auth.valid(token));
    Json(json!({ "logged_in": logged_in })).into_response()
}

fn refused(refused: Refused) -> Response {
    match refused {
        Refused::WrongPassword => error(StatusCode::UNAUTHORIZED, "Wrong password"),
        Refused::TooManyAttempts(wait) => error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!(
                "Too many wrong passwords. Try again in {} minutes.",
                wait.as_secs().div_ceil(60).max(1)
            ),
        ),
        Refused::Failed(message) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    }
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

async fn login(State(app): State<App>, Json(body): Json<Login>) -> Response {
    match app.0.auth.login(body.password).await {
        Ok(token) => {
            let cookie = format!(
                "{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
                auth::SESSION.as_secs()
            );
            let mut response = Json(json!({ "logged_in": true })).into_response();
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            response
        }
        Err(refusal) => refused(refusal),
    }
}

async fn logout(State(app): State<App>, headers: HeaderMap) -> Response {
    if let Some(token) = session_token(&headers) {
        app.0.auth.logout(token);
    }
    let mut response = Json(json!({ "logged_in": false })).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("ys_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"),
    );
    response
}

#[derive(Deserialize)]
struct PasswordChange {
    current: String,
    new: String,
}

async fn change_password(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<PasswordChange>,
) -> Response {
    if body.new.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Enter a new password");
    }
    let token = session_token(&headers).unwrap_or_default().to_owned();
    match app
        .0
        .auth
        .change_password(&token, body.current, body.new)
        .await
    {
        Ok(()) => Json(json!({ "changed": true })).into_response(),
        Err(refusal) => refused(refusal),
    }
}

fn random_id() -> String {
    let mut id = [0u8; 16];
    OsRng.fill_bytes(&mut id);
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// A request body as a blocking reader, for the engine's threads.
fn blocking_body(body: Body) -> impl io::Read + Send + 'static {
    SyncIoBridge::new(StreamReader::new(
        body.into_data_stream().map_err(io::Error::other),
    ))
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// Receive a backup's files into an encrypted archive, ready to be encoded.
async fn upload_backup(State(app): State<App>, headers: HeaderMap, body: Body) -> Response {
    let Some(length) = content_length(&headers) else {
        return error(StatusCode::LENGTH_REQUIRED, "The upload has no length");
    };
    let tmp = app.0.tmp.clone();
    if let Err(problem) = space::require(&tmp, backup::archive_estimate(length, 0), "the upload") {
        return error(StatusCode::INSUFFICIENT_STORAGE, &problem.to_string());
    }
    app.0
        .uploads
        .lock()
        .unwrap()
        .retain(|_, pending| pending.created.elapsed() < UPLOAD_KEPT);
    let input = blocking_body(body);
    let limits = upload::Limits {
        entries: constants::MAX_ENTRIES,
        bytes: length,
    };
    let staged = tokio::task::spawn_blocking(move || {
        upload::stage(input, &tmp, &limits, &CancelToken::default()).map_err(|e| e.to_string())
    })
    .await;
    match staged {
        Ok(Ok(staged)) => {
            let id = random_id();
            let reply = json!({
                "upload": id,
                "name": staged.name,
                "entries": staged.entries,
                "bytes": staged.bytes,
            });
            let pending = Pending {
                staged,
                created: Instant::now(),
            };
            app.0.uploads.lock().unwrap().insert(id, pending);
            Json(reply).into_response()
        }
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The upload failed"),
    }
}

/// Drop an upload that won't be used (its encrypted file goes with it).
async fn discard_upload(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Response {
    app.0.uploads.lock().unwrap().remove(&id);
    Json(json!({ "discarded": true })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_this_machines_names_are_allowed() {
        let extra = vec!["nas.home.arpa".to_string()];
        for host in [
            "192.168.1.20:8765",
            "[fe80::1]:8765",
            "localhost:8765",
            "box:8765",
            "BOX.local",
            "nas.home.arpa:8765",
        ] {
            assert!(host_allowed(host, "box", &extra), "{host}");
        }
        for host in [
            "evil.example:8765",
            "box.evil.example",
            "",
            "192.168.1.20.evil.example",
        ] {
            assert!(!host_allowed(host, "box", &extra), "{host}");
        }
    }

    #[test]
    fn state_changes_need_the_header_and_a_matching_origin() {
        let mut headers = HeaderMap::new();
        assert!(!same_origin(&headers, "box:8765"));
        headers.insert(CSRF_HEADER, HeaderValue::from_static(CSRF_VALUE));
        assert!(same_origin(&headers, "box:8765"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://evil.example"),
        );
        assert!(!same_origin(&headers, "box:8765"));
        headers.insert(header::ORIGIN, HeaderValue::from_static("http://box:8765"));
        assert!(same_origin(&headers, "box:8765"));
        headers.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert!(!same_origin(&headers, "box:8765"));
    }

    #[test]
    fn reads_the_session_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("other=1; ys_session=abc123; x=2"),
        );
        assert_eq!(session_token(&headers), Some("abc123"));
    }
}
