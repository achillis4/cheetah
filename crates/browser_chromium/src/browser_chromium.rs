//! The Chromium engine for the browser item on Linux. Chromium runs, through the Chromium Embedded
//! Framework, in its own process, `cheetah-chromium-host` (built from `chromium_host/`), which
//! every tab shares: this crate starts it with the first tab and stops it with the last, forwards
//! commands and input, and draws the frames the host shares through memory.

#![cfg(target_os = "linux")]

use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    ops::Range,
    os::unix::fs::{FileExt as _, OpenOptionsExt as _},
    path::PathBuf,
    process::Stdio,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use browser::{
    BrowserEngine, BrowserEngineProvider, BrowserEvent, BrowserInput, BrowserRequest,
    BrowserSettings, Download, DownloadState, EngineChannels, FileRequest, PageEdit, PageMenu,
    PermissionKind, ScriptDialog, ScriptDialogKind, ZoomChange,
};
use futures::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    select_biased,
    stream::FuturesUnordered,
};
use gpui::{
    App, AppContext as _, Bounds, CursorStyle, MouseButton, NavigationDirection, Pixels, Point,
    SurfaceFrame, SurfaceId, Task, Window, point, px, size,
};
use serde::{Deserialize, Serialize};
use settings::Settings as _;

const HOST_BINARY: &str = "cheetah-chromium-host";
/// Next to Cheetah's executable, with the libraries and resources Chromium loads.
const HOST_DIRECTORY: &str = "cheetah-chromium-host";

const PROFILE_VARIABLE: &str = "CHEETAH_BROWSER_PROFILE";
const SOFTWARE_WEBGL_VARIABLE: &str = "CHEETAH_BROWSER_SOFTWARE_WEBGL";
const CLEAR_ARGUMENT: &str = "--clear-data";
const DEBUGGING_PORT_VARIABLE: &str = "CHEETAH_BROWSER_DEBUGGING_PORT";
const DOWNLOADS_VARIABLE: &str = "CHEETAH_BROWSER_DOWNLOADS";

pub fn init(cx: &mut App) {
    browser::set_engine_provider(ChromiumProvider::default(), cx);
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostCommand {
    Create,
    Close,
    Navigate {
        url: String,
    },
    Back,
    Forward,
    Reload,
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
    Visible {
        visible: bool,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseButton {
        x: f32,
        y: f32,
        button: u16,
        down: bool,
    },
    Wheel {
        x: f32,
        y: f32,
        dx: f64,
        dy: f64,
    },
    Key {
        key: String,
        text: Option<String>,
        down: bool,
        shift: bool,
        control: bool,
        alt: bool,
        meta: bool,
    },
    Focus,
    Blur,
    AnswerDialog {
        accept: bool,
        text: Option<String>,
    },
    ChooseFiles {
        paths: Vec<String>,
    },
    CancelDownload {
        id: u32,
    },
    Find {
        text: String,
        from_match: bool,
        forward: bool,
    },
    StopFinding,
    OpenDevTools {
        tools: u64,
        x: Option<i32>,
        y: Option<i32>,
    },
    Inspect {
        x: i32,
        y: i32,
    },
    AnswerPermission {
        id: u64,
        answer: HostPermissionAnswer,
    },
    /// The selection is in UTF-16 units.
    ComposeText {
        text: String,
        selection_start: usize,
        selection_end: usize,
    },
    CommitText {
        text: String,
    },
    FinishComposing,
    Zoom {
        change: Zoom,
    },
    Download {
        url: String,
    },
    Edit {
        edit: HostEdit,
    },
    ReplaceMisspelling {
        replacement: String,
    },
    AddToDictionary {
        word: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostPermissionAnswer {
    Allow,
    Block,
    Dismiss,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HostPermission {
    Camera,
    Microphone,
    Clipboard,
}

/// `None` for a combination that Chromium doesn't ask for.
fn permission_kind(permissions: &[HostPermission]) -> Option<PermissionKind> {
    match permissions {
        [HostPermission::Camera] => Some(PermissionKind::Camera),
        [HostPermission::Microphone] => Some(PermissionKind::Microphone),
        [HostPermission::Camera, HostPermission::Microphone] => {
            Some(PermissionKind::CameraAndMicrophone)
        }
        [HostPermission::Clipboard] => Some(PermissionKind::Clipboard),
        _ => None,
    }
}

#[derive(Debug, Serialize)]
struct Outgoing {
    tab: u64,
    #[serde(flatten)]
    command: HostCommand,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DialogKind {
    Alert,
    Confirm,
    Prompt,
    Leave,
    Reload,
    FolderUploadUnsupported,
}

#[derive(Debug, Deserialize)]
struct HostMenu {
    x: f32,
    y: f32,
    link_url: Option<String>,
    image_url: Option<String>,
    misspelled_word: Option<String>,
    spelling_suggestions: Vec<String>,
    is_editable: bool,
    edits: Vec<HostEdit>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum HostEdit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Zoom {
    In,
    Out,
    Reset,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HostDownloadState {
    InProgress,
    Complete,
    Cancelled,
    Failed,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FileDialogKind {
    Open,
    OpenMultiple,
    Save,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostEvent {
    Ready,
    Title {
        title: String,
    },
    Url {
        url: String,
    },
    Loading {
        loading: bool,
    },
    History {
        can_go_back: bool,
        can_go_forward: bool,
    },
    Frame {
        surface: i32,
        width: u32,
        height: u32,
    },
    Cursor {
        cursor: String,
    },
    Tooltip {
        text: String,
    },
    Dialog {
        kind: DialogKind,
        url: String,
        message: String,
        default_text: String,
    },
    DialogClosed,
    Menu(HostMenu),
    Matches {
        selected: usize,
        count: usize,
    },
    ZoomLevel {
        percent: u32,
    },
    Closed,
    Permission {
        id: u64,
        url: String,
        permissions: Vec<HostPermission>,
    },
    /// Where the text being composed starts, in logical pixels.
    CompositionBounds {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    OpenTab {
        url: String,
        in_background: bool,
    },
    Download {
        id: u32,
        path: PathBuf,
        received: u64,
        total: Option<u64>,
        state: HostDownloadState,
    },
    FileDialog {
        kind: FileDialogKind,
        suggested_name: Option<String>,
    },
    Crashed {
        reason: String,
    },
}

#[derive(Debug, Deserialize)]
struct Incoming {
    #[serde(default)]
    tab: u64,
    #[serde(flatten)]
    event: HostEvent,
}

struct TabChannel {
    events: mpsc::UnboundedSender<BrowserEvent>,
    surface_id: SurfaceId,
    latest_frame: LatestFrame,
}

/// A page's request, on its way to the main thread.
struct PermissionQuestion {
    tab: u64,
    origin: String,
    kind: PermissionKind,
    answer: oneshot::Sender<bool>,
}

/// Only the main thread can use these.
type TabRequests = Rc<RefCell<HashMap<u64, mpsc::UnboundedSender<BrowserRequest>>>>;
type LatestFrame = Arc<Mutex<Option<SurfaceFrame>>>;
type Tabs = Arc<Mutex<HashMap<u64, TabChannel>>>;

/// Where the host is: next to Cheetah's executable when installed, or in `chromium_host/`'s build
/// output when running from the repository.
fn host_binary() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CHEETAH_CHROMIUM_HOST") {
        return Ok(PathBuf::from(path));
    }
    let bundled = std::env::current_exe()?
        .parent()
        .map(|directory| directory.join(HOST_DIRECTORY).join(HOST_BINARY));
    if let Some(bundled) = bundled.filter(|path| path.exists()) {
        return Ok(bundled);
    }
    let built = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../chromium_host/target/bundle")
        .join(HOST_BINARY);
    if built.exists() {
        return Ok(built);
    }
    Err(anyhow!(
        "{HOST_BINARY} was not found; build it with script/build-chromium-host"
    ))
}

fn profile_directory() -> PathBuf {
    paths::data_dir().join("browser")
}

fn downloads_directory() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| paths::home_dir().join("Downloads"))
}

/// The host process. Every Chromium tab holds it, and the last one to close stops it.
struct Host {
    // Saves its profile and stops by itself once its input closes.
    _child: smol::process::Child,
    commands: mpsc::UnboundedSender<Outgoing>,
    tabs: Tabs,
    running: Arc<AtomicBool>,
    requests: TabRequests,
    _tasks: [Task<()>; 3],
}

impl Host {
    /// With a port, a host for the pages being debugged, which has a profile of its own.
    fn start(debugging_port: Option<u16>, cx: &mut App) -> Result<Self> {
        let binary = host_binary()?;
        let mut command = smol::process::Command::new(&binary);
        if BrowserSettings::get_global(cx).software_webgl {
            command.env(SOFTWARE_WEBGL_VARIABLE, "1");
        }
        let mut profile = profile_directory();
        if let Some(port) = debugging_port {
            command.env(DEBUGGING_PORT_VARIABLE, port.to_string());
            profile = profile.with_file_name("browser-debug");
        } else {
            command.env_remove(DEBUGGING_PORT_VARIABLE);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env(PROFILE_VARIABLE, profile)
            .env(DOWNLOADS_VARIABLE, downloads_directory())
            .spawn()
            .with_context(|| format!("starting {}", binary.display()))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;

        let (commands, mut command_queue) = mpsc::unbounded::<Outgoing>();
        let write_task = cx.background_spawn(async move {
            while let Some(command) = command_queue.next().await {
                let mut line = match serde_json::to_string(&command) {
                    Ok(line) => line,
                    Err(error) => {
                        log::error!("could not encode {command:?}: {error}");
                        continue;
                    }
                };
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let tabs = Tabs::default();
        let running = Arc::new(AtomicBool::new(true));
        let (questions, mut asked) = mpsc::unbounded::<PermissionQuestion>();
        let read_task = cx.background_spawn(read_events(
            child.id(),
            smol::io::BufReader::new(stdout),
            tabs.clone(),
            running.clone(),
            commands.clone(),
            questions,
        ));
        let requests = TabRequests::default();
        let ask_task = cx.spawn({
            let requests = requests.clone();
            async move |_| {
                while let Some(question) = asked.next().await {
                    if let Some(requests) = requests.borrow().get(&question.tab) {
                        let request = BrowserRequest::Permission {
                            origin: question.origin,
                            kind: question.kind,
                            done: question.answer,
                        };
                        requests.unbounded_send(request).ok();
                    }
                }
            }
        });

        Ok(Self {
            _child: child,
            commands,
            tabs,
            running,
            requests,
            _tasks: [write_task, read_task, ask_task],
        })
    }

    fn send(&self, tab: u64, command: HostCommand) {
        if self
            .commands
            .unbounded_send(Outgoing { tab, command })
            .is_err()
        {
            log::debug!("the Chromium host has stopped");
        }
    }
}

/// Copies a frame out of the file the host shares it in. The host writes the next two frames into
/// other files, so this one stays whole unless Cheetah falls that far behind.
fn read_frame(
    host_process: u32,
    surface_id: SurfaceId,
    descriptor: i32,
    width: u32,
    height: u32,
) -> Result<SurfaceFrame> {
    // After a resize the host may have reused the descriptor, and opening a pipe could block.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/{host_process}/fd/{descriptor}"))?;
    let length = usize::try_from(
        u64::from(width) * u64::from(height) * u64::from(SurfaceFrame::BYTES_PER_PIXEL),
    )?;
    let mut bytes = vec![0; length];
    file.read_exact_at(&mut bytes, 0)?;
    SurfaceFrame::new(surface_id, width, height, bytes)
}

fn cursor_style(name: &str) -> CursorStyle {
    match name {
        "pointer" => CursorStyle::PointingHand,
        "text" => CursorStyle::IBeam,
        "vertical-text" => CursorStyle::IBeamCursorForVerticalLayout,
        "crosshair" => CursorStyle::Crosshair,
        "grab" => CursorStyle::OpenHand,
        "grabbing" => CursorStyle::ClosedHand,
        "e-resize" => CursorStyle::ResizeRight,
        "w-resize" => CursorStyle::ResizeLeft,
        "n-resize" => CursorStyle::ResizeUp,
        "s-resize" => CursorStyle::ResizeDown,
        "ew-resize" => CursorStyle::ResizeLeftRight,
        "ns-resize" => CursorStyle::ResizeUpDown,
        "nwse-resize" => CursorStyle::ResizeUpLeftDownRight,
        "nesw-resize" => CursorStyle::ResizeUpRightDownLeft,
        "col-resize" => CursorStyle::ResizeColumn,
        "row-resize" => CursorStyle::ResizeRow,
        "not-allowed" => CursorStyle::OperationNotAllowed,
        "copy" => CursorStyle::DragCopy,
        "alias" => CursorStyle::DragLink,
        "context-menu" => CursorStyle::ContextualMenu,
        _ => CursorStyle::Arrow,
    }
}

async fn read_events(
    host_process: u32,
    stdout: impl AsyncBufRead + Unpin,
    tabs: Tabs,
    running: Arc<AtomicBool>,
    commands: mpsc::UnboundedSender<Outgoing>,
    questions: mpsc::UnboundedSender<PermissionQuestion>,
) {
    let mut stop_reason = String::from("The Chromium process stopped.");
    let mut lines = stdout.lines();
    let mut answers = FuturesUnordered::new();
    loop {
        let line = select_biased! {
            (tab, id, answer) = answers.select_next_some() => {
                let answer = match answer {
                    Ok(true) => HostPermissionAnswer::Allow,
                    Ok(false) => HostPermissionAnswer::Block,
                    Err(oneshot::Canceled) => HostPermissionAnswer::Dismiss,
                };
                let command = HostCommand::AnswerPermission { id, answer };
                commands.unbounded_send(Outgoing { tab, command }).ok();
                continue;
            }
            line = lines.next().fuse() => line,
        };
        let Some(Ok(line)) = line else { break };
        let Incoming { tab, event } = match serde_json::from_str::<Incoming>(&line) {
            Ok(incoming) => incoming,
            Err(error) => {
                log::error!("bad event from the Chromium host {line:?}: {error}");
                continue;
            }
        };
        let Ok(tabs) = tabs.lock() else { break };
        let event = match event {
            HostEvent::Ready => continue,
            HostEvent::Crashed { reason } if tab == 0 => {
                stop_reason = reason;
                continue;
            }
            HostEvent::Crashed { reason } => BrowserEvent::Crashed(reason),
            HostEvent::Title { title } => BrowserEvent::TitleChanged(title),
            HostEvent::Url { url } => BrowserEvent::UrlChanged(url),
            HostEvent::Cursor { cursor } => BrowserEvent::CursorChanged(cursor_style(&cursor)),
            HostEvent::Tooltip { text } => BrowserEvent::TooltipChanged(text),
            HostEvent::Dialog {
                kind,
                url,
                message,
                default_text,
            } => BrowserEvent::DialogRequested(ScriptDialog {
                kind: match kind {
                    DialogKind::Alert => ScriptDialogKind::Alert,
                    DialogKind::Confirm => ScriptDialogKind::Confirm,
                    DialogKind::Prompt => ScriptDialogKind::Prompt { default_text },
                    DialogKind::Leave => ScriptDialogKind::LeavePage { reloading: false },
                    DialogKind::Reload => ScriptDialogKind::LeavePage { reloading: true },
                    DialogKind::FolderUploadUnsupported => {
                        ScriptDialogKind::FolderUploadUnsupported
                    }
                },
                url,
                message,
            }),
            HostEvent::DialogClosed => BrowserEvent::DialogClosed,
            HostEvent::Closed => BrowserEvent::Closed,
            HostEvent::Permission {
                id,
                url,
                permissions,
            } => {
                let (answer, answered) = oneshot::channel();
                if let Some(kind) = permission_kind(&permissions) {
                    let question = PermissionQuestion {
                        tab,
                        origin: url.trim_end_matches('/').to_string(),
                        kind,
                        answer,
                    };
                    questions.unbounded_send(question).ok();
                }
                // Dropping `answer` answers as well, or the page would wait forever.
                answers.push(answered.map(move |answer| (tab, id, answer)));
                continue;
            }
            HostEvent::CompositionBounds {
                x,
                y,
                width,
                height,
            } => BrowserEvent::CompositionMoved(Bounds {
                origin: point(px(x as f32), px(y as f32)),
                size: size(px(width as f32), px(height as f32)),
            }),
            HostEvent::ZoomLevel { percent } => BrowserEvent::ZoomChanged(percent),
            HostEvent::Matches { selected, count } => {
                BrowserEvent::MatchesFound { selected, count }
            }
            HostEvent::Menu(menu) => BrowserEvent::MenuRequested(PageMenu {
                position: point(px(menu.x), px(menu.y)),
                link_url: menu.link_url,
                image_url: menu.image_url,
                misspelled_word: menu.misspelled_word,
                spelling_suggestions: menu.spelling_suggestions,
                is_editable: menu.is_editable,
                edits: menu
                    .edits
                    .into_iter()
                    .map(|edit| match edit {
                        HostEdit::Undo => PageEdit::Undo,
                        HostEdit::Redo => PageEdit::Redo,
                        HostEdit::Cut => PageEdit::Cut,
                        HostEdit::Copy => PageEdit::Copy,
                        HostEdit::Paste => PageEdit::Paste,
                        HostEdit::SelectAll => PageEdit::SelectAll,
                    })
                    .collect(),
            }),
            HostEvent::OpenTab { url, in_background } => {
                BrowserEvent::TabRequested { url, in_background }
            }
            HostEvent::Download {
                id,
                path,
                received,
                total,
                state,
            } => BrowserEvent::DownloadChanged(Download {
                id,
                path,
                received_bytes: received,
                total_bytes: total,
                state: match state {
                    HostDownloadState::InProgress => DownloadState::InProgress,
                    HostDownloadState::Complete => DownloadState::Complete,
                    HostDownloadState::Cancelled => DownloadState::Cancelled,
                    HostDownloadState::Failed => DownloadState::Failed,
                },
            }),
            HostEvent::FileDialog {
                kind,
                suggested_name,
            } => BrowserEvent::FilesRequested(match kind {
                FileDialogKind::Open => FileRequest::Open { multiple: false },
                FileDialogKind::OpenMultiple => FileRequest::Open { multiple: true },
                FileDialogKind::Save => FileRequest::Save { suggested_name },
            }),
            HostEvent::Loading { loading } => BrowserEvent::LoadingChanged(loading),
            HostEvent::History {
                can_go_back,
                can_go_forward,
            } => BrowserEvent::NavigationChanged {
                can_go_back,
                can_go_forward,
            },
            HostEvent::Frame {
                surface,
                width,
                height,
            } => {
                let Some(channel) = tabs.get(&tab) else {
                    continue;
                };
                match read_frame(host_process, channel.surface_id, surface, width, height) {
                    Ok(frame) => {
                        if let Ok(mut latest_frame) = channel.latest_frame.lock() {
                            *latest_frame = Some(frame);
                        }
                    }
                    Err(error) => {
                        // The host gives a tab's files up when it is resized or hidden.
                        log::debug!("skipping a Chromium frame: {error:#}");
                        continue;
                    }
                }
                BrowserEvent::FrameReady
            }
        };
        // A closed tab's events can still arrive.
        if let Some(channel) = tabs.get(&tab) {
            channel.events.unbounded_send(event).ok();
        }
    }
    running.store(false, Ordering::Release);
    if let Ok(tabs) = tabs.lock() {
        for channel in tabs.values() {
            channel
                .events
                .unbounded_send(BrowserEvent::Crashed(stop_reason.clone()))
                .ok();
        }
    }
}

#[derive(Default)]
struct ChromiumProvider {
    host: RefCell<Weak<Host>>,
    debugging_host: RefCell<Weak<Host>>,
    debugging_port: std::cell::OnceCell<u16>,
}

impl ChromiumProvider {
    fn host(&self, debugging_port: Option<u16>, cx: &mut App) -> Result<Rc<Host>> {
        let slot = if debugging_port.is_some() {
            &self.debugging_host
        } else {
            &self.host
        };
        let running = slot
            .borrow()
            .upgrade()
            .filter(|host| host.running.load(Ordering::Acquire));
        if let Some(host) = running {
            return Ok(host);
        }
        let host = Rc::new(Host::start(debugging_port, cx)?);
        *slot.borrow_mut() = Rc::downgrade(&host);
        Ok(host)
    }
}

impl BrowserEngineProvider for ChromiumProvider {
    fn name(&self) -> &'static str {
        "Chromium"
    }

    fn create(
        &self,
        channels: EngineChannels,
        _: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        let engine = ChromiumEngine::new(self.host(None, cx)?, channels);
        engine.send(HostCommand::Create);
        Ok(Box::new(engine))
    }

    fn create_with_storage(
        &self,
        channels: EngineChannels,
        storage: &browser::PageStorage,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        match storage {
            browser::PageStorage::Debugging => {
                let port = self.debugging_port()?;
                let engine = ChromiumEngine::new(self.host(Some(port), cx)?, channels);
                engine.send(HostCommand::Create);
                Ok(Box::new(engine))
            }
            browser::PageStorage::Shared => self.create(channels, window, cx),
            browser::PageStorage::Ephemeral(partition) => {
                self.create_private(channels, partition, window, cx)
            }
            browser::PageStorage::Named(_) => {
                anyhow::bail!("The Chromium engine can't keep storage apart for each workspace.")
            }
        }
    }

    fn debugging_port(&self) -> Result<u16> {
        if let Some(port) = self.debugging_port.get() {
            return Ok(*port);
        }
        let port = browser::free_port()?;
        Ok(*self.debugging_port.get_or_init(|| port))
    }

    fn shows_files(&self) -> bool {
        true
    }

    fn stops_to_clear_storage(&self) -> bool {
        true
    }

    fn clear_storage(&self, cx: &mut App) -> Task<Result<()>> {
        cx.background_spawn(async move {
            // It waits for the host that is stopping to let go of the profile.
            let output = smol::process::Command::new(host_binary()?)
                .arg(CLEAR_ARGUMENT)
                .env(PROFILE_VARIABLE, profile_directory())
                .output()
                .await?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(())
        })
    }
}

struct ChromiumEngine {
    host: Rc<Host>,
    tab: u64,
    latest_frame: LatestFrame,
}

impl ChromiumEngine {
    /// The host has no page for it yet.
    fn new(host: Rc<Host>, channels: EngineChannels) -> Self {
        static NEXT_TAB: AtomicU64 = AtomicU64::new(1);
        let tab = NEXT_TAB.fetch_add(1, Ordering::Relaxed);
        let latest_frame = Arc::new(Mutex::new(None));
        host.requests.borrow_mut().insert(tab, channels.requests);
        if let Ok(mut tabs) = host.tabs.lock() {
            tabs.insert(
                tab,
                TabChannel {
                    events: channels.events,
                    surface_id: SurfaceId::new(),
                    latest_frame: latest_frame.clone(),
                },
            );
        }
        Self {
            host,
            tab,
            latest_frame,
        }
    }

    fn send(&self, command: HostCommand) {
        self.host.send(self.tab, command);
    }
}

impl BrowserEngine for ChromiumEngine {
    fn is_running(&self) -> bool {
        self.host.running.load(Ordering::Acquire)
    }

    fn navigate(&mut self, url: &str) {
        self.send(HostCommand::Navigate {
            url: url.to_string(),
        });
    }

    fn go_back(&mut self) {
        self.send(HostCommand::Back);
    }

    fn go_forward(&mut self) {
        self.send(HostCommand::Forward);
    }

    fn reload(&mut self) {
        self.send(HostCommand::Reload);
    }

    fn stop(&mut self) {}

    fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &mut Window) {
        let scale = window.scale_factor();
        self.send(HostCommand::Resize {
            width: (f32::from(bounds.size.width) * scale).round() as u32,
            height: (f32::from(bounds.size.height) * scale).round() as u32,
            scale,
        });
    }

    fn set_visible(&mut self, visible: bool) {
        // The host sends a new frame when the tab is shown again.
        if !visible && let Ok(mut latest_frame) = self.latest_frame.lock() {
            *latest_frame = None;
        }
        self.send(HostCommand::Visible { visible });
    }

    fn focus(&mut self, _: &mut Window) {
        self.send(HostCommand::Focus);
    }

    fn blur(&mut self) {
        self.send(HostCommand::Blur);
    }

    fn answer_dialog(&mut self, accept: bool, text: Option<String>) {
        self.send(HostCommand::AnswerDialog { accept, text });
    }

    fn choose_files(&mut self, paths: Vec<PathBuf>) {
        let paths = paths
            .into_iter()
            .filter_map(|path| match path.into_os_string().into_string() {
                Ok(path) => Some(path),
                Err(path) => {
                    log::error!("Chromium can't open {path:?}: its name isn't valid text");
                    None
                }
            })
            .collect();
        self.send(HostCommand::ChooseFiles { paths });
    }

    fn cancel_download(&mut self, id: u32) {
        self.send(HostCommand::CancelDownload { id });
    }

    fn download(&mut self, url: &str) {
        self.send(HostCommand::Download {
            url: url.to_string(),
        });
    }

    fn compose_text(&mut self, text: &str, selection: Range<usize>) {
        self.send(HostCommand::ComposeText {
            text: text.to_string(),
            selection_start: selection.start,
            selection_end: selection.end,
        });
    }

    fn commit_text(&mut self, text: &str) {
        self.send(HostCommand::CommitText {
            text: text.to_string(),
        });
    }

    fn finish_composing(&mut self) {
        self.send(HostCommand::FinishComposing);
    }

    fn can_open_dev_tools(&self) -> bool {
        true
    }

    fn open_dev_tools(
        &mut self,
        inspect_at: Option<Point<Pixels>>,
        channels: EngineChannels,
    ) -> Option<Box<dyn BrowserEngine>> {
        let tools = ChromiumEngine::new(self.host.clone(), channels);
        self.send(HostCommand::OpenDevTools {
            tools: tools.tab,
            x: inspect_at.map(|position| f32::from(position.x) as i32),
            y: inspect_at.map(|position| f32::from(position.y) as i32),
        });
        Some(Box::new(tools))
    }

    fn inspect(&mut self, position: Point<Pixels>) {
        self.send(HostCommand::Inspect {
            x: f32::from(position.x) as i32,
            y: f32::from(position.y) as i32,
        });
    }

    fn can_zoom(&self) -> bool {
        true
    }

    fn zoom(&mut self, change: ZoomChange) {
        self.send(HostCommand::Zoom {
            change: match change {
                ZoomChange::In => Zoom::In,
                ZoomChange::Out => Zoom::Out,
                ZoomChange::Reset => Zoom::Reset,
            },
        });
    }

    fn can_find(&self) -> bool {
        true
    }

    fn find(&mut self, text: &str, from_match: bool, forward: bool) {
        self.send(HostCommand::Find {
            text: text.to_string(),
            from_match,
            forward,
        });
    }

    fn stop_finding(&mut self) {
        self.send(HostCommand::StopFinding);
    }

    fn edit(&mut self, edit: PageEdit) {
        self.send(HostCommand::Edit {
            edit: match edit {
                PageEdit::Undo => HostEdit::Undo,
                PageEdit::Redo => HostEdit::Redo,
                PageEdit::Cut => HostEdit::Cut,
                PageEdit::Copy => HostEdit::Copy,
                PageEdit::Paste => HostEdit::Paste,
                PageEdit::SelectAll => HostEdit::SelectAll,
            },
        });
    }

    fn replace_misspelling(&mut self, replacement: &str) {
        self.send(HostCommand::ReplaceMisspelling {
            replacement: replacement.to_string(),
        });
    }

    fn add_to_dictionary(&mut self, word: &str) {
        self.send(HostCommand::AddToDictionary {
            word: word.to_string(),
        });
    }

    fn frame(&mut self) -> Option<SurfaceFrame> {
        self.latest_frame.lock().ok()?.clone()
    }

    fn handle_input(&mut self, input: BrowserInput) {
        let command = match input {
            BrowserInput::MouseMove { position } => HostCommand::MouseMove {
                x: position.x.into(),
                y: position.y.into(),
            },
            BrowserInput::MouseDown {
                position, button, ..
            }
            | BrowserInput::MouseUp { position, button } => HostCommand::MouseButton {
                x: position.x.into(),
                y: position.y.into(),
                button: match button {
                    MouseButton::Left => 0,
                    MouseButton::Middle => 1,
                    MouseButton::Right => 2,
                    MouseButton::Navigate(NavigationDirection::Back) => 3,
                    MouseButton::Navigate(NavigationDirection::Forward) => 4,
                },
                down: matches!(input, BrowserInput::MouseDown { .. }),
            },
            BrowserInput::Scroll { position, delta } => HostCommand::Wheel {
                x: position.x.into(),
                y: position.y.into(),
                dx: f32::from(delta.x).into(),
                dy: f32::from(delta.y).into(),
            },
            BrowserInput::KeyDown { keystroke } => key_command(keystroke, true),
            BrowserInput::KeyUp { keystroke } => key_command(keystroke, false),
        };
        self.send(command);
    }
}

fn key_command(keystroke: gpui::Keystroke, down: bool) -> HostCommand {
    HostCommand::Key {
        key: keystroke.key,
        text: keystroke.key_char,
        down,
        shift: keystroke.modifiers.shift,
        control: keystroke.modifiers.control,
        alt: keystroke.modifiers.alt,
        meta: keystroke.modifiers.platform,
    }
}

impl Drop for ChromiumEngine {
    fn drop(&mut self) {
        if let Ok(mut tabs) = self.host.tabs.lock() {
            tabs.remove(&self.tab);
        }
        self.host.requests.borrow_mut().remove(&self.tab);
        self.send(HostCommand::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_commands_name_their_tab() {
        let line = serde_json::to_string(&Outgoing {
            tab: 4,
            command: HostCommand::Visible { visible: true },
        })
        .unwrap();
        assert_eq!(line, r#"{"tab":4,"type":"visible","visible":true}"#);
    }

    #[test]
    fn test_events_parse() {
        let incoming: Incoming =
            serde_json::from_str(r#"{"tab":2,"type":"frame","surface":7,"width":10,"height":20}"#)
                .unwrap();
        assert_eq!(incoming.tab, 2);
        assert!(matches!(
            incoming.event,
            HostEvent::Frame {
                surface: 7,
                width: 10,
                height: 20
            }
        ));
    }

    #[test]
    fn test_pages_choose_the_pointer_and_tooltip() {
        let (events, mut received) = mpsc::unbounded();
        let tabs = Tabs::default();
        tabs.lock().unwrap().insert(
            1,
            TabChannel {
                events,
                surface_id: SurfaceId::new(),
                latest_frame: LatestFrame::default(),
            },
        );
        let output = concat!(
            r#"{"tab":1,"type":"cursor","cursor":"pointer"}"#,
            "\n",
            r#"{"tab":1,"type":"cursor","cursor":"zoom-in"}"#,
            "\n",
            r#"{"tab":1,"type":"tooltip","text":"More"}"#,
            "\n",
        );
        smol::block_on(read_events(
            0,
            output.as_bytes(),
            tabs,
            Arc::new(AtomicBool::new(true)),
            mpsc::unbounded().0,
            mpsc::unbounded().0,
        ));
        let mut next = || received.try_recv().unwrap();
        assert_eq!(
            next(),
            BrowserEvent::CursorChanged(CursorStyle::PointingHand)
        );
        assert_eq!(next(), BrowserEvent::CursorChanged(CursorStyle::Arrow));
        assert_eq!(next(), BrowserEvent::TooltipChanged("More".into()));
    }

    #[test]
    fn test_pages_ask_for_permissions() {
        let (events, _) = mpsc::unbounded();
        let (questions, mut asked) = mpsc::unbounded();
        let (commands, mut sent) = mpsc::unbounded();
        let tabs = Tabs::default();
        tabs.lock().unwrap().insert(
            1,
            TabChannel {
                events,
                surface_id: SurfaceId::new(),
                latest_frame: LatestFrame::default(),
            },
        );
        let (mut output, input) = smol::net::unix::UnixStream::pair().unwrap();
        smol::block_on(async {
            let reading = read_events(
                0,
                smol::io::BufReader::new(input),
                tabs,
                Arc::new(AtomicBool::new(true)),
                commands,
                questions,
            );
            let answering = async {
                for (id, permissions, expected, answer) in [
                    (
                        1,
                        r#""camera","microphone""#,
                        PermissionKind::CameraAndMicrophone,
                        Some(true),
                    ),
                    (2, r#""clipboard""#, PermissionKind::Clipboard, Some(false)),
                    (3, r#""camera""#, PermissionKind::Camera, None),
                ] {
                    let request = format!(
                        r#"{{"tab":1,"type":"permission","id":{id},"url":"https://a.example/","permissions":[{permissions}]}}"#
                    );
                    output.write_all(request.as_bytes()).await.unwrap();
                    output.write_all(b"\n").await.unwrap();
                    let question = asked.next().await.unwrap();
                    assert_eq!(
                        (question.tab, question.origin.as_str()),
                        (1, "https://a.example")
                    );
                    assert!(question.kind == expected);
                    match answer {
                        Some(answer) => question.answer.send(answer).unwrap(),
                        None => drop(question.answer),
                    }
                    let command = sent.next().await.unwrap();
                    let expected = match answer {
                        Some(true) => "allow",
                        Some(false) => "block",
                        None => "dismiss",
                    };
                    assert_eq!(
                        serde_json::to_value(&command).unwrap(),
                        serde_json::json!({
                            "tab": 1, "type": "answer_permission", "id": id, "answer": expected
                        })
                    );
                }
                drop(output);
            };
            futures::join!(reading, answering);
        });
    }

    #[test]
    fn test_tabs_hear_why_the_host_stopped() {
        let stopped = |output: &'static str| {
            let (events, mut received) = mpsc::unbounded();
            let tabs = Tabs::default();
            tabs.lock().unwrap().insert(
                1,
                TabChannel {
                    events,
                    surface_id: SurfaceId::new(),
                    latest_frame: LatestFrame::default(),
                },
            );
            let running = Arc::new(AtomicBool::new(true));
            smol::block_on(read_events(
                0,
                output.as_bytes(),
                tabs,
                running.clone(),
                mpsc::unbounded().0,
                mpsc::unbounded().0,
            ));
            assert!(!running.load(Ordering::Acquire));
            received.try_recv().unwrap()
        };
        assert_eq!(
            stopped("{\"tab\":0,\"type\":\"crashed\",\"reason\":\"No sandbox\"}\n"),
            BrowserEvent::Crashed("No sandbox".into())
        );
        assert_eq!(
            stopped(""),
            BrowserEvent::Crashed("The Chromium process stopped.".into())
        );
    }

    #[test]
    fn test_reads_frames_through_the_descriptor() {
        use std::{io::Write as _, os::fd::AsRawFd as _};

        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&[7; 24]).unwrap();
        let surface_id = SurfaceId::new();
        let read = |width, height| {
            read_frame(
                std::process::id(),
                surface_id,
                file.as_raw_fd(),
                width,
                height,
            )
        };
        let frame = read(3, 2).unwrap();
        assert_eq!((frame.width(), frame.height()), (3, 2));
        assert_eq!(frame.bytes(), [7; 24]);
        assert!(read(3, 3).is_err(), "the file is too short");
    }
}
