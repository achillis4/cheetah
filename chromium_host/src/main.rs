//! Runs Chromium, through the Chromium Embedded Framework, for Cheetah's built-in browser on Linux:
//! one process for all tabs, with a CEF browser per tab.
//!
//! The protocol is JSON lines, commands on stdin and events on stdout, each naming its tab. CEF
//! renders each browser offscreen and hands its frames over as BGRA, with the rectangles that
//! changed. Those are copied into one of three anonymous files in memory per tab. A `frame` event
//! names the file's descriptor, which Cheetah opens through this process's `/proc` entry, so only
//! processes of the same user can. Hidden tabs give their files up.
//!
//! Everything that touches CEF runs on its UI thread, the main thread: commands read from stdin
//! are posted there as tasks.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::{BufRead as _, Write as _};
use std::ops::Range;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use cef::args::Args;
use cef::sys::cef_context_menu_edit_state_flags_t as EditFlags;
use cef::*;
use serde::{Deserialize, Serialize};

/// The largest frame, in device pixels.
const MAX_WIDTH: u32 = 8192;
const MAX_HEIGHT: u32 = 8192;
/// Cheetah reads the latest frame while the next one is copied into another file.
const SURFACE_COUNT: usize = 3;
const BYTES_PER_PIXEL: usize = 4;

const EVENTFLAG_SHIFT_DOWN: u32 = 1 << 1;
const EVENTFLAG_CONTROL_DOWN: u32 = 1 << 2;
const EVENTFLAG_ALT_DOWN: u32 = 1 << 3;
const EVENTFLAG_LEFT_MOUSE_BUTTON: u32 = 1 << 4;
const EVENTFLAG_MIDDLE_MOUSE_BUTTON: u32 = 1 << 5;
const EVENTFLAG_RIGHT_MOUSE_BUTTON: u32 = 1 << 6;
const EVENTFLAG_COMMAND_DOWN: u32 = 1 << 7;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Command {
    Create,
    Close,
    Navigate {
        url: String,
    },
    Back,
    Forward,
    Reload,
    /// The content area in device pixels and its scale factor.
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
    Visible {
        visible: bool,
    },
    /// Positions are in logical pixels from the top left of the content area.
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
    /// No paths cancels the file dialog.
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
    AnswerPermission {
        id: u64,
        answer: PermissionAnswer,
    },
    /// Shows the developer tools for this tab in a new one, `tools`. They select what is at a
    /// position, in logical pixels.
    OpenDevTools {
        tools: u64,
        x: Option<i32>,
        y: Option<i32>,
    },
    /// Selects what is at a position in the developer tools, which are open.
    Inspect {
        x: i32,
        y: i32,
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
        edit: Edit,
    },
    ReplaceMisspelling {
        replacement: String,
    },
    AddToDictionary {
        word: String,
    },
    Quit,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PermissionAnswer {
    Allow,
    Block,
    Dismiss,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Permission {
    Camera,
    Microphone,
    Clipboard,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Edit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Zoom {
    In,
    Out,
    Reset,
}

#[derive(Debug, Deserialize)]
struct Incoming {
    #[serde(default)]
    tab: u64,
    #[serde(flatten)]
    command: Command,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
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
    /// The page couldn't be opened.
    LoadFailed {
        url: String,
        reason: String,
    },
    History {
        can_go_back: bool,
        can_go_forward: bool,
    },
    /// The descriptor of the file holding the frame, in BGRA without padding.
    Frame {
        surface: i32,
        width: u32,
        height: u32,
    },
    /// The CSS name of the mouse pointer the page asks for.
    Cursor {
        cursor: &'static str,
    },
    /// Empty when the mouse left the element that had one.
    Tooltip {
        text: String,
    },
    /// The page waits for `AnswerDialog`.
    Dialog {
        kind: &'static str,
        url: String,
        message: String,
        default_text: String,
    },
    DialogClosed,
    /// The user opened the page's menu, at a position in logical pixels.
    Menu {
        x: i32,
        y: i32,
        link_url: Option<String>,
        image_url: Option<String>,
        misspelled_word: Option<String>,
        spelling_suggestions: Vec<String>,
        is_editable: bool,
        edits: Vec<Edit>,
    },
    OpenTab {
        url: String,
        in_background: bool,
    },
    /// The selected match is counted from 1.
    Matches {
        selected: usize,
        count: usize,
    },
    ZoomLevel {
        percent: u32,
    },
    /// The page these developer tools were for is gone.
    Closed,
    Permission {
        id: u64,
        url: String,
        permissions: Vec<Permission>,
    },
    /// Where the text being composed starts, in logical pixels.
    CompositionBounds {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    Download {
        id: u32,
        path: String,
        received: u64,
        total: Option<u64>,
        state: &'static str,
    },
    /// The page waits for `ChooseFiles`.
    FileDialog {
        kind: &'static str,
        suggested_name: Option<String>,
    },
    Crashed {
        reason: String,
    },
}

#[derive(Serialize)]
struct Outgoing<'a> {
    tab: u64,
    #[serde(flatten)]
    event: &'a Event,
}

fn send(tab: u64, event: &Event) {
    if STOPPING.load(Ordering::Acquire) {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    let written = serde_json::to_writer(&mut stdout, &Outgoing { tab, event })
        .map_err(anyhow::Error::from)
        .and_then(|()| Ok(stdout.write_all(b"\n")?))
        .and_then(|()| Ok(stdout.flush()?));
    if let Err(error) = written {
        drop(stdout);
        eprintln!("stopping, stdout closed: {error:#}");
        request_stop();
    }
}

/// The directory for cookies, site data and the cache.
const PROFILE_VARIABLE: &str = "CHEETAH_BROWSER_PROFILE";
/// Set to draw WebGL on the processor when there is no graphics card for it.
const SOFTWARE_WEBGL_VARIABLE: &str = "CHEETAH_BROWSER_SOFTWARE_WEBGL";
/// Removes what sites left in the profile, instead of showing pages.
const CLEAR_ARGUMENT: &str = "--clear-data";
const DOWNLOADS_VARIABLE: &str = "CHEETAH_BROWSER_DOWNLOADS";
/// The temporary profile's directory.
static CACHE_PATH: OnceLock<PathBuf> = OnceLock::new();

static STOPPING: AtomicBool = AtomicBool::new(false);
static OPEN_BROWSERS: AtomicUsize = AtomicUsize::new(0);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Has CEF shut down, which saves cookies and the like, from any thread. Gives up if that takes
/// too long.
fn request_stop() {
    if STOPPING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        std::thread::sleep(STOP_TIMEOUT);
        eprintln!("Chromium took too long to shut down");
        quit();
    });
    if post_task(ThreadId::UI, Some(&mut CloseBrowsers::new())) == 0 {
        quit();
    }
}

wrap_task! {
    struct CloseBrowsers;

    impl Task {
        fn execute(&self) {
            let tabs = TABS.with(|tabs| std::mem::take(&mut *tabs.borrow_mut()));
            for state in tabs.into_values() {
                let browser = state.browser.borrow_mut().take();
                if let Some(host) = browser.and_then(|browser| browser.host()) {
                    host.close_browser(1);
                }
            }
            if OPEN_BROWSERS.load(Ordering::Acquire) == 0 {
                quit_message_loop();
            }
        }
    }
}

/// Ends the process at once. Its child processes stop on their own once it is gone.
fn quit() -> ! {
    if let Some(cache) = CACHE_PATH.get() {
        std::fs::remove_dir_all(cache).ok();
    }
    std::process::exit(0)
}

/// A rectangle of a frame, in device pixels, with exclusive right and bottom edges.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Damage {
    left: usize,
    top: usize,
    right: usize,
    bottom: usize,
}

impl Damage {
    fn full(width: usize, height: usize) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// Where its pixels are in a frame of this width: one range if it is as wide as the frame, or
    /// one for each row.
    fn byte_ranges(self, width: usize) -> impl Iterator<Item = Range<usize>> {
        let row_bytes = width * BYTES_PER_PIXEL;
        let full_width = self.left == 0 && self.right == width;
        let (step, rows) = if full_width {
            ((self.bottom - self.top).max(1), self.bottom - self.top)
        } else {
            (1, 1)
        };
        (self.top..self.bottom).step_by(step).map(move |row| {
            let start = row * row_bytes + self.left * BYTES_PER_PIXEL;
            let end = (row + rows - 1) * row_bytes + self.right * BYTES_PER_PIXEL;
            start..end
        })
    }

    /// The bounds of CEF's dirty rectangles, within a frame of this size.
    fn from_rects(rects: Option<&[Rect]>, width: usize, height: usize) -> Self {
        let clamp = |value: i32, limit: usize| usize::try_from(value).unwrap_or(0).min(limit);
        rects
            .unwrap_or_default()
            .iter()
            .map(|rect| Self {
                left: clamp(rect.x, width),
                top: clamp(rect.y, height),
                right: clamp(rect.x.saturating_add(rect.width), width),
                bottom: clamp(rect.y.saturating_add(rect.height), height),
            })
            .reduce(Self::union)
            .unwrap_or_else(|| Self::full(width, height))
    }
}

/// A file in memory that frames are copied into, and the part of the latest frame it lacks.
struct SharedSurface {
    file: File,
    missing: Option<Damage>,
}

impl SharedSurface {
    fn new(width: usize, height: usize) -> Result<Self> {
        // SAFETY: the name is a valid C string, and a returned descriptor isn't owned by anyone
        // else.
        let file = unsafe {
            let descriptor =
                libc::memfd_create(c"cheetah-browser-frame".as_ptr(), libc::MFD_CLOEXEC);
            if descriptor < 0 {
                return Err(std::io::Error::last_os_error()).context("memfd_create failed");
            }
            File::from_raw_fd(descriptor)
        };
        file.set_len((width * height * BYTES_PER_PIXEL) as u64)?;
        Ok(Self {
            file,
            missing: Some(Damage::full(width, height)),
        })
    }

    /// Copies the part of the frame this surface lacks from CEF's buffer.
    fn update(&mut self, pixels: &[u8], width: usize) -> Result<()> {
        let Some(missing) = self.missing.take() else {
            return Ok(());
        };
        for range in missing.byte_ranges(width) {
            let bytes = pixels
                .get(range.clone())
                .context("damage outside the frame")?;
            self.file.write_all_at(bytes, range.start as u64)?;
        }
        Ok(())
    }
}

/// A tab's surfaces, all of one size, written in turn.
struct SurfaceRing {
    width: usize,
    height: usize,
    surfaces: Vec<SharedSurface>,
    next: usize,
}

impl SurfaceRing {
    fn new(width: usize, height: usize) -> Result<Self> {
        let surfaces = (0..SURFACE_COUNT)
            .map(|_| SharedSurface::new(width, height))
            .collect::<Result<_>>()?;
        Ok(Self {
            width,
            height,
            surfaces,
            next: 0,
        })
    }

    /// Brings the next surface up to date with the frame and returns its descriptor.
    fn write(&mut self, pixels: &[u8], damage: Damage) -> Result<i32> {
        for surface in &mut self.surfaces {
            surface.missing = Some(match surface.missing {
                Some(missing) => missing.union(damage),
                None => damage,
            });
        }
        let index = self.next % self.surfaces.len();
        self.next = index + 1;
        let surface = self.surfaces.get_mut(index).context("no surface")?;
        surface.update(pixels, self.width)?;
        Ok(surface.file.as_raw_fd())
    }
}

/// The last press: when, which button, where, and its click count.
#[derive(Clone, Copy)]
struct Click {
    time: Instant,
    button: u16,
    x: f32,
    y: f32,
    count: i32,
}

/// An open drop-down list, which CEF paints apart from the page.
#[derive(Default)]
struct Popup {
    /// Its place in the page, in device pixels.
    left: i32,
    top: i32,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Popup {
    /// Draws the list over a frame of the page and returns the part it covers.
    fn draw_over(&self, frame: &mut [u8], width: usize, height: usize) -> Option<Damage> {
        let clamp = |position: i32, limit: usize| usize::try_from(position).unwrap_or(0).min(limit);
        let covered = Damage {
            left: clamp(self.left, width),
            top: clamp(self.top, height),
            right: clamp(self.left.saturating_add(self.width as i32), width),
            bottom: clamp(self.top.saturating_add(self.height as i32), height),
        };
        if covered.left >= covered.right || covered.top >= covered.bottom {
            return None;
        }
        let row_bytes = (covered.right - covered.left) * BYTES_PER_PIXEL;
        let skipped_columns = usize::try_from(-i64::from(self.left)).unwrap_or(0);
        let skipped_rows = usize::try_from(-i64::from(self.top)).unwrap_or(0);
        for row in 0..covered.bottom - covered.top {
            let source = ((row + skipped_rows) * self.width + skipped_columns) * BYTES_PER_PIXEL;
            let target = ((row + covered.top) * width + covered.left) * BYTES_PER_PIXEL;
            // The list has no pixels until CEF first paints it.
            frame
                .get_mut(target..target + row_bytes)?
                .copy_from_slice(self.pixels.get(source..source + row_bytes)?);
        }
        Some(covered)
    }
}

/// A tab's state. CEF calls back into the handlers synchronously from some of the calls made
/// here, so each piece is borrowed only for as long as it is read or written.
struct Tab {
    browser: RefCell<Option<Browser>>,
    surfaces: RefCell<Option<SurfaceRing>>,
    popup: RefCell<Option<Popup>>,
    /// The content area in device pixels, and the scale factor.
    size: Cell<(u32, u32, f32)>,
    visible: Cell<bool>,
    pressed_buttons: Cell<u32>,
    last_click: Cell<Option<Click>>,
    dialog: RefCell<Option<JsdialogCallback>>,
    file_dialog: RefCell<Option<FileDialogCallback>>,
    zoom_percent: Cell<u32>,
    dev_tools: RefCell<Option<DevTools>>,
    permission_requests: RefCell<HashMap<u64, PermissionRequest>>,
    reload_at_next_url: Cell<bool>,
    /// What a new search looks for, until its first match is selected.
    new_search: RefCell<Option<CefString>>,
    /// Those in progress.
    downloads: RefCell<HashMap<u32, RunningDownload>>,
}

impl Default for Tab {
    fn default() -> Self {
        Self {
            browser: RefCell::default(),
            surfaces: RefCell::default(),
            popup: RefCell::default(),
            size: Cell::new((800, 600, 1.0)),
            visible: Cell::new(false),
            pressed_buttons: Cell::default(),
            last_click: Cell::default(),
            dialog: RefCell::default(),
            file_dialog: RefCell::default(),
            zoom_percent: Cell::new(100),
            dev_tools: RefCell::default(),
            permission_requests: RefCell::default(),
            reload_at_next_url: Cell::default(),
            new_search: RefCell::default(),
            downloads: RefCell::default(),
        }
    }
}

thread_local! {
    static TABS: RefCell<HashMap<u64, Rc<Tab>>> = RefCell::default();
}

fn tab(id: u64) -> Option<Rc<Tab>> {
    TABS.with(|tabs| tabs.borrow().get(&id).cloned())
}

wrap_app! {
    struct HostApp;

    impl App {
        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let Some(command_line) = command_line else {
                return;
            };
            for switch in [
                "noerrdialogs",
                "hide-crash-restore-bubble",
                // Pages can't show notifications from a tab inside Cheetah.
                "disable-notifications",
                // Chrome's background services, which an embedded browser doesn't use, each
                // cost memory and sometimes a process.
                "disable-component-update",
                "disable-background-networking",
                "disable-sync",
                "disable-default-apps",
                "no-first-run",
                "no-default-browser-check",
                // Tabs on the same site share a renderer.
                "process-per-site",
                // Frames go to Cheetah through memory anyway, and compositing on the GPU kept
                // 180 MB more in the GPU process for five tabs, for 20% less CPU when scrolling.
                "disable-gpu-compositing",
            ] {
                command_line.append_switch(Some(&switch.into()));
            }
            if std::env::var_os(SOFTWARE_WEBGL_VARIABLE).is_some() {
                command_line.append_switch(Some(&"enable-unsafe-swiftshader".into()));
            }
            // The desktop's keyring would encrypt cookies, but pages stay blank while Chromium
            // waits for a keyring. Only the user can read the profile's directory.
            command_line.append_switch_with_value(
                Some(&"password-store".into()),
                Some(&"basic".into()),
            );
            // Asking for a folder or to write a file crashes Chromium, because it has no window to
            // ask for permission in. Sites fall back to file inputs and downloads.
            command_line.append_switch_with_value(
                Some(&"disable-blink-features".into()),
                Some(&"FileSystemAccessLocal".into()),
            );
            command_line.append_switch_with_value(
                Some(&"disable-features".into()),
                Some(
                    &"Translate,MediaRouter,\
                      OptimizationHints,AutofillServerCommunication"
                        .into(),
                ),
            );
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(HostBrowserProcessHandler::new())
        }

        fn render_process_handler(&self) -> Option<RenderProcessHandler> {
            Some(HostRenderProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    struct HostBrowserProcessHandler;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            start_reading_commands();
            send(0, &Event::Ready);
        }
    }
}

fn start_reading_commands() {
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Incoming>(&line) {
                Ok(incoming) => {
                    let mut task = RunCommand::new(Arc::new(Mutex::new(Some(incoming))));
                    if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                        break;
                    }
                }
                Err(error) => eprintln!("bad command {line:?}: {error}"),
            }
        }
        request_stop();
    });
}

wrap_task! {
    struct RunCommand {
        incoming: Arc<Mutex<Option<Incoming>>>,
    }

    impl Task {
        fn execute(&self) {
            let incoming = self.incoming.lock().ok().and_then(|mut incoming| incoming.take());
            if let Some(Incoming { tab, command }) = incoming {
                handle(tab, command);
            }
        }
    }
}

fn create_tab(id: u64) -> Result<()> {
    // The handlers look the tab up while the browser is created.
    let state = Rc::new(Tab::default());
    TABS.with(|tabs| tabs.borrow_mut().insert(id, state.clone()));
    let window_info = WindowInfo {
        windowless_rendering_enabled: true as _,
        ..Default::default()
    };
    let browser_settings = BrowserSettings {
        windowless_frame_rate: 60,
        background_color: 0xFFFF_FFFF,
        ..Default::default()
    };
    let browser = browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut HostClient::new(id)),
        Some(&"about:blank".into()),
        Some(&browser_settings),
        None,
        None,
    )
    .ok_or_else(|| anyhow!("CEF did not create a browser"))?;
    if let Some(host) = browser.host() {
        host.was_hidden(1);
    }
    *state.browser.borrow_mut() = Some(browser);
    Ok(())
}

/// How CEF is told that composed text replaces nothing but earlier composed text.
const NO_RANGE: cef::Range = cef::Range {
    from: u32::MAX,
    to: u32::MAX,
};

fn handle(id: u64, command: Command) {
    match command {
        Command::Create => {
            if let Err(error) = create_tab(id) {
                send(
                    id,
                    &Event::Crashed {
                        reason: format!("{error:#}"),
                    },
                );
            }
            return;
        }
        Command::Close => {
            let closed = TABS.with(|tabs| tabs.borrow_mut().remove(&id));
            if let Some(dialog) = closed.as_ref().and_then(|state| state.dialog.take()) {
                dialog.cont(0, None);
            }
            if let Some(dialog) = closed.as_ref().and_then(|state| state.file_dialog.take()) {
                dialog.cancel();
            }
            for download in closed
                .iter()
                .flat_map(|state| state.downloads.take().into_values())
            {
                if let Some(callback) = download.callback {
                    callback.cancel();
                }
            }
            let tools = TABS.with(|tabs| {
                let tabs = tabs.borrow();
                tabs.iter()
                    .filter(|(_, tab)| {
                        let tools = tab.dev_tools.borrow();
                        tools.as_ref().is_some_and(|tools| tools.page == id)
                    })
                    .map(|(id, _)| *id)
                    .collect::<Vec<_>>()
            });
            for tools in tools {
                send(tools, &Event::Closed);
            }
            let browser = closed.and_then(|state| state.browser.borrow_mut().take());
            if let Some(host) = browser.and_then(|browser| browser.host()) {
                host.close_browser(1);
            }
            return;
        }
        Command::Quit => {
            request_stop();
            return;
        }
        _ => {}
    }
    let Some(state) = tab(id) else {
        eprintln!("no tab {id} for {command:?}");
        return;
    };
    let Some(browser) = state.browser.borrow().clone() else {
        return;
    };
    let host = browser.host();
    match command {
        Command::Create | Command::Close | Command::Quit => {}
        Command::Navigate { url } => {
            if let Some(frame) = browser.main_frame() {
                frame.load_url(Some(&url.as_str().into()));
            }
        }
        Command::Back => browser.go_back(),
        Command::Forward => browser.go_forward(),
        Command::Reload => match pdf_viewer(&browser) {
            Some(viewer) => {
                send_to_process(&viewer, ProcessId::RENDERER, PDF_SCRIPT_MESSAGE, PDF_PAGE)
            }
            None => browser.reload(),
        },
        Command::Resize {
            width,
            height,
            scale,
        } => {
            let size = (
                width.clamp(1, MAX_WIDTH),
                height.clamp(1, MAX_HEIGHT),
                if scale > 0. { scale } else { 1. },
            );
            if state.size.replace(size) != size
                && let Some(host) = host
            {
                host.notify_screen_info_changed();
                host.was_resized();
            }
        }
        Command::Visible { visible } => {
            state.visible.set(visible);
            if !visible {
                *state.surfaces.borrow_mut() = None;
            }
            if let Some(host) = host {
                host.was_hidden((!visible).into());
                if visible {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
        }
        Command::MouseMove { x, y } => {
            if let Some(host) = host {
                host.send_mouse_move_event(Some(&mouse_event(&state, x, y)), 0);
            }
        }
        Command::MouseButton { x, y, button, down } => {
            let (button_type, flag) = match button {
                0 => (MouseButtonType::LEFT, EVENTFLAG_LEFT_MOUSE_BUTTON),
                1 => (MouseButtonType::MIDDLE, EVENTFLAG_MIDDLE_MOUSE_BUTTON),
                2 => (MouseButtonType::RIGHT, EVENTFLAG_RIGHT_MOUSE_BUTTON),
                3 => {
                    if down {
                        browser.go_back();
                    }
                    return;
                }
                4 => {
                    if down {
                        browser.go_forward();
                    }
                    return;
                }
                _ => return,
            };
            let pressed = state.pressed_buttons.get();
            state.pressed_buttons.set(if down {
                pressed | flag
            } else {
                pressed & !flag
            });
            let click_count = click_count(&state, button, x, y, down);
            if let Some(host) = host {
                host.send_mouse_click_event(
                    Some(&mouse_event(&state, x, y)),
                    button_type,
                    (!down).into(),
                    click_count,
                );
            }
        }
        Command::Wheel { x, y, dx, dy } => {
            if let Some(host) = host {
                host.send_mouse_wheel_event(Some(&mouse_event(&state, x, y)), dx as i32, dy as i32);
            }
        }
        Command::Key {
            key,
            text,
            down,
            shift,
            control,
            alt,
            meta,
        } => {
            let mut modifiers = 0;
            for (held, flag) in [
                (shift, EVENTFLAG_SHIFT_DOWN),
                (control, EVENTFLAG_CONTROL_DOWN),
                (alt, EVENTFLAG_ALT_DOWN),
                (meta, EVENTFLAG_COMMAND_DOWN),
            ] {
                if held {
                    modifiers |= flag;
                }
            }
            if let Some(host) = host {
                send_key(&host, &key, text.as_deref(), down, modifiers);
            }
        }
        Command::AnswerDialog { accept, text } => {
            if let Some(dialog) = state.dialog.take() {
                let text = text.map(|text| CefString::from(text.as_str()));
                dialog.cont(accept.into(), text.as_ref());
            }
        }
        Command::ChooseFiles { paths } => {
            if let Some(dialog) = state.file_dialog.take() {
                if paths.is_empty() {
                    dialog.cancel();
                } else {
                    let mut list = CefStringList::new();
                    for path in &paths {
                        list.append(path);
                    }
                    dialog.cont(Some(&mut list));
                }
            }
        }
        Command::CancelDownload { id } => {
            let callback = state
                .downloads
                .borrow()
                .get(&id)
                .and_then(|download| download.callback.clone());
            if let Some(callback) = callback {
                callback.cancel();
            }
        }
        Command::Download { url } => {
            if let Some(host) = host {
                host.start_download(Some(&url.as_str().into()));
            }
        }
        Command::Find {
            text,
            from_match,
            forward,
        } => {
            let text = CefString::from(text.as_str());
            if let Some(host) = host {
                host.find(Some(&text), forward.into(), 0, from_match.into());
            }
            *state.new_search.borrow_mut() = (!from_match).then_some(text);
        }
        Command::StopFinding => {
            state.new_search.take();
            if let Some(host) = host {
                host.stop_finding(0);
            }
        }
        Command::Zoom { change } => {
            if let Some(viewer) = pdf_viewer(&browser) {
                let script = match change {
                    Zoom::In => "document.querySelector('pdf-viewer').viewport.zoomIn()",
                    Zoom::Out => "document.querySelector('pdf-viewer').viewport.zoomOut()",
                    Zoom::Reset => "document.querySelector('pdf-viewer').viewport.setZoom(1)",
                };
                send_to_process(&viewer, ProcessId::RENDERER, PDF_SCRIPT_MESSAGE, script);
            } else if let Some(host) = host {
                host.zoom(match change {
                    Zoom::In => ZoomCommand::IN,
                    Zoom::Out => ZoomCommand::OUT,
                    Zoom::Reset => ZoomCommand::RESET,
                });
                send_zoom_level(id, &state, &host);
            }
        }
        Command::ComposeText {
            text,
            selection_start,
            selection_end,
        } => {
            if let Some(host) = host {
                let range = |start: usize, end: usize| cef::Range {
                    from: start.try_into().unwrap_or(u32::MAX),
                    to: end.try_into().unwrap_or(u32::MAX),
                };
                let underline = CompositionUnderline {
                    range: range(0, text.encode_utf16().count()),
                    color: 0xFF00_0000,
                    ..Default::default()
                };
                host.ime_set_composition(
                    Some(&text.as_str().into()),
                    Some(&[underline]),
                    Some(&NO_RANGE),
                    Some(&range(selection_start, selection_end)),
                );
            }
        }
        Command::CommitText { text } => {
            if let Some(host) = host {
                host.ime_commit_text(Some(&text.as_str().into()), Some(&NO_RANGE), 0);
            }
        }
        Command::FinishComposing => {
            if let Some(host) = host {
                host.ime_finish_composing_text(0);
            }
        }
        Command::AnswerPermission {
            id: request,
            answer,
        } => {
            let request = state.permission_requests.borrow_mut().remove(&request);
            if let Some(request) = request {
                request.answer(id, answer);
            }
        }
        Command::OpenDevTools { tools, x, y } => {
            if let Some(host) = host
                && let Err(error) = open_dev_tools(id, &host, tools, x.zip(y))
            {
                let reason = format!("{error:#}");
                send(tools, &Event::Crashed { reason });
            }
        }
        Command::Inspect { x, y } => {
            if let Some(host) = host {
                inspect(&host, x, y);
            }
        }
        Command::Edit { edit } => {
            if let Some(frame) = browser.focused_frame().or_else(|| browser.main_frame()) {
                match edit {
                    Edit::Undo => frame.undo(),
                    Edit::Redo => frame.redo(),
                    Edit::Cut => frame.cut(),
                    Edit::Copy => frame.copy(),
                    Edit::Paste => frame.paste(),
                    Edit::SelectAll => frame.select_all(),
                }
            }
        }
        Command::ReplaceMisspelling { replacement } => {
            if let Some(host) = host {
                host.replace_misspelling(Some(&replacement.as_str().into()));
            }
        }
        Command::AddToDictionary { word } => {
            if let Some(host) = host {
                host.add_word_to_dictionary(Some(&word.as_str().into()));
            }
        }
        Command::Blur => {
            if let Some(host) = host {
                host.set_focus(0);
            }
        }
        Command::Focus => {
            if let Some(host) = host {
                host.set_focus(1);
            }
        }
    }
}

fn mouse_event(state: &Tab, x: f32, y: f32) -> MouseEvent {
    MouseEvent {
        x: x as i32,
        y: y as i32,
        modifiers: state.pressed_buttons.get(),
    }
}

/// Counts presses of the same button close together in time and place, as double and triple
/// clicks.
fn click_count(state: &Tab, button: u16, x: f32, y: f32, down: bool) -> i32 {
    const INTERVAL: Duration = Duration::from_millis(500);
    const DISTANCE: f32 = 4.;
    let now = Instant::now();
    let count = match state.last_click.get() {
        Some(last)
            if last.button == button
                && now.duration_since(last.time) < INTERVAL
                && (x - last.x).abs() <= DISTANCE
                && (y - last.y).abs() <= DISTANCE =>
        {
            if down {
                last.count + 1
            } else {
                last.count
            }
        }
        _ => 1,
    };
    state.last_click.set(Some(Click {
        time: now,
        button,
        x,
        y,
        count,
    }));
    count
}

fn send_key(host: &BrowserHost, key: &str, text: Option<&str>, down: bool, modifiers: u32) {
    // GPUI names the symbol that Shift and a key type, and leaves Shift out.
    let (key, modifiers) = match unshifted(key) {
        Some(unshifted) => (unshifted, modifiers | EVENTFLAG_SHIFT_DOWN),
        None => (key, modifiers),
    };
    let (windows_key_code, native_key_code) = key_codes(key);
    let event = KeyEvent {
        size: std::mem::size_of::<sys::cef_key_event_t>(),
        type_: if down {
            KeyEventType::RAWKEYDOWN
        } else {
            KeyEventType::KEYUP
        },
        modifiers,
        windows_key_code,
        native_key_code,
        ..Default::default()
    };
    host.send_key_event(Some(&event));
    let printable = modifiers & (EVENTFLAG_CONTROL_DOWN | EVENTFLAG_COMMAND_DOWN) == 0;
    if down && printable {
        let characters: Vec<u16> = match (key, text) {
            ("enter", _) => vec![u16::from(b'\r')],
            (_, Some(text)) => text.encode_utf16().collect(),
            _ => Vec::new(),
        };
        for character in characters {
            host.send_key_event(Some(&KeyEvent {
                type_: KeyEventType::CHAR,
                windows_key_code: i32::from(character),
                character,
                unmodified_character: character,
                ..event.clone()
            }));
        }
    }
}

/// The key, on a US keyboard, that types this symbol together with Shift.
fn unshifted(symbol: &str) -> Option<&'static str> {
    Some(match symbol {
        "!" => "1",
        "@" => "2",
        "#" => "3",
        "$" => "4",
        "%" => "5",
        "^" => "6",
        "&" => "7",
        "*" => "8",
        "(" => "9",
        ")" => "0",
        "_" => "-",
        "+" => "=",
        "{" => "[",
        "}" => "]",
        "|" => "\\",
        ":" => ";",
        "\"" => "'",
        "<" => ",",
        ">" => ".",
        "?" => "/",
        "~" => "`",
        _ => return None,
    })
}

/// The Windows virtual key code and the X11 key code, on a US keyboard, for a key name as GPUI
/// writes it. Chromium derives JavaScript's `event.code` from the latter.
fn key_codes(key: &str) -> (i32, i32) {
    const LETTERS: [i32; 26] = [
        38, 56, 54, 40, 26, 41, 42, 43, 31, 44, 45, 46, 58, 57, 32, 33, 24, 27, 39, 28, 30, 55, 25,
        53, 29, 52,
    ];
    const DIGITS: [i32; 10] = [19, 10, 11, 12, 13, 14, 15, 16, 17, 18];
    match key {
        "enter" => (0x0D, 36),
        "tab" => (0x09, 23),
        "space" => (0x20, 65),
        "backspace" => (0x08, 22),
        "escape" => (0x1B, 9),
        "delete" => (0x2E, 119),
        "insert" => (0x2D, 118),
        "home" => (0x24, 110),
        "end" => (0x23, 115),
        "pageup" => (0x21, 112),
        "pagedown" => (0x22, 117),
        "left" => (0x25, 113),
        "right" => (0x27, 114),
        "down" => (0x28, 116),
        "up" => (0x26, 111),
        "f1" => (0x70, 67),
        "f2" => (0x71, 68),
        "f3" => (0x72, 69),
        "f4" => (0x73, 70),
        "f5" => (0x74, 71),
        "f6" => (0x75, 72),
        "f7" => (0x76, 73),
        "f8" => (0x77, 74),
        "f9" => (0x78, 75),
        "f10" => (0x79, 76),
        "f11" => (0x7A, 95),
        "f12" => (0x7B, 96),
        "-" => (0xBD, 20),
        "=" => (0xBB, 21),
        "[" => (0xDB, 34),
        "]" => (0xDD, 35),
        "\\" => (0xDC, 51),
        ";" => (0xBA, 47),
        "'" => (0xDE, 48),
        "," => (0xBC, 59),
        "." => (0xBE, 60),
        "/" => (0xBF, 61),
        "`" => (0xC0, 49),
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] => (
                i32::from(letter.to_ascii_uppercase()),
                LETTERS[usize::from(letter - b'a')],
            ),
            [digit @ b'0'..=b'9'] => (i32::from(*digit), DIGITS[usize::from(digit - b'0')]),
            _ => (0, 0),
        },
    }
}

/// Developer tools are Chromium's own page for them, which talks to the inspected page through a
/// WebSocket. CEF would show them in a window of their own, and a port for the WebSocket would be
/// open to every program on the computer, so the page gets a stand-in for the WebSocket: its
/// messages go through Chromium's processes to CEF, which acts as the inspected page's debugger.
struct DevTools {
    page: u64,
    /// What to select once the tools have started.
    inspect_at: Cell<Option<(i32, i32)>>,
    _observer: Option<Registration>,
}

/// Runs a script in the PDF viewer.
const PDF_SCRIPT_MESSAGE: &str = "cheetah-pdf-script";
/// Carries the number that the script came to, or nothing.
const PDF_PAGE_MESSAGE: &str = "cheetah-pdf-page";
/// The viewer is an extension inside Chromium, which sites can't open.
const PDF_VIEWER_URL: &str = "chrome-extension://mhjfbmdgcfjbbpaeojofohoefgiehjai/";
const PDF_PAGE: &str = "document.querySelector('pdf-viewer').viewport.getMostVisiblePage() + 1";

fn pdf_viewer(browser: &Browser) -> Option<Frame> {
    let mut identifiers = CefStringList::new();
    browser.frame_identifiers(Some(&mut identifiers));
    identifiers.into_iter().find_map(|identifier| {
        let frame = browser.frame_by_identifier(Some(&identifier.as_str().into()))?;
        CefString::from(&frame.url())
            .to_string()
            .starts_with(PDF_VIEWER_URL)
            .then_some(frame)
    })
}

/// The viewer would go back to the first page, so the address names the one on screen first.
fn reload_pdf(browser: &Browser, state: &Tab, page: &str) {
    if let Some(frame) = browser.main_frame()
        && !page.is_empty()
    {
        let url = CefString::from(&frame.url()).to_string();
        let page_url = format!("{}#page={page}", url.split('#').next().unwrap_or(&url));
        if page_url != url {
            state.reload_at_next_url.set(true);
            frame.load_url(Some(&page_url.as_str().into()));
            return;
        }
    }
    browser.reload();
}

fn send_to_process(frame: &Frame, process: ProcessId, name: &str, text: &str) {
    if let Some(mut message) = process_message_create(Some(&name.into()))
        && let Some(arguments) = message.argument_list()
    {
        arguments.set_string(0, Some(&text.into()));
        frame.send_process_message(process, Some(&mut message));
    }
}

/// `inspector.html` is the same, with a copy of the page inside.
const DEV_TOOLS_URL: &str = "devtools://devtools/bundled/devtools_app.html?ws=cheetah";
const DEV_TOOLS_MESSAGE: &str = "cheetah-dev-tools";
/// Far from the ids of the tools' own requests, which count up from 1.
const INSPECT_REQUEST: i32 = 2_000_000_000;

const DEV_TOOLS_SOCKET: &str = r#"
(() => {
  const send = window.cheetahSend;
  window.WebSocket = class {
    constructor() {
      window.cheetahReceive = data => this.onmessage?.({ data });
      setTimeout(() => this.onopen?.({}));
    }
    send(message) { send(message); }
    close() {}
  };
})();
"#;

fn open_dev_tools(
    page: u64,
    page_host: &BrowserHost,
    tools: u64,
    inspect_at: Option<(i32, i32)>,
) -> Result<()> {
    create_tab(tools)?;
    let state = tab(tools).context("the tab is gone")?;
    *state.dev_tools.borrow_mut() = Some(DevTools {
        page,
        inspect_at: Cell::new(inspect_at),
        _observer: page_host
            .add_dev_tools_message_observer(Some(&mut HostDevToolsObserver::new(tools))),
    });
    let frame = state
        .browser
        .borrow()
        .as_ref()
        .and_then(|browser| browser.main_frame());
    frame
        .context("the tab has no page")?
        .load_url(Some(&DEV_TOOLS_URL.into()));
    Ok(())
}

fn message_from_dev_tools(tools: &Tab, message: &str) {
    let dev_tools = tools.dev_tools.borrow();
    let Some(dev_tools) = dev_tools.as_ref() else {
        return;
    };
    let page_host = tab(dev_tools.page)
        .and_then(|page| page.browser.borrow().clone())
        .and_then(|browser| browser.host());
    let Some(page_host) = page_host else {
        return;
    };
    page_host.send_dev_tools_message(Some(message.as_bytes()));
    if message.contains(r#""method":"Overlay.enable""#)
        && let Some((x, y)) = dev_tools.inspect_at.take()
    {
        inspect(&page_host, x, y);
    }
}

/// The observer turns the answer into an event for the tools.
fn inspect(page_host: &BrowserHost, x: i32, y: i32) {
    if let Some(mut parameters) = dictionary_value_create() {
        parameters.set_int(Some(&"x".into()), x);
        parameters.set_int(Some(&"y".into()), y);
        page_host.execute_dev_tools_method(
            INSPECT_REQUEST,
            Some(&"DOM.getNodeForLocation".into()),
            Some(&mut parameters),
        );
    }
}

/// Turns the answer about what is at a position into the event that makes the tools select it.
fn inspect_event(message: &str) -> Option<String> {
    let message: serde_json::Value = serde_json::from_str(message).ok()?;
    if message.get("id")?.as_i64()? != i64::from(INSPECT_REQUEST) {
        return None;
    }
    let node = message.get("result")?.get("backendNodeId")?;
    Some(
        serde_json::json!({
            "method": "Overlay.inspectNodeRequested",
            "params": { "backendNodeId": node },
        })
        .to_string(),
    )
}

wrap_dev_tools_message_observer! {
    struct HostDevToolsObserver {
        tools: u64,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            _browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> ::std::os::raw::c_int {
            let frame = tab(self.tools)
                .and_then(|tools| tools.browser.borrow().clone())
                .and_then(|browser| browser.main_frame());
            if let (Some(frame), Some(message)) = (frame, message) {
                let message = String::from_utf8_lossy(message);
                let message = inspect_event(&message).unwrap_or_else(|| message.into_owned());
                let script = format!("window.cheetahReceive?.({})", serde_json::json!(message));
                frame.execute_java_script(Some(&script.as_str().into()), None, 0);
            }
            1
        }
    }
}

// `cheetahSend` in the developer tools' page.
wrap_v8_handler! {
    struct DevToolsSend;

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&CefString>,
            _object: Option<&mut V8Value>,
            arguments: Option<&[Option<V8Value>]>,
            _return_value: Option<&mut Option<V8Value>>,
            _exception: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            let text = arguments
                .and_then(|arguments| arguments.first())
                .and_then(|argument| argument.as_ref())
                .filter(|argument| argument.is_string() != 0)
                .map(|argument| CefString::from(&argument.string_value()));
            let frame = v8_context_get_current_context().and_then(|context| context.frame());
            if let (Some(text), Some(frame)) = (text, frame) {
                send_to_process(
                    &frame,
                    ProcessId::BROWSER,
                    DEV_TOOLS_MESSAGE,
                    &text.to_string(),
                );
            }
            1
        }
    }
}

wrap_render_process_handler! {
    struct HostRenderProcessHandler;

    impl RenderProcessHandler {
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let script = message
                .filter(|message| {
                    CefString::from(&message.name()).to_string() == PDF_SCRIPT_MESSAGE
                })
                .and_then(|message| message.argument_list())
                .map(|arguments| CefString::from(&arguments.string(0)));
            let (Some(frame), Some(script)) = (frame, script) else {
                return 0;
            };
            let (mut page, mut exception) = (None, None);
            if let Some(context) = frame.v8_context() {
                context.eval(
                    Some(&script),
                    None,
                    0,
                    Some(&mut page),
                    Some(&mut exception),
                );
            }
            if script.to_string() == PDF_PAGE {
                // Without an answer the PDF would never be loaded again.
                let page = page
                    .filter(|page| page.is_int() != 0)
                    .map(|page| page.int_value().to_string())
                    .unwrap_or_default();
                send_to_process(frame, ProcessId::BROWSER, PDF_PAGE_MESSAGE, &page);
            }
            1
        }

        fn on_context_created(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            context: Option<&mut V8Context>,
        ) {
            let (Some(frame), Some(context)) = (frame, context) else {
                return;
            };
            // Only Chromium's own pages have this scheme, and sites can't open them.
            if frame.is_main() == 0
                || !CefString::from(&frame.url()).to_string().starts_with("devtools://")
            {
                return;
            }
            let name = CefString::from("cheetahSend");
            let send = v8_value_create_function(Some(&name), Some(&mut DevToolsSend::new()));
            if let (Some(global), Some(mut send)) = (context.global(), send) {
                global.set_value_bykey(Some(&name), Some(&mut send), V8Propertyattribute::default());
                // It runs nothing unless both can be returned.
                let (mut value, mut exception) = (None, None);
                context.eval(
                    Some(&DEV_TOOLS_SOCKET.into()),
                    None,
                    0,
                    Some(&mut value),
                    Some(&mut exception),
                );
                if let Some(exception) = exception {
                    eprintln!(
                        "developer tools: {}",
                        CefString::from(&exception.message())
                    );
                }
            }
        }
    }
}

wrap_client! {
    struct HostClient {
        tab: u64,
    }

    impl Client {
        fn on_process_message_received(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _source: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let Some(message) = message else {
                return 0;
            };
            let name = CefString::from(&message.name()).to_string();
            let text = message
                .argument_list()
                .map(|arguments| CefString::from(&arguments.string(0)).to_string());
            let (Some(text), Some(browser), Some(state)) = (text, browser, tab(self.tab)) else {
                return 0;
            };
            match name.as_str() {
                DEV_TOOLS_MESSAGE => message_from_dev_tools(&state, &text),
                PDF_PAGE_MESSAGE => reload_pdf(browser, &state, &text),
                _ => return 0,
            }
            1
        }

        fn render_handler(&self) -> Option<RenderHandler> {
            Some(HostRenderHandler::new(self.tab))
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(HostDisplayHandler::new(self.tab))
        }

        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(HostDialogHandler::new(self.tab))
        }

        fn dialog_handler(&self) -> Option<DialogHandler> {
            Some(HostFileDialogHandler::new(self.tab))
        }

        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(HostDownloadHandler::new(self.tab))
        }

        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(HostContextMenuHandler::new(self.tab))
        }

        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(HostPermissionHandler::new(self.tab))
        }

        fn find_handler(&self) -> Option<FindHandler> {
            Some(HostFindHandler::new(self.tab))
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(HostLoadHandler::new(self.tab))
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(HostLifeSpanHandler::new(self.tab))
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(HostRequestHandler::new(self.tab))
        }
    }
}

wrap_render_handler! {
    struct HostRenderHandler {
        tab: u64,
    }

    impl RenderHandler {
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&cef::Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            if let Some(first) = character_bounds.and_then(|bounds| bounds.first()) {
                send(
                    self.tab,
                    &Event::CompositionBounds {
                        x: first.x,
                        y: first.y,
                        width: first.width,
                        height: first.height,
                    },
                );
            }
        }

        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (width, height, scale) =
                    tab(self.tab).map_or((800, 600, 1.), |state| state.size.get());
                rect.x = 0;
                rect.y = 0;
                rect.width = ((width as f32 / scale).round() as i32).max(1);
                rect.height = ((height as f32 / scale).round() as i32).max(1);
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            screen_info: Option<&mut ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let (Some(screen_info), Some(state)) = (screen_info, tab(self.tab)) else {
                return 0;
            };
            screen_info.device_scale_factor = state.size.get().2;
            1
        }

        fn on_popup_show(&self, browser: Option<&mut Browser>, show: ::std::os::raw::c_int) {
            if let Some(state) = tab(self.tab) {
                *state.popup.borrow_mut() = (show != 0).then(Popup::default);
                repaint_page(browser);
            }
        }

        fn on_popup_size(&self, browser: Option<&mut Browser>, rect: Option<&Rect>) {
            let (Some(state), Some(rect)) = (tab(self.tab), rect) else {
                return;
            };
            let scale = state.size.get().2;
            if let Some(popup) = state.popup.borrow_mut().as_mut() {
                popup.left = (rect.x as f32 * scale).round() as i32;
                popup.top = (rect.y as f32 * scale).round() as i32;
            }
            repaint_page(browser);
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if buffer.is_null() {
                return;
            }
            let Some(state) = tab(self.tab).filter(|state| state.visible.get()) else {
                return;
            };
            let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
                return;
            };
            if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
                return;
            }
            let (width_pixels, height_pixels) = (width as usize, height as usize);
            // SAFETY: CEF passes a BGRA buffer of `width * height` pixels that stays valid
            // for the length of this call.
            let pixels =
                unsafe { std::slice::from_raw_parts(buffer, width_pixels * height_pixels * BYTES_PER_PIXEL) };
            if type_ == PaintElementType::POPUP {
                if let Some(popup) = state.popup.borrow_mut().as_mut() {
                    popup.width = width_pixels;
                    popup.height = height_pixels;
                    popup.pixels = pixels.to_vec();
                }
                repaint_page(browser);
                return;
            }
            let mut damage = Damage::from_rects(dirty_rects, width_pixels, height_pixels);
            let mut with_popup = Vec::new();
            if let Some(popup) = state.popup.borrow().as_ref() {
                with_popup = pixels.to_vec();
                if let Some(covered) = popup.draw_over(&mut with_popup, width_pixels, height_pixels) {
                    damage = damage.union(covered);
                }
            }
            let pixels = if with_popup.is_empty() { pixels } else { &with_popup };
            let written = (|| {
                let mut surfaces = state.surfaces.borrow_mut();
                let matches = surfaces.as_ref().is_some_and(|ring| {
                    (ring.width, ring.height) == (width_pixels, height_pixels)
                });
                if !matches {
                    *surfaces = Some(SurfaceRing::new(width_pixels, height_pixels)?);
                }
                surfaces
                    .as_mut()
                    .context("no surfaces")?
                    .write(pixels, damage)
            })();
            match written {
                Ok(surface) => send(
                    self.tab,
                    &Event::Frame {
                        surface,
                        width,
                        height,
                    },
                ),
                Err(error) => eprintln!("could not share a frame: {error:#}"),
            }
        }
    }
}

/// Has CEF paint the whole page again, to draw a drop-down list over it or to remove one.
fn repaint_page(browser: Option<&mut Browser>) {
    if let Some(host) = browser.and_then(|browser| browser.host()) {
        host.invalidate(PaintElementType::VIEW);
    }
}

/// Chromium keeps a level for each site, so it can also change with the page.
fn send_zoom_level(tab: u64, state: &Tab, host: &BrowserHost) {
    // Each level is 20% larger than the one before.
    let percent = (1.2_f64.powf(host.zoom_level()) * 100.).round() as u32;
    if state.zoom_percent.replace(percent) != percent {
        send(tab, &Event::ZoomLevel { percent });
    }
}

fn cursor_name(cursor: CursorType) -> &'static str {
    match cursor {
        CursorType::HAND => "pointer",
        CursorType::IBEAM => "text",
        CursorType::VERTICALTEXT => "vertical-text",
        CursorType::CROSS | CursorType::CELL => "crosshair",
        CursorType::GRAB | CursorType::MOVE => "grab",
        CursorType::GRABBING => "grabbing",
        CursorType::EASTRESIZE => "e-resize",
        CursorType::WESTRESIZE => "w-resize",
        CursorType::NORTHRESIZE => "n-resize",
        CursorType::SOUTHRESIZE => "s-resize",
        CursorType::EASTWESTRESIZE => "ew-resize",
        CursorType::NORTHSOUTHRESIZE => "ns-resize",
        CursorType::NORTHWESTRESIZE
        | CursorType::SOUTHEASTRESIZE
        | CursorType::NORTHWESTSOUTHEASTRESIZE => "nwse-resize",
        CursorType::NORTHEASTRESIZE
        | CursorType::SOUTHWESTRESIZE
        | CursorType::NORTHEASTSOUTHWESTRESIZE => "nesw-resize",
        CursorType::COLUMNRESIZE => "col-resize",
        CursorType::ROWRESIZE => "row-resize",
        CursorType::NOTALLOWED | CursorType::NODROP | CursorType::DND_NONE => "not-allowed",
        CursorType::COPY | CursorType::DND_COPY => "copy",
        CursorType::ALIAS | CursorType::DND_LINK => "alias",
        CursorType::CONTEXTMENU => "context-menu",
        _ => "default",
    }
}

wrap_display_handler! {
    struct HostDisplayHandler {
        tab: u64,
    }

    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            send(
                self.tab,
                &Event::Title {
                    title: title.map(CefString::to_string).unwrap_or_default(),
                },
            );
        }

        fn on_address_change(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if frame.is_some_and(|frame| frame.is_main() != 0) {
                if let (Some(state), Some(browser)) = (tab(self.tab), browser)
                    && state.reload_at_next_url.take()
                {
                    browser.reload();
                }
                send(
                    self.tab,
                    &Event::Url {
                        url: url.map(CefString::to_string).unwrap_or_default(),
                    },
                );
            }
        }

        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: ::std::os::raw::c_ulong,
            cursor: CursorType,
            _custom_cursor: Option<&CursorInfo>,
        ) -> ::std::os::raw::c_int {
            send(
                self.tab,
                &Event::Cursor {
                    cursor: cursor_name(cursor),
                },
            );
            1
        }

        fn on_tooltip(
            &self,
            _browser: Option<&mut Browser>,
            text: Option<&mut CefString>,
        ) -> ::std::os::raw::c_int {
            send(
                self.tab,
                &Event::Tooltip {
                    text: text.map(|text| text.to_string()).unwrap_or_default(),
                },
            );
            1
        }
    }
}

fn ask(tab_id: u64, event: Event, callback: Option<&mut JsdialogCallback>) -> bool {
    let (Some(state), Some(callback)) = (tab(tab_id), callback) else {
        return false;
    };
    if let Some(previous) = state.dialog.replace(Some(callback.clone())) {
        previous.cont(0, None);
    }
    send(tab_id, &event);
    true
}

wrap_jsdialog_handler! {
    struct HostDialogHandler {
        tab: u64,
    }

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            _browser: Option<&mut Browser>,
            origin_url: Option<&CefString>,
            dialog_type: JsdialogType,
            message: Option<&CefString>,
            default_text: Option<&CefString>,
            callback: Option<&mut JsdialogCallback>,
            suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let event = Event::Dialog {
                kind: match dialog_type {
                    JsdialogType::CONFIRM => "confirm",
                    JsdialogType::PROMPT => "prompt",
                    _ => "alert",
                },
                url: origin_url.map(CefString::to_string).unwrap_or_default(),
                message: message.map(CefString::to_string).unwrap_or_default(),
                default_text: default_text.map(CefString::to_string).unwrap_or_default(),
            };
            let asked = ask(self.tab, event, callback);
            if !asked && let Some(suppress_message) = suppress_message {
                *suppress_message = 1;
            }
            asked.into()
        }

        fn on_before_unload_dialog(
            &self,
            browser: Option<&mut Browser>,
            message: Option<&CefString>,
            is_reload: ::std::os::raw::c_int,
            callback: Option<&mut JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            let url = browser
                .and_then(|browser| browser.main_frame())
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            let event = Event::Dialog {
                kind: if is_reload != 0 { "reload" } else { "leave" },
                url,
                message: message.map(CefString::to_string).unwrap_or_default(),
                default_text: String::new(),
            };
            ask(self.tab, event, callback).into()
        }

        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            if tab(self.tab).is_some_and(|state| state.dialog.take().is_some()) {
                send(self.tab, &Event::DialogClosed);
            }
        }
    }
}

wrap_dialog_handler! {
    struct HostFileDialogHandler {
        tab: u64,
    }

    impl DialogHandler {
        fn on_file_dialog(
            &self,
            _browser: Option<&mut Browser>,
            mode: FileDialogMode,
            _title: Option<&CefString>,
            default_path: Option<&CefString>,
            _accept_filters: Option<&mut CefStringList>,
            _accept_extensions: Option<&mut CefStringList>,
            _accept_descriptions: Option<&mut CefStringList>,
            callback: Option<&mut FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(state), Some(callback)) = (tab(self.tab), callback) else {
                return 0;
            };
            if mode == FileDialogMode::OPEN_FOLDER {
                // Chromium would ask to confirm in a dialog of its own, and crashes without a
                // window to show it in.
                callback.cancel();
                send(
                    self.tab,
                    &Event::Dialog {
                        kind: "folder_upload_unsupported",
                        url: String::new(),
                        message: String::new(),
                        default_text: String::new(),
                    },
                );
                return 1;
            }
            if let Some(previous) = state.file_dialog.replace(Some(callback.clone())) {
                previous.cancel();
            }
            let suggested_name = default_path
                .filter(|_| mode == FileDialogMode::SAVE)
                .map(CefString::to_string)
                .as_deref()
                .and_then(|path| Path::new(path).file_name())
                .map(|name| name.to_string_lossy().into_owned());
            send(
                self.tab,
                &Event::FileDialog {
                    kind: match mode {
                        FileDialogMode::OPEN_MULTIPLE => "open_multiple",
                        FileDialogMode::SAVE => "save",
                        _ => "open",
                    },
                    suggested_name,
                },
            );
            1
        }
    }
}

enum PermissionRequest {
    /// Chromium asks again each time.
    Media {
        requested: u32,
        callback: MediaAccessCallback,
    },
    /// Chromium remembers the answer in its profile, unless it is made to forget it.
    Prompt {
        prompt_id: u64,
        origin: String,
        callback: PermissionPromptCallback,
    },
}

impl PermissionRequest {
    fn answer(self, tab: u64, answer: PermissionAnswer) {
        match (self, answer) {
            (
                Self::Media {
                    requested,
                    callback,
                },
                PermissionAnswer::Allow,
            ) => callback.cont(requested),
            (Self::Media { callback, .. }, _) => callback.cancel(),
            (
                Self::Prompt {
                    callback, origin, ..
                },
                answer,
            ) => {
                callback.cont(match answer {
                    PermissionAnswer::Allow => PermissionRequestResult::ACCEPT,
                    PermissionAnswer::Block => PermissionRequestResult::DENY,
                    PermissionAnswer::Dismiss => PermissionRequestResult::DISMISS,
                });
                let mut task = ForgetClipboardAnswer::new(tab, origin);
                post_delayed_task(ThreadId::UI, Some(&mut task), FORGET_ANSWER_DELAY_MS);
            }
        }
    }
}

/// Chromium saves an answer shortly after it was given.
const FORGET_ANSWER_DELAY_MS: i64 = 500;

// Cheetah remembers the answers itself, and the user can take them back there.
wrap_task! {
    struct ForgetClipboardAnswer {
        tab: u64,
        origin: String,
    }

    impl Task {
        fn execute(&self) {
            let context = tab(self.tab)
                .and_then(|state| state.browser.borrow().clone())
                .and_then(|browser| browser.host())
                .and_then(|host| host.request_context());
            if let Some(context) = context {
                let origin = CefString::from(self.origin.as_str());
                context.set_content_setting(
                    Some(&origin),
                    Some(&origin),
                    ContentSettingTypes::CLIPBOARD_READ_WRITE,
                    ContentSettingValues::DEFAULT,
                );
            }
        }
    }
}

fn ask_for_permissions(
    tab_id: u64,
    origin: Option<&CefString>,
    permissions: Vec<Permission>,
    request: PermissionRequest,
) -> bool {
    static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
    let (Some(state), Some(origin)) = (tab(tab_id), origin) else {
        return false;
    };
    let id = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    state.permission_requests.borrow_mut().insert(id, request);
    send(
        tab_id,
        &Event::Permission {
            id,
            url: origin.to_string(),
            permissions,
        },
    );
    true
}

/// The permissions a request is for, unless it also asks for something Cheetah doesn't offer.
fn requested_permissions(requested: u32, known: &[(u32, Permission)]) -> Option<Vec<Permission>> {
    let offered = known.iter().fold(0, |offered, (bit, _)| offered | bit);
    (requested != 0 && requested & !offered == 0).then(|| {
        known
            .iter()
            .filter(|(bit, _)| requested & bit != 0)
            .map(|(_, permission)| *permission)
            .collect()
    })
}

wrap_permission_handler! {
    struct HostPermissionHandler {
        tab: u64,
    }

    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            requesting_origin: Option<&CefString>,
            requested: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            let permissions = requested_permissions(
                requested,
                &[
                    (
                        MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw(),
                        Permission::Camera,
                    ),
                    (
                        MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw(),
                        Permission::Microphone,
                    ),
                ],
            );
            let (Some(permissions), Some(callback)) = (permissions, callback) else {
                return 0;
            };
            let request = PermissionRequest::Media {
                requested,
                callback: callback.clone(),
            };
            ask_for_permissions(self.tab, requesting_origin, permissions, request) as _
        }

        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            let permissions = requested_permissions(
                requested,
                // Chromium would ask Google where the user is, which takes a key that Cheetah
                // doesn't have, so there is no use in asking about the location.
                &[(
                    PermissionRequestTypes::CLIPBOARD.get_raw(),
                    Permission::Clipboard,
                )],
            );
            let Some(callback) = callback else {
                return 0;
            };
            let Some(permissions) = permissions else {
                // The page would wait forever for a question that nobody sees.
                callback.cont(PermissionRequestResult::DISMISS);
                return 1;
            };
            let request = PermissionRequest::Prompt {
                prompt_id,
                origin: requesting_origin.map(|origin| origin.to_string()).unwrap_or_default(),
                callback: callback.clone(),
            };
            ask_for_permissions(self.tab, requesting_origin, permissions, request) as _
        }

        fn on_dismiss_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            dismissed: u64,
            _result: PermissionRequestResult,
        ) {
            let Some(state) = tab(self.tab) else {
                return;
            };
            let id = state.permission_requests.borrow().iter().find_map(|(id, request)| {
                matches!(request, PermissionRequest::Prompt { prompt_id, .. } if *prompt_id == dismissed)
                    .then_some(*id)
            });
            if let Some(id) = id {
                state.permission_requests.borrow_mut().remove(&id);
            }
        }
    }
}

wrap_context_menu_handler! {
    struct HostContextMenuHandler {
        tab: u64,
    }

    impl ContextMenuHandler {
        /// Cheetah draws the menu, and sends commands for what the user picks.
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(params) = params else {
                return 0;
            };
            let text = |text: CefStringUserfree| {
                Some(CefString::from(&text).to_string()).filter(|text| !text.is_empty())
            };
            let flags = params.edit_state_flags();
            let edits = [
                (Edit::Undo, EditFlags::CM_EDITFLAG_CAN_UNDO),
                (Edit::Redo, EditFlags::CM_EDITFLAG_CAN_REDO),
                (Edit::Cut, EditFlags::CM_EDITFLAG_CAN_CUT),
                (Edit::Copy, EditFlags::CM_EDITFLAG_CAN_COPY),
                (Edit::Paste, EditFlags::CM_EDITFLAG_CAN_PASTE),
                (Edit::SelectAll, EditFlags::CM_EDITFLAG_CAN_SELECT_ALL),
            ]
            .into_iter()
            .filter(|(_, flag)| flags.as_ref().0 & flag.0 != 0)
            .map(|(edit, _)| edit)
            .collect();
            let mut suggestions = CefStringList::new();
            params.dictionary_suggestions(Some(&mut suggestions));
            send(
                self.tab,
                &Event::Menu {
                    x: params.xcoord(),
                    y: params.ycoord(),
                    link_url: text(params.link_url()),
                    image_url: text(params.source_url())
                        .filter(|_| params.media_type() == ContextMenuMediaType::IMAGE),
                    misspelled_word: text(params.misspelled_word()),
                    spelling_suggestions: suggestions.into_iter().collect(),
                    is_editable: params.is_editable() != 0,
                    edits,
                },
            );
            // This frees what `params` refers to.
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

wrap_find_handler! {
    struct HostFindHandler {
        tab: u64,
    }

    impl FindHandler {
        fn on_find_result(
            &self,
            browser: Option<&mut Browser>,
            _identifier: ::std::os::raw::c_int,
            count: ::std::os::raw::c_int,
            _selection: Option<&Rect>,
            selected: ::std::os::raw::c_int,
            is_final: ::std::os::raw::c_int,
        ) {
            if is_final == 0 {
                return;
            }
            // A new search highlights all matches but selects none.
            let new_search = tab(self.tab).and_then(|state| state.new_search.take());
            if count > 0
                && selected == 0
                && let Some(text) = new_search
                && let Some(host) = browser.and_then(|browser| browser.host())
            {
                host.find(Some(&text), 1, 0, 1);
                return;
            }
            send(
                self.tab,
                &Event::Matches {
                    selected: selected.try_into().unwrap_or_default(),
                    count: count.try_into().unwrap_or_default(),
                },
            );
        }
    }
}

struct RunningDownload {
    path: PathBuf,
    /// CEF hands it over once the download has started.
    callback: Option<DownloadItemCallback>,
}

/// A path in `directory` that no file and no other download has.
fn download_path(directory: &Path, suggested_name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = Path::new(suggested_name)
        .file_name()
        .map_or(Path::new("download"), Path::new);
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let extension = name
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let mut path = directory.join(name);
    let mut number = 1;
    while taken(&path) {
        path = directory.join(format!("{stem} ({number}){extension}"));
        number += 1;
    }
    path
}

wrap_download_handler! {
    struct HostDownloadHandler {
        tab: u64,
    }

    impl DownloadHandler {
        fn can_download(
            &self,
            _browser: Option<&mut Browser>,
            _url: Option<&CefString>,
            _request_method: Option<&CefString>,
        ) -> ::std::os::raw::c_int {
            1
        }

        fn on_before_download(
            &self,
            browser: Option<&mut Browser>,
            download: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            callback: Option<&mut BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(state), Some(download), Some(callback)) =
                (tab(self.tab), download, callback)
            else {
                return 0;
            };
            let id = download.id();
            let directory =
                std::env::var_os(DOWNLOADS_VARIABLE).map_or_else(std::env::temp_dir, PathBuf::from);
            if let Err(error) = std::fs::create_dir_all(&directory) {
                eprintln!("could not create {}: {error}", directory.display());
            }
            let suggested_name = suggested_name.map(CefString::to_string).unwrap_or_default();
            let path = download_path(&directory, &suggested_name, |path| {
                path.exists()
                    || TABS.with(|tabs| {
                        tabs.borrow().values().any(|tab| {
                            tab.downloads.borrow().iter().any(|(other, running)| {
                                // Chromium asks again when it retries a download.
                                *other != id && running.path == path
                            })
                        })
                    })
            });
            let target = CefString::from(path.to_string_lossy().as_ref());
            state.downloads.borrow_mut().insert(
                id,
                RunningDownload {
                    path,
                    callback: None,
                },
            );
            callback.cont(Some(&target), 0);
            // The page stays, but the address bar shows where the download came from.
            let url = browser
                .and_then(|browser| browser.main_frame())
                .map(|frame| CefString::from(&frame.url()).to_string());
            if let Some(url) = url.filter(|url| !url.is_empty()) {
                send(self.tab, &Event::Url { url });
            }
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut Browser>,
            download: Option<&mut DownloadItem>,
            callback: Option<&mut DownloadItemCallback>,
        ) {
            let (Some(state), Some(download)) = (tab(self.tab), download) else {
                return;
            };
            let id = download.id();
            let outcome = if download.is_complete() != 0 {
                "complete"
            } else if download.is_canceled() != 0 {
                "cancelled"
            } else if download.is_interrupted() != 0 {
                "failed"
            } else {
                "in_progress"
            };
            let path = {
                let mut downloads = state.downloads.borrow_mut();
                // Updates also come before the download has a path, and after it ended.
                let Some(running) = downloads.get_mut(&id) else {
                    return;
                };
                running.callback = callback.cloned();
                let path = running.path.to_string_lossy().into_owned();
                if outcome != "in_progress" {
                    downloads.remove(&id);
                }
                path
            };
            send(
                self.tab,
                &Event::Download {
                    id,
                    path,
                    received: download.received_bytes().try_into().unwrap_or_default(),
                    total: download
                        .total_bytes()
                        .try_into()
                        .ok()
                        .filter(|total| *total > 0),
                    state: outcome,
                },
            );
        }
    }
}

wrap_load_handler! {
    struct HostLoadHandler {
        tab: u64,
    }

    impl LoadHandler {
        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            error_code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            if frame.is_some_and(|frame| frame.is_main() != 0) && error_code != Errorcode::ABORTED {
                let text = |text: Option<&CefString>| text.map(CefString::to_string).unwrap_or_default();
                send(
                    self.tab,
                    &Event::LoadFailed {
                        url: text(failed_url),
                        reason: text(error_text),
                    },
                );
            }
        }

        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            send(
                self.tab,
                &Event::Loading {
                    loading: is_loading != 0,
                },
            );
            send(
                self.tab,
                &Event::History {
                    can_go_back: can_go_back != 0,
                    can_go_forward: can_go_forward != 0,
                },
            );
            if let (Some(state), Some(host)) =
                (tab(self.tab), browser.and_then(|browser| browser.host()))
            {
                send_zoom_level(self.tab, &state, &host);
            }
        }
    }
}

fn open_tab(
    tab: u64,
    url: Option<&CefString>,
    disposition: WindowOpenDisposition,
    user_gesture: bool,
) {
    let url = url.map(CefString::to_string).unwrap_or_default();
    // Into an empty window the page would write itself, which it can't do in a tab.
    if user_gesture && !url.is_empty() && url != "about:blank" {
        send(
            tab,
            &Event::OpenTab {
                url,
                in_background: disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB,
            },
        );
    }
}

wrap_life_span_handler! {
    struct HostLifeSpanHandler {
        tab: u64,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            OPEN_BROWSERS.fetch_add(1, Ordering::AcqRel);
        }

        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            let others = OPEN_BROWSERS.fetch_sub(1, Ordering::AcqRel) - 1;
            if others == 0 && STOPPING.load(Ordering::Acquire) {
                quit_message_loop();
            }
        }

        /// A tab shows one page, so windows open as tabs. Only the user can open one.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            open_tab(self.tab, target_url, disposition, user_gesture != 0);
            1
        }
    }
}

wrap_request_handler! {
    struct HostRequestHandler {
        tab: u64,
    }

    impl RequestHandler {
        /// Links opened with the middle button or a key held down.
        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            open_tab(self.tab, target_url, disposition, user_gesture != 0);
            1
        }

        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            error_code: ::std::os::raw::c_int,
            error_string: Option<&CefString>,
        ) {
            let detail = error_string.map(CefString::to_string).unwrap_or_default();
            send(
                self.tab,
                &Event::Crashed {
                    reason: format!("The page's process stopped ({error_code}): {detail}"),
                },
            );
        }
    }
}

/// The profile that Cheetah names, once no other host uses it, and the lock that says so: Chromium
/// allows one process per profile. The last host may still be saving it.
fn open_profile(directory: &Path) -> Result<(PathBuf, File)> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let lock = File::create(directory.join("cheetah.lock"))?;
    let deadline = Instant::now() + STOP_TIMEOUT + Duration::from_secs(1);
    while let Err(error) = lock.try_lock() {
        if matches!(error, TryLockError::Error(_)) || Instant::now() > deadline {
            return Err(error.into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Chromium's own locks, left by a host that was killed, would keep the profile closed if the
    // computer's name has changed since.
    for name in ["SingletonLock", "SingletonCookie", "SingletonSocket"] {
        match std::fs::remove_file(directory.join(name)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }
    Ok((directory.to_path_buf(), lock))
}

/// Chromium has commands to remove some of this, but none for its history, and only while a page is
/// open.
const SAVED_BY_PAGES: &[&str] = &[
    "Cache",
    "Code Cache",
    "Cookies",
    "Cookies-journal",
    "DIPS",
    "DIPS-shm",
    "DIPS-wal",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "Favicons",
    "Favicons-journal",
    "File System",
    "GPUCache",
    "History",
    "History-journal",
    "IndexedDB",
    "Local Storage",
    "Network Action Predictor",
    "Network Action Predictor-journal",
    "Network Persistent State",
    "Reporting and NEL",
    "Reporting and NEL-journal",
    "Segmentation Platform",
    "Service Worker",
    "Session Storage",
    "Sessions",
    "Shared Dictionary",
    "Site Characteristics Database",
    "Top Sites",
    "Top Sites-journal",
    "TransportSecurity",
    "Trust Tokens",
    "Trust Tokens-journal",
    "Visited Links",
    "WebStorage",
    "blob_storage",
    "databases",
    "shared_proto_db",
];

fn clear_profile(directory: &Path) -> Result<()> {
    let (_, _lock) = open_profile(directory).context("the browser's profile is in use")?;
    let directory = directory.join("Default");
    for name in SAVED_BY_PAGES {
        let path = directory.join(name);
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| format!("removing {}", path.display()));
            }
            _ => {}
        }
    }
    forget_site_settings(&directory.join("Preferences"))
}

fn forget_site_settings(preferences: &Path) -> Result<()> {
    if !preferences.exists() {
        return Ok(());
    }
    let mut contents: serde_json::Value = serde_json::from_slice(&std::fs::read(preferences)?)?;
    let Some(saved) = contents
        .pointer_mut("/profile/content_settings/exceptions")
        .and_then(|saved| saved.as_object_mut())
    else {
        return Ok(());
    };
    saved.retain(|name, _| {
        !matches!(
            name.as_str(),
            "client_hints" | "media_engagement" | "site_engagement"
        )
    });
    // Chromium starts over without any settings if it finds half a file.
    let replacement = preferences.with_extension("new");
    std::fs::write(&replacement, serde_json::to_vec(&contents)?)?;
    std::fs::rename(replacement, preferences)?;
    Ok(())
}

/// Where hosts without a profile of their own keep temporary ones: the user's cache directory,
/// which other users can't read.
fn cache_directory() -> Result<PathBuf> {
    let caches = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cache")))
        .context("neither XDG_CACHE_HOME nor HOME is set")?;
    Ok(caches.join("cheetah").join("browser"))
}

/// Removes the caches of hosts that are no longer running; a host killed with its last tab
/// can't remove its own.
fn remove_stale_caches(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        // SAFETY: signal 0 only checks whether the process exists.
        let running = unsafe { libc::kill(pid, 0) } == 0;
        if !running {
            std::fs::remove_dir_all(entry.path()).ok();
        }
    }
}

/// Checks for what Chromium's sandbox is made of. Without it Chromium stops at once, and only says
/// why in its log. This forks, so it has to run before there are other threads.
fn check_sandbox() -> Result<()> {
    // Set to use Chromium's older sandbox, a setuid program, instead.
    if std::env::var_os("CHROME_DEVEL_SANDBOX").is_some() {
        return Ok(());
    }
    // SAFETY: there is one thread, and the child only makes system calls before it exits.
    let allowed = unsafe {
        match libc::fork() {
            -1 => return Err(std::io::Error::last_os_error()).context("fork failed"),
            0 => {
                // Ubuntu's AppArmor rules allow the first call, but no capabilities inside the
                // new namespace, which the second one needs.
                let allowed = libc::unshare(libc::CLONE_NEWUSER) == 0
                    && libc::unshare(libc::CLONE_NEWPID | libc::CLONE_NEWNET) == 0;
                libc::_exit(i32::from(!allowed));
            }
            child => {
                let mut status = 0;
                libc::waitpid(child, &mut status, 0) == child
                    && libc::WIFEXITED(status)
                    && libc::WEXITSTATUS(status) == 0
            }
        }
    };
    if allowed {
        return Ok(());
    }
    let restricted_by_app_armor =
        std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|value| value.trim() == "1");
    let script = std::env::current_exe()?.with_file_name("allow-sandbox");
    if restricted_by_app_armor && script.exists() {
        return Err(anyhow!(
            "Chromium's sandbox isn't allowed to start on this system. To allow it, run this in a \
            terminal, then reload: sudo \"{}\"",
            script.display()
        ));
    }
    Err(anyhow!(
        "Chromium's sandbox needs unprivileged user namespaces, which this system doesn't allow."
    ))
}

fn main() -> Result<()> {
    if std::env::args().any(|argument| argument == "--check-sandbox") {
        return check_sandbox();
    }
    if std::env::args().any(|argument| argument == CLEAR_ARGUMENT) {
        let profile = std::env::var_os(PROFILE_VARIABLE).context("there is no profile")?;
        return clear_profile(Path::new(&profile));
    }
    let result = run();
    if let Err(error) = &result {
        // Tab 0 stands for all of them.
        send(
            0,
            &Event::Crashed {
                reason: format!("{error:#}"),
            },
        );
    }
    result
}

fn run() -> Result<()> {
    api_hash(sys::CEF_API_VERSION_LAST, 0);

    let args = Args::new();
    let mut app = HostApp::new();
    // CEF starts this executable for its child processes too; that returns their exit code here.
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if code >= 0 {
        std::process::exit(code);
    }

    check_sandbox()?;

    let profile = std::env::var_os(PROFILE_VARIABLE).and_then(|directory| {
        open_profile(Path::new(&directory))
            .inspect_err(|error| eprintln!("using a temporary profile: {error:#}"))
            .ok()
    });
    // Without a cache path, Chromium keeps everything in memory.
    let (root, cache_path, _lock) = match profile {
        Some((directory, lock)) => {
            let cache_path = directory.join("Default");
            (directory, Some(cache_path), Some(lock))
        }
        None => (create_temporary_profile()?, None, None),
    };

    let settings = Settings {
        windowless_rendering_enabled: true as _,
        root_cache_path: root.to_string_lossy().as_ref().into(),
        cache_path: cache_path
            .unwrap_or_default()
            .to_string_lossy()
            .as_ref()
            .into(),
        background_color: 0xFFFF_FFFF,
        ..Default::default()
    };
    if initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        std::ptr::null_mut(),
    ) != 1
    {
        return Err(anyhow!("CEF did not start"));
    }
    run_message_loop();
    shutdown();
    quit();
}

fn create_temporary_profile() -> Result<PathBuf> {
    let caches = cache_directory()?;
    remove_stale_caches(&caches);
    let cache = caches.join(std::process::id().to_string());
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cache)?;
    CACHE_PATH
        .set(cache.clone())
        .map_err(|_| anyhow!("cache path set twice"))?;
    Ok(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_codes() {
        assert_eq!(key_codes("a"), (0x41, 38));
        assert_eq!(key_codes("z"), (0x5A, 52));
        assert_eq!(key_codes("5"), (0x35, 14));
        assert_eq!(key_codes("enter"), (0x0D, 36));
        assert_eq!(key_codes("f13"), (0, 0));
    }

    #[test]
    fn test_commands_parse() {
        let incoming: Incoming = serde_json::from_str(
            r#"{"tab":3,"type":"resize","width":800,"height":600,"scale":2.0}"#,
        )
        .unwrap();
        assert_eq!(incoming.tab, 3);
        assert!(matches!(
            incoming.command,
            Command::Resize { width: 800, .. }
        ));
    }

    #[test]
    fn test_downloads_keep_existing_files() {
        let path = |name: &str, taken: &[&str]| {
            let path = download_path(Path::new("/d"), name, |path| {
                taken.iter().any(|name| path == Path::new("/d").join(name))
            });
            path.to_string_lossy().into_owned()
        };
        assert_eq!(path("a.txt", &[]), "/d/a.txt");
        assert_eq!(path("a.txt", &["a.txt", "a (1).txt"]), "/d/a (2).txt");
        assert_eq!(path("LICENSE", &["LICENSE"]), "/d/LICENSE (1)");
        assert_eq!(path("../../etc/passwd", &[]), "/d/passwd");
        assert_eq!(path("", &[]), "/d/download");
    }

    #[test]
    fn test_clear_profile() {
        let profile = std::env::temp_dir().join(format!("cheetah-clear-{}", std::process::id()));
        let data = profile.join("Default");
        std::fs::create_dir_all(data.join("Local Storage/leveldb")).unwrap();
        for name in ["Cookies", "History", "Bookmarks"] {
            std::fs::write(data.join(name), name).unwrap();
        }
        let settings = |saved| serde_json::json!({ "profile": { "content_settings": { "exceptions": saved } } });
        let preferences = data.join("Preferences");
        let before = settings(serde_json::json!({ "site_engagement": {}, "sound": {} }));
        std::fs::write(&preferences, before.to_string()).unwrap();

        clear_profile(&profile).unwrap();
        let mut left = std::fs::read_dir(&data)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(left, ["Bookmarks", "Preferences"]);
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&preferences).unwrap()).unwrap();
        assert_eq!(after, settings(serde_json::json!({ "sound": {} })));
        std::fs::remove_dir_all(&profile).unwrap();
    }

    #[test]
    fn test_requested_permissions() {
        let known = [(1, Permission::Microphone), (2, Permission::Camera)];
        assert_eq!(
            requested_permissions(3, &known),
            Some(vec![Permission::Microphone, Permission::Camera])
        );
        assert_eq!(
            requested_permissions(2, &known),
            Some(vec![Permission::Camera])
        );
        assert_eq!(requested_permissions(6, &known), None);
        assert_eq!(requested_permissions(0, &known), None);
    }

    #[test]
    fn test_dev_tools_select_the_inspected_node() {
        let answer = format!(r#"{{"id":{INSPECT_REQUEST},"result":{{"backendNodeId":7}}}}"#);
        assert_eq!(
            inspect_event(&answer).as_deref(),
            Some(r#"{"method":"Overlay.inspectNodeRequested","params":{"backendNodeId":7}}"#)
        );
        assert_eq!(
            inspect_event(r#"{"id":7,"result":{"backendNodeId":7}}"#),
            None
        );
        assert_eq!(inspect_event(r#"{"method":"DOM.documentUpdated"}"#), None);
    }

    #[test]
    fn test_damage_bounds_dirty_rects() {
        let rects = [
            Rect {
                x: 10,
                y: 20,
                width: 5,
                height: 5,
            },
            Rect {
                x: -4,
                y: 30,
                width: 10,
                height: 100,
            },
        ];
        assert_eq!(
            Damage::from_rects(Some(&rects), 50, 60),
            Damage {
                left: 0,
                top: 20,
                right: 15,
                bottom: 60,
            }
        );
        assert_eq!(Damage::from_rects(None, 50, 60), Damage::full(50, 60));
    }

    #[test]
    fn test_surfaces_catch_up_with_frames() {
        fn contents(ring: &SurfaceRing, descriptor: i32) -> Vec<u8> {
            let surface = ring
                .surfaces
                .iter()
                .find(|surface| surface.file.as_raw_fd() == descriptor)
                .unwrap();
            let mut bytes = vec![0; ring.width * ring.height * BYTES_PER_PIXEL];
            surface.file.read_exact_at(&mut bytes, 0).unwrap();
            bytes
        }

        let (width, height) = (4, 3);
        let mut ring = SurfaceRing::new(width, height).unwrap();
        let mut pixels = vec![1; width * height * BYTES_PER_PIXEL];
        let first = ring.write(&pixels, Damage::full(width, height)).unwrap();
        assert_eq!(contents(&ring, first), pixels);

        // Each change is one pixel, but a surface may have missed the ones before it.
        for step in 0..6 {
            let (x, y) = (step % width, step % height);
            let start = (y * width + x) * BYTES_PER_PIXEL;
            pixels[start..start + BYTES_PER_PIXEL].fill(10 + step as u8);
            let damage = Damage {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            };
            let written = ring.write(&pixels, damage).unwrap();
            assert_eq!(contents(&ring, written), pixels, "after step {step}");
        }
    }

    #[test]
    fn test_damage_byte_ranges() {
        assert!(Damage::full(4, 3).byte_ranges(4).eq(std::iter::once(0..48)));
        let part = Damage {
            left: 1,
            top: 1,
            right: 3,
            bottom: 3,
        };
        assert_eq!(part.byte_ranges(4).collect::<Vec<_>>(), [20..28, 36..44]);
        let empty = Damage { bottom: 1, ..part };
        assert_eq!(empty.byte_ranges(4).count(), 0);
    }

    #[test]
    fn test_popup_is_clipped_to_the_page() {
        let popup = |left, top| Popup {
            left,
            top,
            width: 2,
            height: 2,
            pixels: (1..=4).flat_map(|value| [value; BYTES_PER_PIXEL]).collect(),
        };
        let draw = |popup: Popup| {
            let mut frame = vec![0; 3 * 3 * BYTES_PER_PIXEL];
            let covered = popup.draw_over(&mut frame, 3, 3);
            let values: Vec<u8> = frame
                .chunks(BYTES_PER_PIXEL)
                .map(|pixel| pixel[0])
                .collect();
            (values, covered)
        };
        assert_eq!(draw(popup(0, 1)).0, [0, 0, 0, 1, 2, 0, 3, 4, 0]);
        assert_eq!(draw(popup(2, 2)).0, [0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(draw(popup(-1, -1)).0, [4, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(draw(popup(3, 0)), (vec![0; 9], None));
        assert_eq!(draw(Popup::default()), (vec![0; 9], None));
    }

    #[test]
    fn test_symbols_have_a_key() {
        for symbol in "!@#$%^&*()_+{}|:\"<>?~".chars() {
            let key = unshifted(&symbol.to_string()).unwrap();
            assert_ne!(key_codes(key), (0, 0), "{symbol}");
        }
        assert_eq!(unshifted("a"), None);
    }
}
