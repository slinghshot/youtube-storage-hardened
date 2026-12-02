//! The web interface: a small HTTP server for the home network, so backups and restores
//! happen in a browser instead of with CLI flags.
//!
//! Security model (see README): the server's disk only ever holds ciphertext; anyone on the
//! network needs the login password; traffic is plain HTTP, so the network itself must be
//! trusted.

mod assets;
mod auth;

use crate::Result;
use auth::{Auth, ConfigFile, Refused};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::Deserialize;
use serde_json::json;
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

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

struct Inner {
    auth: Auth,
    hostname: String,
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
    let app = App(Arc::new(Inner {
        auth: Auth::new(config_path, config),
        hostname,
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
