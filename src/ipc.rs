use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::audio::PlaybackState;
use crate::cli::{CtlAction, CtlArgs, MuteArg, SeekSpec, VolumeSpec};

const MAX_JSON_LINE_BYTES: usize = 64 * 1024;
#[cfg(unix)]
const MAX_CONCURRENT_CLIENTS: usize = 16;
#[cfg(unix)]
const CLIENT_IO_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(unix)]
const SERVER_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const MAX_UNIX_SOCKET_PATH_LEN: usize = 95;

/// Track active socket path globally so our panic hook can unlink it on abnormal exit.
static ACTIVE_SOCKET_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Remove any registered IPC socket file (safe to invoke from panic hook or shutdown).
pub fn cleanup_registered_socket() {
    if let Ok(mut guard) = ACTIVE_SOCKET_PATH.lock()
        && let Some(path) = guard.take()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Newline-delimited JSON request accepted by both Unix socket IPC and `--stdio-ipc`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcRequest {
    Status,
    Pause,
    Resume,
    Toggle,
    #[serde(alias = "quit")]
    Stop,
    Seek {
        #[serde(default)]
        delta: Option<f64>,
        #[serde(default)]
        position: Option<f64>,
    },
    Volume {
        #[serde(default)]
        set: Option<u16>,
        #[serde(default)]
        delta: Option<i32>,
    },
    Mute {
        #[serde(default)]
        set: Option<bool>,
    },
    Next,
    Prev,
    Jump {
        index: usize,
    },
    Queue,
    Append {
        paths: Vec<String>,
    },
    Load {
        paths: Vec<String>,
    },
}

/// Structured status snapshot including remote-playback awareness fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub pid: u32,
    pub hostname: String,
    pub ssh_session: bool,
    pub audio_backend: String,
    pub audio_device: String,
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub position_secs: f64,
    pub duration_secs: Option<f64>,
    pub percent: Option<u32>,
    pub paused: bool,
    pub muted: bool,
    pub volume: u16,
    pub track_index: usize,
    pub track_count: usize,
    pub loop_playback: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueEntry {
    pub index: usize,
    pub path: String,
    pub current: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<StatusSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<Vec<QueueEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_count: Option<usize>,
}

impl IpcResponse {
    pub fn ok_status(status: StatusSnapshot) -> Self {
        Self {
            ok: true,
            error: None,
            message: None,
            status: Some(status),
            queue: None,
            track_index: None,
            track_count: None,
        }
    }

    pub fn ok_message(msg: impl Into<String>) -> Self {
        Self {
            ok: true,
            error: None,
            message: Some(msg.into()),
            status: None,
            queue: None,
            track_index: None,
            track_count: None,
        }
    }

    pub fn ok_queue(queue: Vec<QueueEntry>, track_index: usize, track_count: usize) -> Self {
        Self {
            ok: true,
            error: None,
            message: None,
            status: None,
            queue: Some(queue),
            track_index: Some(track_index),
            track_count: Some(track_count),
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            message: None,
            status: None,
            queue: None,
            track_index: None,
            track_count: None,
        }
    }
}

/// Mutating control message forwarded from an IPC client into the player loop.
#[derive(Debug)]
pub enum IpcAction {
    Pause,
    Resume,
    TogglePause,
    Stop,
    SeekDelta(f64),
    SeekAbsolute(f64),
    SetVolume(u16),
    VolumeDelta(i32),
    SetMute(Option<bool>),
    NextTrack,
    PrevTrack,
    Jump(usize),
    Append(Vec<PathBuf>),
    Load(Vec<PathBuf>),
}

/// Envelope pairing an `IpcAction` with a one-shot reply channel so IPC callers get immediate feedback.
#[derive(Debug)]
pub struct IpcEnvelope {
    pub action: IpcAction,
    pub reply: SyncSender<IpcResponse>,
    /// Lines for the player to print, such as directories an `append` or `load` skipped.
    pub notes: Vec<String>,
}

/// Live shared state read directly by IPC handlers for lock-free/low-latency `status` & `queue`.
pub struct SharedPlayerState {
    pub pid: u32,
    pub hostname: String,
    pub ssh_session: bool,
    pub audio_backend: String,
    pub audio_device: String,
    pub path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub duration_secs: Option<f64>,
    pub track_index: usize,
    pub track_count: usize,
    pub loop_playback: bool,
    pub queue_paths: Vec<PathBuf>,
    pub playback: Option<Arc<PlaybackState>>,
    pub fallback_volume: u16,
    pub fallback_muted: bool,
}

impl SharedPlayerState {
    pub fn new(initial_volume: u16, loop_playback: bool, queue_paths: Vec<PathBuf>) -> Self {
        let track_count = queue_paths.len();
        Self {
            pid: std::process::id(),
            hostname: detect_hostname(),
            ssh_session: is_ssh_session(),
            audio_backend: String::new(),
            audio_device: String::new(),
            path: String::new(),
            title: None,
            artist: None,
            album: None,
            duration_secs: None,
            track_index: 0,
            track_count,
            loop_playback,
            queue_paths,
            playback: None,
            fallback_volume: initial_volume,
            fallback_muted: false,
        }
    }

    pub fn snapshot(&self) -> StatusSnapshot {
        let (pos, paused, muted, volume) = match &self.playback {
            Some(pb) => (
                pb.position_secs(),
                pb.is_paused(),
                pb.is_muted(),
                pb.volume(),
            ),
            None => (0.0, false, self.fallback_muted, self.fallback_volume),
        };

        let (clamped_pos, percent) = crate::ui::progress(pos, self.duration_secs);

        StatusSnapshot {
            pid: self.pid,
            hostname: self.hostname.clone(),
            ssh_session: self.ssh_session,
            audio_backend: self.audio_backend.clone(),
            audio_device: self.audio_device.clone(),
            path: self.path.clone(),
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            position_secs: (clamped_pos * 1000.0).round() / 1000.0,
            duration_secs: self.duration_secs.map(|d| (d * 1000.0).round() / 1000.0),
            percent,
            paused,
            muted,
            volume,
            track_index: self.track_index,
            track_count: self.track_count,
            loop_playback: self.loop_playback,
        }
    }

    pub fn queue_entries(&self) -> Vec<QueueEntry> {
        self.queue_paths
            .iter()
            .enumerate()
            .map(|(index, p)| QueueEntry {
                index,
                path: p.to_string_lossy().into_owned(),
                current: index == self.track_index,
            })
            .collect()
    }
}

pub fn is_ssh_session() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_CLIENT").is_some()
        || std::env::var_os("SSH_TTY").is_some()
}

pub fn detect_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: gethostname writes at most buf.len() bytes into the provided buffer.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..end])
                && !s.is_empty()
            {
                return s.to_string();
            }
        }
    }

    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "localhost".to_string())
}

/// Whether a queue entry is a URL (`scheme://...`) rather than a local path.
fn is_url(raw: &str) -> bool {
    raw.contains("://")
}

/// Validate local-only paths received over IPC before resolving them.
pub fn validate_local_paths(raw_paths: &[String]) -> Result<crate::cli::Resolved, String> {
    if raw_paths.is_empty() {
        return Err("paths list cannot be empty".to_string());
    }
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty path is not allowed".to_string());
        }
        if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
            return Err("path contains invalid control characters".to_string());
        }
        if is_url(trimmed) {
            return Err(format!(
                "remote URLs are not supported; local paths only: '{raw}'"
            ));
        }
    }
    crate::cli::resolve_inputs(raw_paths)
}

/// Parse and dispatch one JSON request line against shared state and the player action channel.
pub fn handle_json_line(
    line: &str,
    shared: &Arc<RwLock<SharedPlayerState>>,
    action_tx: &Sender<IpcEnvelope>,
) -> IpcResponse {
    let req: IpcRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => return IpcResponse::err(format!("invalid JSON request: {e}")),
    };
    dispatch_request(req, shared, action_tx)
}

fn dispatch_request(
    req: IpcRequest,
    shared: &Arc<RwLock<SharedPlayerState>>,
    action_tx: &Sender<IpcEnvelope>,
) -> IpcResponse {
    match req {
        IpcRequest::Status => match shared.read() {
            Ok(guard) => IpcResponse::ok_status(guard.snapshot()),
            Err(_) => IpcResponse::err("player state unavailable"),
        },
        IpcRequest::Queue => match shared.read() {
            Ok(guard) => {
                IpcResponse::ok_queue(guard.queue_entries(), guard.track_index, guard.track_count)
            }
            Err(_) => IpcResponse::err("player state unavailable"),
        },
        IpcRequest::Pause => send_action(action_tx, IpcAction::Pause),
        IpcRequest::Resume => send_action(action_tx, IpcAction::Resume),
        IpcRequest::Toggle => send_action(action_tx, IpcAction::TogglePause),
        IpcRequest::Stop => send_action(action_tx, IpcAction::Stop),
        IpcRequest::Seek { delta, position } => match (delta, position) {
            (Some(d), None) if d.is_finite() => send_action(action_tx, IpcAction::SeekDelta(d)),
            (None, Some(p)) if p.is_finite() && p >= 0.0 => {
                send_action(action_tx, IpcAction::SeekAbsolute(p))
            }
            _ => IpcResponse::err(
                "seek requires exactly one finite 'delta' or non-negative 'position'",
            ),
        },
        IpcRequest::Volume { set, delta } => match (set, delta) {
            (Some(v), None) if v <= 150 => send_action(action_tx, IpcAction::SetVolume(v)),
            (Some(v), None) => IpcResponse::err(format!("volume {v} out of range (0-150)")),
            (None, Some(d)) if (-150..=150).contains(&d) => {
                send_action(action_tx, IpcAction::VolumeDelta(d))
            }
            _ => IpcResponse::err("volume requires exactly one of 'set' (0-150) or 'delta'"),
        },
        IpcRequest::Mute { set } => send_action(action_tx, IpcAction::SetMute(set)),
        IpcRequest::Next => send_action(action_tx, IpcAction::NextTrack),
        IpcRequest::Prev => send_action(action_tx, IpcAction::PrevTrack),
        IpcRequest::Jump { index } => send_action(action_tx, IpcAction::Jump(index)),
        IpcRequest::Append { paths } => match validate_local_paths(&paths) {
            Ok(found) => {
                let notes = found.skip_notices();
                send_with_notes(action_tx, IpcAction::Append(found.tracks), notes)
            }
            Err(e) => IpcResponse::err(e),
        },
        IpcRequest::Load { paths } => match validate_local_paths(&paths) {
            Ok(found) => {
                let notes = found.skip_notices();
                send_with_notes(action_tx, IpcAction::Load(found.tracks), notes)
            }
            Err(e) => IpcResponse::err(e),
        },
    }
}

fn send_action(action_tx: &Sender<IpcEnvelope>, action: IpcAction) -> IpcResponse {
    send_with_notes(action_tx, action, Vec::new())
}

fn send_with_notes(
    action_tx: &Sender<IpcEnvelope>,
    action: IpcAction,
    notes: Vec<String>,
) -> IpcResponse {
    let (reply_tx, reply_rx) = mpsc::sync_channel::<IpcResponse>(1);
    if action_tx
        .send(IpcEnvelope {
            action,
            reply: reply_tx,
            notes,
        })
        .is_err()
    {
        return IpcResponse::err("player is shutting down");
    }

    match reply_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(resp) => resp,
        Err(_) => IpcResponse::err("timed out waiting for player response"),
    }
}

/// Read a single bounded newline-delimited line (`<= MAX_JSON_LINE_BYTES`).
/// One result of `read_bounded_line`.
#[derive(Debug, PartialEq)]
enum JsonLine {
    Line(String),
    /// The line was too long or not UTF-8; it has been consumed, so the next read is the next line.
    Invalid(String),
    Eof,
}

fn read_bounded_line<R: BufRead>(reader: &mut R) -> io::Result<JsonLine> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take((MAX_JSON_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(JsonLine::Eof);
    }
    if buf.len() > MAX_JSON_LINE_BYTES {
        // Discard the rest of the oversized line so it is not read as new requests.
        if buf.last() != Some(&b'\n') {
            reader.skip_until(b'\n')?;
        }
        return Ok(JsonLine::Invalid(format!(
            "request exceeds maximum size of {MAX_JSON_LINE_BYTES} bytes"
        )));
    }
    Ok(match String::from_utf8(buf) {
        Ok(line) => JsonLine::Line(line),
        Err(_) => JsonLine::Invalid("request is not valid UTF-8".to_string()),
    })
}

/// Write one response as a single JSON line.
fn write_json_line<W: Write>(out: &mut W, resp: &impl Serialize) -> io::Result<()> {
    let mut json = serde_json::to_string(resp).map_err(io::Error::other)?;
    json.push('\n');
    out.write_all(json.as_bytes())?;
    out.flush()
}

/// Answer JSON-line requests from `input` on `output` until `input` ends (or fails, or
/// `stop_flag` is set), then ask the player to stop: the parent owns plim's lifetime.
/// A malformed line gets an error reply and the loop carries on.
fn serve_json_lines<R: BufRead, W: Write>(
    mut input: R,
    mut output: W,
    shared: &Arc<RwLock<SharedPlayerState>>,
    action_tx: &Sender<IpcEnvelope>,
    stop_flag: &AtomicBool,
) {
    while !stop_flag.load(Ordering::Relaxed) {
        let resp = match read_bounded_line(&mut input) {
            Ok(JsonLine::Line(line)) if line.trim().is_empty() => continue,
            Ok(JsonLine::Line(line)) => handle_json_line(&line, shared, action_tx),
            Ok(JsonLine::Invalid(err)) => IpcResponse::err(err),
            Ok(JsonLine::Eof) | Err(_) => break,
        };
        if write_json_line(&mut output, &resp).is_err() {
            break;
        }
    }
    let (reply_tx, _) = mpsc::sync_channel(1);
    let _ = action_tx.send(IpcEnvelope {
        action: IpcAction::Stop,
        reply: reply_tx,
        notes: Vec::new(),
    });
}

/// Start cross-platform `--stdio-ipc` loop reading JSON lines on stdin and writing responses on stdout.
pub fn spawn_stdio_ipc(
    shared: Arc<RwLock<SharedPlayerState>>,
    action_tx: Sender<IpcEnvelope>,
    stop_flag: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        serve_json_lines(
            io::stdin().lock(),
            io::stdout(),
            &shared,
            &action_tx,
            &stop_flag,
        );
    })
}

// ============================================================================
// Unix Domain Socket Server & Client (macOS / Linux)
// ============================================================================

#[cfg(unix)]
mod unix_ipc {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct IpcServer {
        socket_path: PathBuf,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl IpcServer {
        pub fn start(
            explicit_path: Option<PathBuf>,
            shared: Arc<RwLock<SharedPlayerState>>,
            action_tx: Sender<IpcEnvelope>,
        ) -> Result<Self, String> {
            let socket_path = match explicit_path {
                Some(path) => {
                    let parent = match path.parent() {
                        Some(p) if !p.as_os_str().is_empty() => p,
                        _ => Path::new("."),
                    };
                    prepare_private_dir(parent)?;
                    path
                }
                None => default_socket_path()?,
            };

            if socket_path.as_os_str().len() > MAX_UNIX_SOCKET_PATH_LEN {
                return Err(format!(
                    "IPC socket path too long ({} bytes, max {}): '{}'",
                    socket_path.as_os_str().len(),
                    MAX_UNIX_SOCKET_PATH_LEN,
                    socket_path.display()
                ));
            }

            // Refuse to clobber a live instance or anything that is not a socket; clean up
            // stale sockets from crashed runs.
            if let Ok(meta) = std::fs::symlink_metadata(&socket_path) {
                if !meta.file_type().is_socket() {
                    return Err(format!(
                        "refusing to replace '{}': it exists and is not a socket",
                        socket_path.display()
                    ));
                }
                if UnixStream::connect(&socket_path).is_ok() {
                    return Err(format!(
                        "another plim instance is already listening on '{}'",
                        socket_path.display()
                    ));
                }
                remove_stale_socket(&socket_path);
            }

            let listener = UnixListener::bind(&socket_path).map_err(|e| {
                format!("failed to bind IPC socket '{}': {e}", socket_path.display())
            })?;

            // Restrict socket permissions strictly to the owning user (0600).
            if let Err(e) =
                std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            {
                drop(listener);
                let _ = std::fs::remove_file(&socket_path);
                return Err(format!(
                    "failed to restrict IPC socket '{}': {e}",
                    socket_path.display()
                ));
            }
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("failed to configure IPC listener: {e}"))?;

            if let Ok(mut guard) = ACTIVE_SOCKET_PATH.lock() {
                *guard = Some(socket_path.clone());
            }

            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            let active_clients = Arc::new(AtomicUsize::new(0));

            let handle = thread::spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            if active_clients.load(Ordering::Acquire) >= MAX_CONCURRENT_CLIENTS {
                                write_single_response(
                                    stream,
                                    &IpcResponse::err("too many concurrent IPC clients"),
                                );
                                continue;
                            }
                            active_clients.fetch_add(1, Ordering::AcqRel);
                            let client_counter = Arc::clone(&active_clients);
                            let client_shared = Arc::clone(&shared);
                            let client_tx = action_tx.clone();
                            thread::spawn(move || {
                                handle_unix_client(stream, client_shared, client_tx);
                                client_counter.fetch_sub(1, Ordering::AcqRel);
                            });
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(25));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            });

            Ok(Self {
                socket_path,
                stop,
                handle: Some(handle),
            })
        }
    }

    impl Drop for IpcServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(&self.socket_path);
            if let Ok(mut guard) = ACTIVE_SOCKET_PATH.lock()
                && guard.as_deref() == Some(self.socket_path.as_path())
            {
                *guard = None;
            }
        }
    }

    fn write_single_response(mut stream: UnixStream, resp: &IpcResponse) {
        let _ = stream.set_write_timeout(Some(SERVER_CLIENT_TIMEOUT));
        let _ = write_json_line(&mut stream, resp);
    }

    fn handle_unix_client(
        mut stream: UnixStream,
        shared: Arc<RwLock<SharedPlayerState>>,
        action_tx: Sender<IpcEnvelope>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(SERVER_CLIENT_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SERVER_CLIENT_TIMEOUT));

        let Ok(read_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(read_stream);

        loop {
            let resp = match read_bounded_line(&mut reader) {
                Ok(JsonLine::Line(line)) if line.trim().is_empty() => continue,
                Ok(JsonLine::Line(line)) => handle_json_line(&line, &shared, &action_tx),
                Ok(JsonLine::Invalid(err)) => IpcResponse::err(err),
                Ok(JsonLine::Eof) | Err(_) => break,
            };
            if write_json_line(&mut stream, &resp).is_err() {
                break;
            }
        }
    }

    /// Resolve the runtime directory for per-PID sockets: `$XDG_RUNTIME_DIR/plim`, else
    /// `$TMPDIR/plim`, else `/tmp/plim-<uid>` (a candidate is skipped only when its variable is
    /// unset or the socket path would be too long). The chosen directory must pass
    /// `prepare_private_dir`; if it does not, this fails rather than trying the next one.
    pub fn ensure_secure_runtime_dir() -> Result<PathBuf, String> {
        let uid = unsafe { libc::geteuid() };
        let from_env = |var: &str| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(|v| PathBuf::from(v).join("plim"))
        };
        let dir = [from_env("XDG_RUNTIME_DIR"), from_env("TMPDIR")]
            .into_iter()
            .flatten()
            .chain(std::iter::once(PathBuf::from(format!("/tmp/plim-{uid}"))))
            // Leave room for `/plim-4294967295.sock` (22 bytes).
            .find(|dir| dir.as_os_str().len() + 22 <= MAX_UNIX_SOCKET_PATH_LEN)
            .ok_or("no runtime directory short enough for a socket path")?;
        prepare_private_dir(&dir)?;
        Ok(dir)
    }

    /// Create `dir` (mode `0700`) if missing, then verify it is a real directory (not a
    /// symlink), owned by the current user, with no group or other permissions.
    pub(super) fn prepare_private_dir(dir: &Path) -> Result<(), String> {
        let shown = dir.display();
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
        {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("failed to create socket dir '{shown}': {e}")),
        }

        let meta = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("failed to inspect socket dir '{shown}': {e}"))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing socket dir '{shown}': not a directory (symlinks are refused)"
            ));
        }
        if meta.uid() != unsafe { libc::geteuid() } {
            return Err(format!(
                "refusing socket dir '{shown}': owned by another user"
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(format!(
                "refusing socket dir '{shown}': mode {:o} lets other users in (it must be 700; \
                 fix it with: chmod 700 '{shown}')",
                meta.mode() & 0o777
            ));
        }
        Ok(())
    }

    /// Remove `path` only if it is a socket (one nobody answered on). Anything else that
    /// happens to sit there is left alone. Returns whether a socket was removed.
    fn remove_stale_socket(path: &Path) -> bool {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path).is_ok(),
            _ => false,
        }
    }

    pub fn default_socket_path() -> Result<PathBuf, String> {
        let dir = ensure_secure_runtime_dir()?;
        Ok(dir.join(format!("plim-{}.sock", std::process::id())))
    }

    #[derive(Debug, Serialize)]
    pub struct DiscoveredInstance {
        pub pid: Option<u32>,
        pub socket: String,
        pub responding: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub note: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub status: Option<StatusSnapshot>,
    }

    fn parse_pid_from_socket_name(path: &Path) -> Option<u32> {
        let name = path.file_name()?.to_str()?;
        let rest = name.strip_prefix("plim-")?.strip_suffix(".sock")?;
        rest.parse().ok()
    }

    pub fn send_request_to_socket(
        socket_path: &Path,
        req: &IpcRequest,
    ) -> Result<IpcResponse, String> {
        let mut stream = UnixStream::connect(socket_path).map_err(|e| {
            if e.kind() == io::ErrorKind::ConnectionRefused && remove_stale_socket(socket_path) {
                format!("stale plim socket cleaned up: '{}'", socket_path.display())
            } else {
                format!(
                    "failed to connect to plim socket '{}': {e}",
                    socket_path.display()
                )
            }
        })?;

        let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));

        write_json_line(&mut stream, req)
            .map_err(|e| format!("failed to send IPC request: {e}"))?;

        let mut reader = BufReader::new(stream);
        match read_bounded_line(&mut reader) {
            Ok(JsonLine::Line(line)) => serde_json::from_str::<IpcResponse>(&line)
                .map_err(|e| format!("invalid JSON response from plim: {e}")),
            Ok(JsonLine::Invalid(e)) => Err(format!("invalid response from plim: {e}")),
            Ok(JsonLine::Eof) => Err("plim closed IPC connection without responding".to_string()),
            Err(_) => {
                let pid_hint = parse_pid_from_socket_name(socket_path)
                    .map(|p| format!(" (pid {p})"))
                    .unwrap_or_default();
                Err(format!(
                    "plim{pid_hint} did not respond within {}ms (possibly suspended with Ctrl+Z)",
                    CLIENT_IO_TIMEOUT.as_millis()
                ))
            }
        }
    }

    fn discover_socket_files() -> Result<Vec<PathBuf>, String> {
        let dir = ensure_secure_runtime_dir()?;
        let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();

        let rd = std::fs::read_dir(&dir)
            .map_err(|e| format!("failed to read IPC dir '{}': {e}", dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            if parse_pid_from_socket_name(&path).is_some() {
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                entries.push((modified, path));
            }
        }

        // Most recently started instance first.
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        Ok(entries.into_iter().map(|(_, p)| p).collect())
    }

    pub fn list_instances() -> Result<Vec<DiscoveredInstance>, String> {
        let sockets = discover_socket_files()?;
        let mut live = Vec::new();

        for sock in sockets {
            let pid = parse_pid_from_socket_name(&sock);
            match UnixStream::connect(&sock) {
                Ok(mut stream) => {
                    let _ = stream.set_read_timeout(Some(CLIENT_IO_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(CLIENT_IO_TIMEOUT));
                    if write_json_line(&mut stream, &IpcRequest::Status).is_err() {
                        continue;
                    }
                    let mut reader = BufReader::new(stream);
                    match read_bounded_line(&mut reader) {
                        Ok(JsonLine::Line(line)) => {
                            if let Ok(resp) = serde_json::from_str::<IpcResponse>(&line)
                                && resp.ok
                            {
                                live.push(DiscoveredInstance {
                                    pid,
                                    socket: sock.to_string_lossy().into_owned(),
                                    responding: true,
                                    note: None,
                                    status: resp.status,
                                });
                            }
                        }
                        _ => {
                            live.push(DiscoveredInstance {
                                pid,
                                socket: sock.to_string_lossy().into_owned(),
                                responding: false,
                                note: Some(
                                    "not responding (possibly suspended with Ctrl+Z)".to_string(),
                                ),
                                status: None,
                            });
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    // Clean up stale socket from a crashed/killed process.
                    remove_stale_socket(&sock);
                }
                Err(_) => {}
            }
        }

        Ok(live)
    }

    pub fn resolve_target_socket(
        pid: Option<u32>,
        explicit_socket: Option<&Path>,
    ) -> Result<PathBuf, String> {
        if let Some(sock) = explicit_socket {
            return Ok(sock.to_path_buf());
        }
        if let Some(p) = pid {
            let dir = ensure_secure_runtime_dir()?;
            let sock = dir.join(format!("plim-{p}.sock"));
            if sock.exists() {
                return Ok(sock);
            }
            return Err(format!("no running plim instance found for pid {p}"));
        }

        let sockets = discover_socket_files()?;
        for sock in sockets {
            match UnixStream::connect(&sock) {
                Ok(_) => return Ok(sock),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    remove_stale_socket(&sock);
                }
                Err(_) => {}
            }
        }
        Err("no running plim instance found".to_string())
    }
}

#[cfg(unix)]
pub use unix_ipc::IpcServer;

#[cfg(not(unix))]
pub struct IpcServer;

#[cfg(not(unix))]
impl IpcServer {
    pub fn start(
        _explicit_path: Option<PathBuf>,
        _shared: Arc<RwLock<SharedPlayerState>>,
        _action_tx: Sender<IpcEnvelope>,
    ) -> Result<Self, String> {
        Err("Unix socket IPC is currently supported on macOS and Linux (use --stdio-ipc on Windows)".to_string())
    }
}

/// Normalize paths on the `plim ctl` client side against the caller's working directory so
/// `plim ctl append ./song.mp3` works even if `plim` was launched from a different directory.
fn normalize_client_paths(raw_paths: &[String]) -> Vec<String> {
    let cwd = std::env::current_dir().ok();
    raw_paths
        .iter()
        .map(|raw| {
            let p = Path::new(raw);
            if p.is_absolute() || is_url(raw) {
                return raw.clone();
            }
            if let Some(base) = &cwd {
                base.join(p).to_string_lossy().into_owned()
            } else {
                raw.clone()
            }
        })
        .collect()
}

/// Execute `plim ctl ...` and print clean JSON to stdout.
pub fn run_ctl(ctl: &CtlArgs) -> Result<(), String> {
    #[cfg(not(unix))]
    {
        let _ = ctl;
        return Err(
            "plim ctl Unix socket IPC is currently supported on macOS and Linux (use --stdio-ipc on Windows)"
                .to_string(),
        );
    }

    #[cfg(unix)]
    {
        if matches!(ctl.action, CtlAction::List) {
            let instances = unix_ipc::list_instances()?;
            let json = serde_json::to_string_pretty(&instances)
                .map_err(|e| format!("failed to format JSON: {e}"))?;
            println!("{json}");
            return Ok(());
        }

        let socket = unix_ipc::resolve_target_socket(ctl.pid, ctl.socket.as_deref())?;
        let req = match &ctl.action {
            CtlAction::List => unreachable!(),
            CtlAction::Status => IpcRequest::Status,
            CtlAction::Pause => IpcRequest::Pause,
            CtlAction::Resume => IpcRequest::Resume,
            CtlAction::Toggle => IpcRequest::Toggle,
            CtlAction::Stop => IpcRequest::Stop,
            CtlAction::Seek { target } => match *target {
                SeekSpec::Delta(d) => IpcRequest::Seek {
                    delta: Some(d),
                    position: None,
                },
                SeekSpec::Absolute(p) => IpcRequest::Seek {
                    delta: None,
                    position: Some(p),
                },
            },
            CtlAction::Volume { value } => match *value {
                VolumeSpec::Set(v) => IpcRequest::Volume {
                    set: Some(v),
                    delta: None,
                },
                VolumeSpec::Delta(d) => IpcRequest::Volume {
                    set: None,
                    delta: Some(d),
                },
            },
            CtlAction::Mute { mode } => IpcRequest::Mute {
                set: match mode {
                    MuteArg::On => Some(true),
                    MuteArg::Off => Some(false),
                    MuteArg::Toggle => None,
                },
            },
            CtlAction::Next => IpcRequest::Next,
            CtlAction::Prev => IpcRequest::Prev,
            CtlAction::Jump { index } => IpcRequest::Jump { index: *index },
            CtlAction::Queue => IpcRequest::Queue,
            CtlAction::Append { paths } => IpcRequest::Append {
                paths: normalize_client_paths(paths),
            },
            CtlAction::Load { paths } => IpcRequest::Load {
                paths: normalize_client_paths(paths),
            },
        };

        let resp = unix_ipc::send_request_to_socket(&socket, &req)?;
        let json = serde_json::to_string_pretty(&resp)
            .map_err(|e| format!("failed to format JSON: {e}"))?;
        println!("{json}");

        if resp.ok {
            Ok(())
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| "IPC command failed".to_string()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_remote_urls_and_control_chars_in_paths() {
        assert!(validate_local_paths(&["https://example.com/a.mp3".to_string()]).is_err());
        assert!(validate_local_paths(&["file:///tmp/a.mp3".to_string()]).is_err());
        assert!(validate_local_paths(&["bad\0path.mp3".to_string()]).is_err());
        assert!(validate_local_paths(&["bad\npath.mp3".to_string()]).is_err());
        assert!(validate_local_paths(&[]).is_err());
    }

    #[test]
    fn json_request_status_and_queue_roundtrip() {
        let shared = Arc::new(RwLock::new(SharedPlayerState::new(
            85,
            true,
            vec![
                PathBuf::from("/music/a.flac"),
                PathBuf::from("/music/b.flac"),
            ],
        )));
        {
            let mut g = shared.write().unwrap();
            g.title = Some("So What".into());
            g.artist = Some("Miles Davis".into());
            g.audio_backend = "coreaudio".into();
            g.audio_device = "Built-in Output".into();
            g.duration_secs = Some(200.0);
            g.path = "/music/a.flac".into();
        }
        let (tx, _rx) = mpsc::channel();

        let status_resp = handle_json_line(r#"{"cmd":"status"}"#, &shared, &tx);
        assert!(status_resp.ok);
        let st = status_resp.status.expect("status payload");
        assert_eq!(st.title.as_deref(), Some("So What"));
        assert_eq!(st.artist.as_deref(), Some("Miles Davis"));
        assert_eq!(st.volume, 85);
        assert_eq!(st.track_count, 2);
        assert!(st.loop_playback);

        let queue_resp = handle_json_line(r#"{"cmd":"queue"}"#, &shared, &tx);
        assert!(queue_resp.ok);
        let q = queue_resp.queue.expect("queue payload");
        assert_eq!(q.len(), 2);
        assert!(q[0].current);
        assert!(!q[1].current);

        let bad_vol = handle_json_line(r#"{"cmd":"volume","set":200}"#, &shared, &tx);
        assert!(!bad_vol.ok);
    }

    #[test]
    fn stdio_loop_survives_bad_lines_and_stops_player_at_eof() {
        // An exactly-at-limit line, an oversized one, a non-UTF-8 one, then a valid request.
        let at_limit = format!("{}\n", " ".repeat(MAX_JSON_LINE_BYTES - 1));
        let mut input = at_limit.into_bytes();
        input.extend(format!("{{\"cmd\":\"{}\"}}\n", "x".repeat(MAX_JSON_LINE_BYTES)).bytes());
        input.extend(b"\xff\xfe\n");
        input.extend(b"{\"cmd\":\"status\"}\n");

        let shared = Arc::new(RwLock::new(SharedPlayerState::new(100, false, vec![])));
        let (tx, rx) = mpsc::channel();
        let mut output = Vec::new();
        let stop = AtomicBool::new(false);
        serve_json_lines(io::Cursor::new(input), &mut output, &shared, &tx, &stop);

        let replies: Vec<IpcResponse> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let errors: Vec<_> = replies.iter().map(|r| r.error.as_deref()).collect();
        assert_eq!(
            errors,
            vec![
                Some("request exceeds maximum size of 65536 bytes"),
                Some("request is not valid UTF-8"),
                None,
            ]
        );
        assert!(replies[2].status.is_some());
        // stdin closing asks the player to stop.
        assert!(matches!(rx.try_recv().unwrap().action, IpcAction::Stop));
    }

    /// A fresh `0700` directory under the system temp dir, unique to this test process.
    #[cfg(unix)]
    fn private_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("plim_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        unix_ipc::prepare_private_dir(&dir).expect("create private test dir");
        dir
    }

    #[cfg(unix)]
    fn test_shared_state() -> Arc<RwLock<SharedPlayerState>> {
        Arc::new(RwLock::new(SharedPlayerState::new(
            100,
            false,
            vec![PathBuf::from("test.wav")],
        )))
    }

    #[cfg(unix)]
    #[test]
    fn explicit_socket_path_never_replaces_a_regular_file() {
        let dir = private_test_dir("notsock");
        let victim = dir.join("victim.sock");
        std::fs::write(&victim, b"precious data").unwrap();
        let (tx, _rx) = mpsc::channel::<IpcEnvelope>();

        assert!(IpcServer::start(Some(victim.clone()), test_shared_state(), tx).is_err());
        // A refused connect (ENOTSOCK on macOS, ECONNREFUSED on Linux) must not delete it either.
        assert!(unix_ipc::send_request_to_socket(&victim, &IpcRequest::Status).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious data");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn socket_dirs_must_be_private_real_directories() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_test_dir("dirs");
        let (tx, _rx) = mpsc::channel::<IpcEnvelope>();

        // Missing directories are created 0700.
        let fresh = dir.join("fresh");
        unix_ipc::prepare_private_dir(&fresh).unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        // An existing group/world-accessible directory is refused, not silently chmod'ed.
        let loose = dir.join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unix_ipc::prepare_private_dir(&loose).is_err());
        assert!(IpcServer::start(Some(loose.join("s.sock")), test_shared_state(), tx).is_err());
        let mode = std::fs::metadata(&loose).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);

        // A symlink to a private directory is refused.
        let link = dir.join("link");
        std::os::unix::fs::symlink(&fresh, &link).unwrap();
        assert!(unix_ipc::prepare_private_dir(&link).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_server_client_roundtrip_and_cleanup() {
        let dir = private_test_dir("roundtrip");
        let sock_path = dir.join("s.sock");
        let shared = test_shared_state();
        let (tx, rx) = mpsc::channel::<IpcEnvelope>();

        let server = IpcServer::start(Some(sock_path.clone()), Arc::clone(&shared), tx)
            .expect("start unix IPC server");
        assert!(sock_path.exists());

        // Spawn tiny mock player responder for mutating command
        let responder = thread::spawn(move || {
            if let Ok(env) = rx.recv_timeout(Duration::from_secs(2)) {
                assert!(matches!(env.action, IpcAction::Pause));
                let _ = env.reply.send(IpcResponse::ok_message("paused"));
            }
        });

        let st_resp = unix_ipc::send_request_to_socket(&sock_path, &IpcRequest::Status)
            .expect("status over socket");
        assert!(st_resp.ok);
        assert_eq!(st_resp.status.unwrap().track_count, 1);

        let pause_resp = unix_ipc::send_request_to_socket(&sock_path, &IpcRequest::Pause)
            .expect("pause over socket");
        assert!(pause_resp.ok);
        assert_eq!(pause_resp.message.as_deref(), Some("paused"));

        responder.join().unwrap();
        drop(server);
        assert!(!sock_path.exists(), "socket should be unlinked on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
