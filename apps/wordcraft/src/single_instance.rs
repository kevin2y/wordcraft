//! One desktop process for files opened from the shell.
//!
//! A normal start takes an exclusive lock in the per-user Craft runtime directory and publishes a
//! `craft-ipc` endpoint there. A later `wordcraft file.docx` (the shell's Open verb, a file-manager
//! double-click) finds that endpoint, sends the paths with `app.activate` and exits. The first
//! process opens the files on its next UI frame and asks its window to come forward.
//!
//! The lock is app-wide, unlike craft-ipc's own per-pid lock: `Discovery::scan` alone would let two
//! processes both start before either published a record. Flags that ask for a separate process
//! (`--control`, `--sample`) skip this module; so does a runtime directory we cannot use, in which
//! case launching a file simply starts its own process as before.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use craft_ipc::client::Client;
use craft_ipc::server::{Activate, Activation, ControlSink, FrameOpen, Frames, Server, ServerConfig};
use craft_ipc::{Discovery, LinkError, RuntimeDir};
use egui::Context;
use serde_json::{Map, Value, json};
use wordcraft_ui_egui::ControlRequest;

/// The app id in the craft-ipc instance record (ids must be lowercase).
const APP: &str = "wordcraft";
/// A shell can pass many files, but not an unbounded number of them into the UI.
const MAX_FILES: usize = 128;
/// A path longer than this is not a file name we should hand to the editor.
const MAX_PATH_BYTES: usize = 16 * 1024;
/// How long a second launch waits for a starting instance to publish its endpoint.
const HANDOFF_WAIT: Duration = Duration::from_secs(3);
const HANDOFF_TICK: Duration = Duration::from_millis(50);
/// How long the IPC helper thread waits for the UI to take a forwarded open.
const UI_ACK_WAIT: Duration = Duration::from_secs(5);

/// Result of the start-up check. `Forwarded` means this process has no window to create.
pub enum Claim {
    Primary(Box<SingleInstance>),
    Forwarded,
}

/// Files a second process handed us, and the channel it waits on for the UI to take them.
pub struct OpenRequest {
    pub files: Vec<PathBuf>,
    pub ack: Sender<()>,
}

/// The lock and endpoint of the one window process. Dropping the lock releases the claim; the
/// endpoint record is removed explicitly in [`SingleInstance::shutdown`].
pub struct SingleInstance {
    lock: Option<File>,
    server: Option<Server>,
    rx: Receiver<OpenRequest>,
    opens: Sender<OpenRequest>,
}

/// An instance that deliberately stays independent (`--control`, `--sample`, or no usable
/// runtime directory): it neither claims the app lock nor publishes an endpoint.
pub fn unmanaged() -> SingleInstance {
    SingleInstance::new(None)
}

impl SingleInstance {
    fn new(lock: Option<File>) -> Self {
        let (tx, rx) = channel();
        Self { lock, server: None, rx, opens: tx }
    }

    /// Start the endpoint once the UI context exists. A process that could not take the lock (or
    /// whose endpoint failed to start) stays a plain, independent instance.
    pub fn start(&mut self, ctx: &Context, control: Sender<ControlRequest>) {
        if self.lock.is_none() {
            return;
        }
        let runtime = match runtime_dir() {
            Ok(r) => r,
            Err(e) => {
                log::warn!("single instance: no runtime directory, other launches will start their own process: {e}");
                self.lock = None;
                return;
            }
        };
        let config = ServerConfig {
            app: APP.into(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            instance: None,
            runtime: Some(runtime),
            tcp_port: None, // The optional --control server keeps its own port and key.
            sink: Arc::new(IpcSink { ctx: ctx.clone(), control }),
            activate: Arc::new(IpcActivate { ctx: ctx.clone(), opens: self.opens.clone() }),
            frames: Arc::new(NoFrames),
        };
        match Server::start(config) {
            Ok(server) => {
                log::info!("single instance: ready for files from other processes");
                self.server = Some(server);
            }
            Err(e) => {
                log::warn!("single instance: no endpoint, other launches will start their own process: {e}");
                self.lock = None;
            }
        }
    }

    /// Up to [`MAX_FILES`] requests for this frame. More stay queued for the next repaint.
    pub fn take_requests(&self) -> Vec<OpenRequest> {
        std::iter::repeat_with(|| self.rx.try_recv()).take(MAX_FILES).map_while(Result::ok).collect()
    }

    /// Remove the instance record before exiting. Safe to call more than once.
    pub fn shutdown(&mut self) {
        if let Some(server) = self.server.take()
            && let Err(e) = server.shutdown()
        {
            log::warn!("single instance: cannot remove endpoint: {e}");
        }
        self.lock = None;
    }
}

/// The shared endpoint directory, or one under an isolated profile: an agent run with
/// `WORDCRAFT_PROFILE_DIR` must not reach the person's window.
fn runtime_dir() -> Result<RuntimeDir, LinkError> {
    match std::env::var_os("WORDCRAFT_PROFILE_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => RuntimeDir::at(PathBuf::from(dir).join("ipc")),
        None => RuntimeDir::resolve(),
    }
}

/// Check for a running instance from the desktop entry point. `files` are the paths this process
/// was started with, including names that aren't valid Unicode.
pub fn claim(files: &[PathBuf]) -> Claim {
    let runtime = match runtime_dir() {
        Ok(r) => r,
        Err(e) => {
            log::warn!("single instance: no runtime directory, this launch is independent: {e}");
            return Claim::Primary(Box::new(SingleInstance::new(None)));
        }
    };
    claim_in(&runtime, files)
}

fn claim_in(runtime: &RuntimeDir, files: &[PathBuf]) -> Claim {
    match acquire_lock(runtime.path()) {
        Ok(Some(file)) => Claim::Primary(Box::new(SingleInstance::new(Some(file)))),
        Ok(None) => {
            if forward_to(runtime, files) {
                Claim::Forwarded
            } else {
                log::warn!("single instance: no running endpoint accepted the files, starting independently");
                Claim::Primary(Box::new(SingleInstance::new(None)))
            }
        }
        Err(e) => {
            log::warn!("single instance: cannot use the app lock, starting independently: {e}");
            Claim::Primary(Box::new(SingleInstance::new(None)))
        }
    }
}

/// `Some` when this process owns the app-wide lock; `None` when another process does.
fn acquire_lock(dir: &Path) -> std::io::Result<Option<File>> {
    let path = dir.join(format!("{APP}-single.lock"));
    let mut open = OpenOptions::new();
    open.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let file = open.open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Try to hand the files to the instance that owns the app lock. Waits briefly because the owner
/// takes the lock before eframe has created the UI context and published its endpoint.
fn forward_to(runtime: &RuntimeDir, files: &[PathBuf]) -> bool {
    forward_from(runtime, files, std::process::id())
}

fn forward_from(runtime: &RuntimeDir, files: &[PathBuf], from_pid: u32) -> bool {
    let end = Instant::now().checked_add(HANDOFF_WAIT).unwrap_or_else(Instant::now);
    loop {
        if let Some(record) = running_instance(runtime, from_pid)
            && Client::connect(&record).and_then(|mut c| c.call("app.activate", activation_params(files))).is_ok()
        {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(HANDOFF_TICK);
    }
}

fn running_instance(runtime: &RuntimeDir, from_pid: u32) -> Option<craft_ipc::InstanceRecord> {
    Discovery::scan(runtime)
        .map_err(|e| log::debug!("single instance: cannot scan instances: {e}"))
        .ok()?
        .into_iter()
        .find(|r| r.app == APP && r.pid != from_pid)
}

fn activation_params(files: &[PathBuf]) -> Value {
    let mut paths = Vec::new();
    let mut raw_paths = Vec::new();
    for path in files.iter().take(MAX_FILES) {
        let absolute = absolute_path(path);
        match absolute.to_str() {
            Some(text) => paths.push(text.to_string()),
            // A name that isn't Unicode travels as bytes; the receiver puts them back before
            // reading the document, as the startup path does (#1440).
            None => raw_paths.push(hex(&path_bytes(&absolute))),
        }
    }
    json!({
        "token": null,
        "from_pid": std::process::id(),
        "open": {"files": paths, "rawFiles": raw_paths},
    })
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(dir) => dir.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// What the UI opens from an `app.activate` request. Unknown keys and malformed entries are
/// ignored; a peer cannot make us allocate or open an unbounded list of paths.
fn parse_open(open: Option<Value>) -> Vec<PathBuf> {
    let Some(open) = open else { return Vec::new() };
    let Some(obj) = open.as_object() else { return Vec::new() };
    let mut files = Vec::new();
    if let Some(list) = obj.get("files").and_then(Value::as_array) {
        for value in list.iter().take(MAX_FILES) {
            let Some(text) = value.as_str() else { continue };
            let text = bounded_str(text);
            if !text.is_empty() {
                files.push(PathBuf::from(text));
            }
        }
    }
    if let Some(list) = obj.get("rawFiles").and_then(Value::as_array) {
        for value in list.iter().take(MAX_FILES.saturating_sub(files.len())) {
            let Some(text) = value.as_str().map(bounded_str) else { continue };
            let Some(bytes) = unhex(text) else { continue };
            if !bytes.is_empty() {
                files.push(path_from_bytes(&bytes));
            }
        }
    }
    files
}

fn bounded_str(text: &str) -> &str {
    if text.len() <= MAX_PATH_BYTES {
        return text;
    }
    let mut end = MAX_PATH_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or("")
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut bytes = Vec::new();
    for unit in path.as_os_str().encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(not(any(unix, windows)))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    let units = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>();
    PathBuf::from(std::ffi::OsString::from_wide(&units))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((b & 0x0f) as u32, 16).unwrap_or('0'));
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 || text.len() > MAX_PATH_BYTES.saturating_mul(2) {
        return None;
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let hi = (pair[0] as char).to_digit(16)?;
            let lo = (pair[1] as char).to_digit(16)?;
            u8::try_from(hi * 16 + lo).ok()
        })
        .collect()
}

/// A craft-ipc control connection uses WordCraft's own control handler, so scripts that find the
/// instance record can use the methods they already know.
struct IpcSink {
    ctx: Context,
    control: Sender<ControlRequest>,
}

impl ControlSink for IpcSink {
    fn submit(&self, method: String, params: Value) -> Option<Receiver<Value>> {
        let (request, reply) = ControlRequest::new(method, params);
        if self.control.send(request).is_err() {
            return None;
        }
        self.ctx.request_repaint();
        Some(reply)
    }
}

/// `app.activate` arrives on a helper thread: hand the paths to the UI and wait, bounded, for the
/// frame that takes them. Focus itself is requested by that frame, not from off the UI thread.
struct IpcActivate {
    ctx: Context,
    opens: Sender<OpenRequest>,
}

impl Activate for IpcActivate {
    fn activate(&self, _token: Option<String>, _from_pid: Option<u32>, open: Option<Value>) -> Activation {
        let files = parse_open(open);
        if files.is_empty() {
            self.ctx.request_repaint();
            return Activation::Requested;
        }
        let (ack, replied) = channel();
        if self.opens.send(OpenRequest { files, ack }).is_err() {
            return Activation::No;
        }
        self.ctx.request_repaint();
        match replied.recv_timeout(UI_ACK_WAIT) {
            Ok(()) => Activation::Requested,
            Err(_) => Activation::No,
        }
    }
}

/// This app has no frames to lend to other Craft apps.
struct NoFrames;

impl Frames for NoFrames {
    fn open(&self, _params: &Map<String, Value>) -> Result<FrameOpen, LinkError> {
        Err(LinkError::NotReady("WordCraft has no frames".into()))
    }
    fn render(&self, _ticket: &str, _header: &Value) -> Result<(Value, Vec<u8>), LinkError> {
        Err(LinkError::NotReady("WordCraft has no frames".into()))
    }
    fn close_ticket(&self, _ticket: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_ipc::server::{Extensions, Limits};

    #[test]
    fn paths_survive_the_hex_wire_format() {
        let path = PathBuf::from("a document with é and 空格.docx");
        assert_eq!(path_from_bytes(&unhex(&hex(&path_bytes(&path))).unwrap()), path);
        let odd = path_from_bytes(&[0xff, 0x00]);
        assert_eq!(hex(&path_bytes(&odd)).len() % 2, 0);
        assert!(unhex("abc").is_none(), "an odd number of hex digits is not a path");
    }

    #[test]
    fn activation_reads_text_and_raw_paths_without_unbounded_allocations() {
        let raw = hex(&path_bytes(Path::new("caf\u{e9}.docx")));
        let open = Some(json!({
            "files": ["plain.docx", 12, "x".repeat(MAX_PATH_BYTES + 10)],
            "rawFiles": [raw, "zz", "0"],
        }));
        let files = parse_open(open);
        assert_eq!(files.first().map(|p| p.to_string_lossy().into_owned()).as_deref(), Some("plain.docx"));
        assert_eq!(files.get(1).map(|p| p.to_string_lossy().into_owned()).as_deref(), Some("x".repeat(MAX_PATH_BYTES).as_str()));
        assert_eq!(files.get(2).map(|p| p.to_string_lossy().into_owned()).as_deref(), Some("caf\u{e9}.docx"));
        assert_eq!(files.len(), 3, "bad entries are skipped, not opened");
    }

    struct Sink;
    impl ControlSink for Sink {
        fn submit(&self, _method: String, _params: Value) -> Option<Receiver<Value>> {
            let (_tx, rx) = channel();
            Some(rx)
        }
    }

    struct GotFiles(Arc<Mutex<Vec<PathBuf>>>);
    impl Activate for GotFiles {
        fn activate(&self, _token: Option<String>, _from_pid: Option<u32>, open: Option<Value>) -> Activation {
            *self.0.lock().unwrap() = parse_open(open);
            Activation::Yes
        }
    }

    #[test]
    fn a_second_launch_hands_its_files_to_the_running_instance() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeDir::at(dir.path()).unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let server = Server::start_with_limits(
            ServerConfig {
                app: APP.into(),
                app_version: env!("CARGO_PKG_VERSION").into(),
                instance: None,
                runtime: Some(runtime.clone()),
                tcp_port: None,
                sink: Arc::new(Sink),
                activate: Arc::new(GotFiles(got.clone())),
                frames: Arc::new(NoFrames),
            },
            Extensions::default(),
            Limits { auth_deadline: Duration::from_secs(2), provider_deadline: Duration::from_secs(2), ..Limits::default() },
        )
        .unwrap();
        let wanted = dir.path().join("letter.docx");
        // 0 stands for a different process: in production `from_pid` is this process's id, so
        // our own record is never mistaken for the instance to hand files to.
        assert!(forward_from(&runtime, std::slice::from_ref(&wanted), 0));
        assert_eq!(*got.lock().unwrap(), vec![wanted]);
        server.shutdown().unwrap();
    }
}
