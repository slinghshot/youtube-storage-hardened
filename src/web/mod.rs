//! The web interface: a small HTTP server for the home network, so backups and restores
//! happen in a browser instead of with CLI flags.
//!
//! Security model (see README): the server's disk only ever holds ciphertext; anyone on the
//! network needs the login password; traffic is plain HTTP, so the network itself must be
//! trusted.

mod assets;
mod auth;
mod history;
mod jobs;
mod upload;
mod youtube;

use crate::{backup, compress, constants, ctx::CancelToken, encryption, space, Result};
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
use jobs::{Job, Kind, Output};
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
use tokio_util::io::{ReaderStream, StreamReader, SyncIoBridge};
use zeroize::Zeroizing;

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

/// How long an upload waits for the job that uses it.
const UPLOAD_KEPT: Duration = Duration::from_secs(3600);
/// How long a finished restore keeps its files for download.
const RESTORE_KEPT: Duration = Duration::from_secs(24 * 3600);
/// How long a new backup video is kept for download.
const VIDEO_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);
/// The largest soundtrack accepted (held in memory).
const MAX_SOUNDTRACK: u64 = 64 << 20;

struct Pending {
    staged: upload::Staged,
    created: Instant,
}

/// An uploaded backup video waiting for its restore job. Its content is passphrase-encrypted
/// (unless it is a version 0.2 backup); it is deleted when the job ends.
struct PendingVideo {
    path: PathBuf,
    created: Instant,
}

impl Drop for PendingVideo {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct Inner {
    auth: Auth,
    history: history::History,
    hostname: String,
    /// Encrypted temporary files and uploaded videos go here.
    tmp: PathBuf,
    /// New backup videos, under random names.
    videos: PathBuf,
    uploads: Mutex<HashMap<String, Pending>>,
    pending_videos: Mutex<HashMap<String, PendingVideo>>,
    /// Uploaded soundtracks, held in memory only.
    soundtracks: Mutex<HashMap<String, (compress::Audio, Instant)>>,
    /// Newest first.
    jobs: Mutex<Vec<Arc<Job>>>,
}

impl Inner {
    /// Remember a finished job in the encrypted history.
    fn remember(&self, job: &Job) {
        let Some(key) = self.auth.data_key() else {
            return;
        };
        let (state, error) = match &*job.state.lock().unwrap() {
            jobs::State::Running => return,
            jobs::State::Done => ("done", None),
            jobs::State::Failed(error) => ("failed", Some(error.clone())),
            jobs::State::Cancelled => ("cancelled", None),
        };
        let (video, size, file) = match &*job.output.lock().unwrap() {
            Some(Output::Video { path, size }) => (
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                Some(*size),
                Some(format!("{}.mp4", job.name)),
            ),
            Some(Output::File { path, size, name }) => (
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned()),
                Some(*size),
                Some(name.clone()),
            ),
            _ => (None, None, None),
        };
        let log: Vec<String> = {
            let log = job.log.lock().unwrap();
            log.iter()
                .skip(log.len().saturating_sub(20))
                .cloned()
                .collect()
        };
        let entry = history::Entry {
            id: job.id.clone(),
            kind: match job.kind {
                Kind::Backup => "backup",
                Kind::Restore => "restore",
                Kind::Download => "download",
            }
            .into(),
            name: job.name.clone(),
            created: job
                .created
                .duration_since(std::time::UNIX_EPOCH)
                .map(|age| age.as_secs())
                .unwrap_or(0),
            state: state.into(),
            error,
            log,
            video,
            size,
            file,
        };
        if let Err(problem) = self.history.record(&key, entry) {
            job.log
                .lock()
                .unwrap()
                .push(format!("Could not save the history: {problem}"));
        }
    }

    /// A past backup's video still on disk: (path, size).
    fn past_video(&self, entry: &history::Entry) -> Option<(PathBuf, u64)> {
        let name = entry.video.as_ref()?;
        // Only plain file names this server made.
        let known = [".mp4", ".webm", ".mkv"]
            .iter()
            .any(|extension| name.ends_with(extension));
        if name.contains('/') || name.starts_with('.') || !known {
            return None;
        }
        let path = self.videos.join(name);
        let size = fs::metadata(&path).ok()?.len();
        Some((path, size))
    }

    fn past_jobs(&self) -> Vec<history::Entry> {
        self.auth
            .data_key()
            .and_then(|key| self.history.entries(&key).ok())
            .unwrap_or_default()
    }

    fn job(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .find(|job| job.id == id)
            .cloned()
    }

    fn busy(&self) -> bool {
        self.jobs.lock().unwrap().iter().any(|job| job.running())
    }

    /// Drop expired uploads, restores and videos.
    fn clean_up(&self) {
        self.uploads
            .lock()
            .unwrap()
            .retain(|_, pending| pending.created.elapsed() < UPLOAD_KEPT);
        self.pending_videos
            .lock()
            .unwrap()
            .retain(|_, pending| pending.created.elapsed() < UPLOAD_KEPT);
        self.soundtracks
            .lock()
            .unwrap()
            .retain(|_, (_, created)| created.elapsed() < UPLOAD_KEPT);
        self.jobs.lock().unwrap().retain(|job| {
            let keep = job.running()
                || match job.kind {
                    Kind::Backup | Kind::Download => job.started.elapsed() < VIDEO_KEPT,
                    Kind::Restore => job.started.elapsed() < RESTORE_KEPT,
                };
            if !keep {
                remove_output(job);
            }
            keep
        });
        // Videos left by an earlier run.
        if let Ok(entries) = fs::read_dir(&self.videos) {
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|time| time.elapsed().unwrap_or_default() > VIDEO_KEPT);
                if old {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Delete a job's video or downloaded file, or drop its restored archive.
fn remove_output(job: &Job) {
    if let Some(Output::Video { path, .. } | Output::File { path, .. }) =
        job.output.lock().unwrap().take()
    {
        let _ = fs::remove_file(path);
    }
}

/// The download name of a past job's file.
fn past_file_name(entry: &history::Entry) -> String {
    entry
        .file
        .clone()
        .unwrap_or_else(|| format!("{}.mp4", entry.name))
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
    let videos = state.join("videos");
    private_dir(&tmp)?;
    private_dir(&videos)?;
    // Uploaded videos of a previous run are no longer needed.
    for entry in fs::read_dir(&tmp)?.flatten() {
        let _ = fs::remove_file(entry.path());
        let _ = fs::remove_dir_all(entry.path());
    }
    let app = App(Arc::new(Inner {
        auth: Auth::new(config_path, config),
        history: history::History::new(state.join("history.bin")),
        hostname,
        tmp,
        videos,
        uploads: Mutex::new(HashMap::new()),
        pending_videos: Mutex::new(HashMap::new()),
        soundtracks: Mutex::new(HashMap::new()),
        jobs: Mutex::new(Vec::new()),
    }));
    app.0.clean_up();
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
        .route(
            "/api/soundtracks",
            post(upload_soundtrack).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/backups", post(start_backup))
        .route(
            "/api/videos",
            post(upload_video).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/restores", post(start_restore))
        .route("/api/downloads", post(start_download))
        .route("/api/jobs", get(list_jobs))
        .route("/api/jobs/{id}", axum::routing::delete(delete_job))
        .route("/api/jobs/{id}/cancel", post(cancel_job))
        .route("/api/jobs/{id}/download", get(download))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

async fn run(listen: SocketAddr, app: App) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|error| format!("Cannot listen on {listen}: {error}"))?;
    eprintln!("Web interface on http://{}", listener.local_addr()?);
    let cleaner = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            cleaner.0.clean_up();
        }
    });
    let jobs = app.clone();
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
    // Let running jobs stop cleanly (FFmpeg killed, partial videos removed).
    let running: Vec<_> = jobs
        .0
        .jobs
        .lock()
        .unwrap()
        .iter()
        .filter(|job| job.running())
        .cloned()
        .collect();
    for job in &running {
        job.cancel.cancel();
    }
    for _ in 0..100 {
        if running.iter().all(|job| !job.running()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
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

/// Receive a soundtrack. It is kept in a sealed memfd, never on disk.
async fn upload_soundtrack(State(app): State<App>, headers: HeaderMap, body: Body) -> Response {
    if content_length(&headers).is_none_or(|length| length > MAX_SOUNDTRACK) {
        return error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Soundtracks can be at most 64 MB",
        );
    }
    let input = blocking_body(body);
    let audio = tokio::task::spawn_blocking(move || {
        compress::memory_soundtrack(input, MAX_SOUNDTRACK).map_err(|e| e.to_string())
    })
    .await;
    match audio {
        Ok(Ok(audio)) => {
            let id = random_id();
            app.0.clean_up();
            app.0
                .soundtracks
                .lock()
                .unwrap()
                .insert(id.clone(), (audio, Instant::now()));
            Json(json!({ "soundtrack": id })).into_response()
        }
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "The upload failed"),
    }
}

#[derive(Deserialize)]
struct BackupRequest {
    upload: String,
    passphrase: String,
    #[serde(default)]
    soundtrack: Option<String>,
    #[serde(default = "default_resolution")]
    resolution: String,
    #[serde(default)]
    dense: bool,
    #[serde(default = "default_fps")]
    fps: u32,
}

fn default_resolution() -> String {
    "2160p".into()
}

fn default_fps() -> u32 {
    30
}

/// Start encoding an uploaded backup.
async fn start_backup(State(app): State<App>, Json(request): Json<BackupRequest>) -> Response {
    let passphrase = Zeroizing::new(request.passphrase);
    if passphrase.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Enter a passphrase");
    }
    let Some(profile) = jobs::profile(&request.resolution, request.dense) else {
        return error(StatusCode::BAD_REQUEST, "Unknown video size");
    };
    if !matches!(request.fps, 24 | 25 | 30) {
        return error(
            StatusCode::BAD_REQUEST,
            "Use 24, 25 or 30 frames per second",
        );
    }
    if app.0.busy() {
        return error(StatusCode::CONFLICT, "Another job is running");
    }
    let audio = match &request.soundtrack {
        Some(id) => match app.0.soundtracks.lock().unwrap().remove(id) {
            Some((audio, _)) => Some(audio),
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "The soundtrack upload has expired; choose it again",
                )
            }
        },
        None => None,
    };
    let Some(pending) = app.0.uploads.lock().unwrap().remove(&request.upload) else {
        return error(
            StatusCode::NOT_FOUND,
            "The upload has expired; upload the files again",
        );
    };
    let staged = pending.staged;
    let stream = encryption::v3_size(staged.archive.len()).unwrap_or(u64::MAX);
    let video_size = compress::estimated_video_size(&profile, stream);
    if let Err(problem) = space::require(&app.0.videos, video_size, "the video") {
        return error(StatusCode::INSUFFICIENT_STORAGE, &problem.to_string());
    }
    let job = Job::new(random_id(), Kind::Backup, staged.name.clone());
    app.0.jobs.lock().unwrap().insert(0, job.clone());
    let video = app.0.videos.join(format!("{}.mp4", random_id()));
    let options = backup::VideoOptions {
        profile,
        fps: request.fps,
        audio,
    };
    let reply = job.summary();
    tokio::task::spawn_blocking(move || {
        job.run(|ctx| jobs::back_up(&job, staged.archive, options, passphrase, video, ctx));
        app.0.remember(&job);
    });
    Json(reply).into_response()
}

/// Receive a backup video to restore. It is stored as-is (its content is encrypted) until
/// its restore job ends.
async fn upload_video(State(app): State<App>, headers: HeaderMap, body: Body) -> Response {
    let Some(length) = content_length(&headers) else {
        return error(StatusCode::LENGTH_REQUIRED, "The upload has no length");
    };
    if let Err(problem) = space::require(&app.0.tmp, length, "the video") {
        return error(StatusCode::INSUFFICIENT_STORAGE, &problem.to_string());
    }
    let id = random_id();
    let pending = PendingVideo {
        path: app.0.tmp.join(format!("{id}.video")),
        created: Instant::now(),
    };
    let path = pending.path.clone();
    let mut input = blocking_body(body);
    let stored = tokio::task::spawn_blocking(move || -> io::Result<u64> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        io::copy(&mut io::Read::take(&mut input, length + 1), &mut file)
    })
    .await;
    match stored {
        Ok(Ok(size)) if size == length => {
            app.0.clean_up();
            app.0
                .pending_videos
                .lock()
                .unwrap()
                .insert(id.clone(), pending);
            Json(json!({ "video": id })).into_response()
        }
        _ => error(StatusCode::BAD_REQUEST, "The video upload failed"),
    }
}

#[derive(Deserialize)]
struct RestoreRequest {
    /// An uploaded video, or else
    #[serde(default)]
    video: Option<String>,
    /// a YouTube link to download it from.
    #[serde(default)]
    url: Option<String>,
    /// The uploaded video's file name, for the download.
    #[serde(default)]
    name: String,
    passphrase: String,
    #[serde(default)]
    legacy: bool,
    #[serde(default)]
    zip_password: Option<String>,
    #[serde(default)]
    max_restore_bytes: Option<u64>,
    #[serde(default)]
    max_entries: Option<usize>,
}

/// Start restoring an uploaded video.
/// Where a restore's video comes from.
enum Source {
    Uploaded(PendingVideo),
    YouTube(String),
}

/// Start restoring an uploaded video, or one downloaded from a YouTube link.
async fn start_restore(State(app): State<App>, Json(request): Json<RestoreRequest>) -> Response {
    let passphrase = Zeroizing::new(request.passphrase);
    let zip_password = request.zip_password.map(Zeroizing::new);
    if passphrase.is_empty() && !request.legacy {
        return error(StatusCode::BAD_REQUEST, "Enter the backup's passphrase");
    }
    if app.0.busy() {
        return error(StatusCode::CONFLICT, "Another job is running");
    }
    let (source, name) = match (&request.video, &request.url) {
        (Some(video), None) => {
            let Some(video) = app.0.pending_videos.lock().unwrap().remove(video) else {
                return error(
                    StatusCode::NOT_FOUND,
                    "The video upload has expired; upload it again",
                );
            };
            let stem = Path::new(&request.name)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .filter(|stem| !stem.is_empty())
                .unwrap_or_else(|| "backup".into());
            (Source::Uploaded(video), stem)
        }
        (None, Some(url)) => match youtube::video_id(url) {
            Ok(id) => (Source::YouTube(id.clone()), id),
            Err(problem) => return error(StatusCode::BAD_REQUEST, problem),
        },
        _ => return error(StatusCode::BAD_REQUEST, "Choose a video or paste a link"),
    };
    let job = Job::new(random_id(), Kind::Restore, format!("{name}-restored"));
    app.0.jobs.lock().unwrap().insert(0, job.clone());
    let options = jobs::RestoreOptions {
        passphrase,
        legacy: request.legacy,
        zip_password,
        max_restore_bytes: request.max_restore_bytes,
        max_entries: request.max_entries,
    };
    let tmp = app.0.tmp.clone();
    let reply = job.summary();
    tokio::task::spawn_blocking(move || {
        match source {
            Source::Uploaded(video) => {
                job.run(|ctx| jobs::restore(&job, &video.path, &tmp, options, ctx));
                drop(video);
            }
            Source::YouTube(id) => {
                // The job's own folder, so partial downloads go with it.
                let folder = tmp.join(&job.id);
                job.run(|ctx| {
                    private_dir(&folder)?;
                    job.set_phase("Downloading the video");
                    let room = space::available(&tmp)
                        .unwrap_or(u64::MAX)
                        .saturating_sub(1 << 30);
                    let fetch = youtube::Fetch::BackupVideo;
                    let video = youtube::download(&id, &folder, room, fetch, &job.progress, ctx)?;
                    jobs::restore(&job, &video.file, &tmp, options, ctx)
                });
                let _ = fs::remove_dir_all(&folder);
            }
        }
        app.0.remember(&job);
    });
    Json(reply).into_response()
}

#[derive(Deserialize)]
struct DownloadRequest {
    url: String,
}

/// Fetch a YouTube video (best video and audio, merged) for download to the browser.
async fn start_download(State(app): State<App>, Json(request): Json<DownloadRequest>) -> Response {
    let id = match youtube::video_id(&request.url) {
        Ok(id) => id,
        Err(problem) => return error(StatusCode::BAD_REQUEST, problem),
    };
    if app.0.busy() {
        return error(StatusCode::CONFLICT, "Another job is running");
    }
    let job = Job::new(random_id(), Kind::Download, id.clone());
    app.0.jobs.lock().unwrap().insert(0, job.clone());
    let (tmp, videos) = (app.0.tmp.clone(), app.0.videos.clone());
    let reply = job.summary();
    tokio::task::spawn_blocking(move || {
        // The job's own folder, so partial downloads go with it.
        let folder = tmp.join(&job.id);
        job.run(|ctx| {
            private_dir(&folder)?;
            job.set_phase("Downloading the video");
            let room = space::available(&videos)
                .unwrap_or(u64::MAX)
                .saturating_sub(1 << 30);
            let fetch = youtube::Fetch::Playable;
            let fetched = youtube::download(&id, &folder, room, fetch, &job.progress, ctx)?;
            let extension = fetched
                .file
                .extension()
                .and_then(|extension| extension.to_str())
                .filter(|extension| matches!(*extension, "mp4" | "webm" | "mkv"))
                .unwrap_or("mp4")
                .to_owned();
            // Kept like a backup video, under a random name.
            let stored = videos.join(format!("{}.{extension}", random_id()));
            fs::rename(&fetched.file, &stored)?;
            let title = fetched
                .title
                .as_deref()
                .map(youtube::file_title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| id.clone());
            Ok(Output::File {
                size: fs::metadata(&stored)?.len(),
                path: stored,
                name: format!("{title}.{extension}"),
            })
        });
        let _ = fs::remove_dir_all(&folder);
        app.0.remember(&job);
    });
    Json(reply).into_response()
}

async fn list_jobs(State(app): State<App>) -> Response {
    let mut jobs: Vec<_> = app
        .0
        .jobs
        .lock()
        .unwrap()
        .iter()
        .map(|job| job.summary())
        .collect();
    let live: std::collections::HashSet<String> = jobs
        .iter()
        .filter_map(|job| job["id"].as_str().map(str::to_owned))
        .collect();
    // Jobs from before a restart, from the encrypted history.
    for entry in app.0.past_jobs() {
        if live.contains(&entry.id) {
            continue;
        }
        let download = app
            .0
            .past_video(&entry)
            .map(|(_, size)| json!({ "file": past_file_name(&entry), "size": size }));
        let status = match &entry.error {
            Some(error) => json!({ "state": entry.state, "error": error }),
            None => json!({ "state": entry.state }),
        };
        jobs.push(json!({
            "id": entry.id,
            "kind": entry.kind,
            "name": entry.name,
            "created": entry.created,
            "status": status,
            "phase": "",
            "done": 0,
            "total": 0,
            "log": entry.log,
            "download": download,
            "past": true,
        }));
    }
    Json(json!({ "jobs": jobs, "busy": app.0.busy() })).into_response()
}

async fn cancel_job(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Response {
    match app.0.job(&id) {
        Some(job) => {
            job.cancel.cancel();
            Json(json!({ "cancelled": true })).into_response()
        }
        None => error(StatusCode::NOT_FOUND, "No such job"),
    }
}

async fn delete_job(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Response {
    if let Some(job) = app.0.job(&id) {
        if job.running() {
            return error(StatusCode::CONFLICT, "Cancel the job first");
        }
        app.0.jobs.lock().unwrap().retain(|other| other.id != id);
        remove_output(&job);
    }
    if let Some(entry) = app.0.past_jobs().into_iter().find(|entry| entry.id == id) {
        if let Some((path, _)) = app.0.past_video(&entry) {
            let _ = fs::remove_file(path);
        }
    }
    if let Some(key) = app.0.auth.data_key() {
        if let Err(problem) = app.0.history.forget(&key, &id) {
            return error(StatusCode::INTERNAL_SERVER_ERROR, &problem.to_string());
        }
    }
    Json(json!({ "deleted": true })).into_response()
}

/// `attachment` with the name both as plain ASCII and percent-encoded UTF-8 (RFC 6266), so
/// a restored file is never shown inside the page, and odd names can't break the header.
fn attachment(name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._- ".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

/// Download a finished job's video or restored files.
async fn download(State(app): State<App>, UrlPath(id): UrlPath<String>) -> Response {
    let Some(job) = app.0.job(&id) else {
        // A past backup's video, from the history.
        let past = app.0.past_jobs().into_iter().find(|entry| entry.id == id);
        let Some((path, size)) = past.as_ref().and_then(|entry| app.0.past_video(entry)) else {
            return error(StatusCode::NOT_FOUND, "Nothing to download");
        };
        let name = past.as_ref().map(past_file_name).unwrap_or_default();
        return match tokio::fs::File::open(&path).await {
            Ok(file) => {
                attachment_response(&name, size, Body::from_stream(ReaderStream::new(file)))
            }
            Err(_) => error(StatusCode::NOT_FOUND, "The video is gone"),
        };
    };
    let (name, length, body) = {
        let output = job.output.lock().unwrap();
        let Some(output) = output.as_ref() else {
            return error(StatusCode::NOT_FOUND, "Nothing to download yet");
        };
        let name = job.download_name(output);
        match output {
            Output::Video { path, size } | Output::File { path, size, .. } => {
                let path = path.clone();
                (name, *size, Err(path))
            }
            Output::Archive { archive, single } => match archive.try_clone() {
                Ok(archive) => {
                    let length = single.as_ref().map_or(archive.len(), |single| single.size);
                    (
                        name,
                        length,
                        Ok((archive, single.as_ref().map(|s| s.index))),
                    )
                }
                Err(_) => return error(StatusCode::INTERNAL_SERVER_ERROR, "Download failed"),
            },
        }
    };
    let body = match body {
        Err(path) => match tokio::fs::File::open(&path).await {
            Ok(file) => Body::from_stream(ReaderStream::new(file)),
            Err(_) => return error(StatusCode::NOT_FOUND, "The video is gone"),
        },
        Ok((archive, single)) => {
            // Decrypt on a blocking thread, straight into the response.
            let (reader, writer) = tokio::io::duplex(256 * 1024);
            let mut writer = SyncIoBridge::new(writer);
            tokio::task::spawn_blocking(move || {
                // A failed or abandoned download just ends the response early.
                let _ = (|| -> Result<()> {
                    match single {
                        Some(index) => {
                            let mut zip = zip::ZipArchive::new(archive)?;
                            let mut entry = zip.by_index(index)?;
                            io::copy(&mut entry, &mut writer)?;
                        }
                        None => {
                            let mut archive = archive;
                            io::copy(&mut archive, &mut writer)?;
                        }
                    }
                    Ok(())
                })();
            });
            Body::from_stream(ReaderStream::new(reader))
        }
    };
    attachment_response(&name, length, body)
}

fn attachment_response(name: &str, length: u64, body: Body) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    if let Ok(value) = HeaderValue::from_str(&attachment(name)) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downloads_are_attachments_with_safe_names() {
        assert_eq!(
            attachment("report.pdf"),
            "attachment; filename=\"report.pdf\"; filename*=UTF-8''report.pdf"
        );
        let odd = attachment("a\"b\r\nSet-Cookie: x;é.html");
        assert!(!odd.contains('\r') && !odd.contains('\n'));
        assert!(
            odd.contains("filename=\"a_b__Set-Cookie_ x__.html\""),
            "{odd}"
        );
        assert!(odd.contains("%C3%A9.html"), "{odd}");
    }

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
