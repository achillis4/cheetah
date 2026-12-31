//! Runs Chromium, through the Chromium Embedded Framework, for one browser tab of Cheetah.
//!
//! The protocol is the one `cheetah-servo-host` speaks, so Cheetah drives both the same way.
//! Cheetah starts this process with `--frames <path>` and talks to it in JSON lines: commands on
//! stdin, events on stdout. CEF renders offscreen and hands each frame over as BGRA; it is copied
//! into one of two slots of the shared file at `<path>`, and a `frame` event names the slot.
//!
//! Everything that touches CEF runs on its UI thread, the main thread: commands read from stdin
//! are posted there as tasks.

use std::cell::{Cell, RefCell};
use std::fs::OpenOptions;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use cef::args::Args;
use cef::*;
use memmap2::MmapMut;
use serde::{Deserialize, Serialize};

/// The largest frame a slot holds, in device pixels.
const MAX_WIDTH: u32 = 4096;
const MAX_HEIGHT: u32 = 2560;
const SLOT_BYTES: usize = (MAX_WIDTH * MAX_HEIGHT * 4) as usize;
const SLOT_COUNT: usize = 2;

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
    Quit,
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
    History {
        can_go_back: bool,
        can_go_forward: bool,
    },
    Frame {
        slot: usize,
        width: u32,
        height: u32,
    },
    Crashed {
        reason: String,
    },
}

fn send(event: &Event) {
    let mut stdout = std::io::stdout().lock();
    let written = serde_json::to_writer(&mut stdout, event)
        .map_err(anyhow::Error::from)
        .and_then(|()| Ok(stdout.write_all(b"\n")?))
        .and_then(|()| Ok(stdout.flush()?));
    if let Err(error) = written {
        eprintln!("stopping, stdout closed: {error:#}");
        quit();
    }
}

static FRAMES_PATH: OnceLock<PathBuf> = OnceLock::new();
static CACHE_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Ends the process without waiting for CEF to shut down: its child processes stop on their own
/// once this one is gone, and nothing here needs saving.
fn quit() -> ! {
    if let Some(cache) = CACHE_PATH.get() {
        std::fs::remove_dir_all(cache).ok();
    }
    std::process::exit(0)
}

struct FrameWriter {
    map: MmapMut,
    next_slot: usize,
}

impl FrameWriter {
    fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        file.set_len((SLOT_BYTES * SLOT_COUNT) as u64)?;
        // SAFETY: the file is only written here and only read by Cheetah, which reads a slot
        // after the event that names it.
        let map = unsafe { MmapMut::map_mut(&file)? };
        Ok(Self { map, next_slot: 0 })
    }

    fn write(&mut self, bgra: &[u8]) -> usize {
        let slot = self.next_slot;
        self.next_slot = (slot + 1) % SLOT_COUNT;
        let start = slot * SLOT_BYTES;
        let length = bgra.len().min(SLOT_BYTES);
        self.map[start..start + length].copy_from_slice(&bgra[..length]);
        slot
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

/// The tab's state. CEF calls back into the render handler synchronously from some of the calls
/// made here, so each piece is borrowed only for as long as it is read or written.
#[derive(Default)]
struct Tab {
    browser: RefCell<Option<Browser>>,
    frames: RefCell<Option<FrameWriter>>,
    /// The content area in device pixels, and the scale factor.
    size: Cell<(u32, u32, f32)>,
    pressed_buttons: Cell<u32>,
    last_click: Cell<Option<Click>>,
}

thread_local! {
    static TAB: Tab = Tab {
        size: Cell::new((800 * 2, 600 * 2, 2.0)),
        ..Tab::default()
    };
}

fn browser() -> Option<Browser> {
    TAB.with(|tab| tab.browser.borrow().clone())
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
            // Without this Chromium asks for access to the login keychain to encrypt cookies.
            command_line.append_switch(Some(&"use-mock-keychain".into()));
            command_line.append_switch(Some(&"noerrdialogs".into()));
            command_line.append_switch(Some(&"hide-crash-restore-bubble".into()));
            // Pages can't show notifications from a tab inside Cheetah, and registering for them
            // makes macOS ask the user for permission.
            command_line.append_switch(Some(&"disable-notifications".into()));
            command_line.append_switch_with_value(
                Some(&"disable-features".into()),
                Some(&"SystemNotifications,NativeNotifications".into()),
            );
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(HostBrowserProcessHandler::new())
        }
    }
}

wrap_browser_process_handler! {
    struct HostBrowserProcessHandler;

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            if let Err(error) = start_tab() {
                eprintln!("could not open the tab: {error:#}");
                quit();
            }
        }
    }
}

fn start_tab() -> Result<()> {
    let frames_path = FRAMES_PATH.get().context("no frames path")?;
    let frames = FrameWriter::create(frames_path)?;
    TAB.with(|tab| *tab.frames.borrow_mut() = Some(frames));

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
        Some(&mut HostClient::new()),
        Some(&"about:blank".into()),
        Some(&browser_settings),
        None,
        None,
    )
    .ok_or_else(|| anyhow!("CEF did not create a browser"))?;
    TAB.with(|tab| *tab.browser.borrow_mut() = Some(browser));

    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            match serde_json::from_str::<Command>(&line) {
                Ok(command) => {
                    let mut task = RunCommand::new(Arc::new(Mutex::new(Some(command))));
                    if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                        break;
                    }
                }
                Err(error) => eprintln!("bad command {line:?}: {error}"),
            }
        }
        quit();
    });

    send(&Event::Ready);
    Ok(())
}

wrap_task! {
    struct RunCommand {
        command: Arc<Mutex<Option<Command>>>,
    }

    impl Task {
        fn execute(&self) {
            let command = self.command.lock().ok().and_then(|mut command| command.take());
            if let Some(command) = command {
                handle(command);
            }
        }
    }
}

fn handle(command: Command) {
    let Some(browser) = browser() else { return };
    let host = browser.host();
    match command {
        Command::Navigate { url } => {
            if let Some(frame) = browser.main_frame() {
                frame.load_url(Some(&url.as_str().into()));
            }
        }
        Command::Back => browser.go_back(),
        Command::Forward => browser.go_forward(),
        Command::Reload => browser.reload(),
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
            if TAB.with(|tab| tab.size.replace(size)) != size
                && let Some(host) = host
            {
                host.notify_screen_info_changed();
                host.was_resized();
            }
        }
        Command::Visible { visible } => {
            if let Some(host) = host {
                host.was_hidden((!visible).into());
            }
        }
        Command::MouseMove { x, y } => {
            if let Some(host) = host {
                host.send_mouse_move_event(Some(&mouse_event(x, y)), 0);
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
            let click_count = TAB.with(|tab| {
                let pressed = tab.pressed_buttons.get();
                tab.pressed_buttons.set(if down {
                    pressed | flag
                } else {
                    pressed & !flag
                });
                click_count(tab, button, x, y, down)
            });
            if let Some(host) = host {
                host.send_mouse_click_event(
                    Some(&mouse_event(x, y)),
                    button_type,
                    (!down).into(),
                    click_count,
                );
            }
        }
        Command::Wheel { x, y, dx, dy } => {
            if let Some(host) = host {
                host.send_mouse_wheel_event(Some(&mouse_event(x, y)), dx as i32, dy as i32);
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
            if meta && !control && !alt {
                // Offscreen browsers have no menu bar to turn these into edit commands.
                if down && let Some(frame) = browser.focused_frame() {
                    match (key.as_str(), shift) {
                        ("c", false) => return frame.copy(),
                        ("x", false) => return frame.cut(),
                        ("v", false) => return frame.paste(),
                        ("a", false) => return frame.select_all(),
                        ("z", false) => return frame.undo(),
                        ("z", true) => return frame.redo(),
                        _ => {}
                    }
                }
            }
            if let Some(host) = host {
                send_key(&host, &key, text.as_deref(), down, modifiers);
            }
        }
        Command::Focus => {
            if let Some(host) = host {
                host.set_focus(1);
            }
        }
        Command::Quit => quit(),
    }
}

fn mouse_event(x: f32, y: f32) -> MouseEvent {
    MouseEvent {
        x: x as i32,
        y: y as i32,
        modifiers: TAB.with(|tab| tab.pressed_buttons.get()),
    }
}

/// Counts presses of the same button close together in time and place, as double and triple
/// clicks.
fn click_count(tab: &Tab, button: u16, x: f32, y: f32, down: bool) -> i32 {
    const INTERVAL: Duration = Duration::from_millis(500);
    const DISTANCE: f32 = 4.;
    let now = Instant::now();
    let count = match tab.last_click.get() {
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
    tab.last_click.set(Some(Click {
        time: now,
        button,
        x,
        y,
        count,
    }));
    count
}

fn send_key(host: &BrowserHost, key: &str, text: Option<&str>, down: bool, modifiers: u32) {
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

/// The Windows virtual key code and the macOS key code for a key name as GPUI writes it. CEF's
/// macOS backend rebuilds a native key event from the latter.
fn key_codes(key: &str) -> (i32, i32) {
    const LETTERS: [i32; 26] = [
        0x00, 0x0B, 0x08, 0x02, 0x0E, 0x03, 0x05, 0x04, 0x22, 0x26, 0x28, 0x25, 0x2E, 0x2D, 0x1F,
        0x23, 0x0C, 0x0F, 0x01, 0x11, 0x20, 0x09, 0x0D, 0x07, 0x10, 0x06,
    ];
    const DIGITS: [i32; 10] = [0x1D, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19];
    match key {
        "enter" => (0x0D, 0x24),
        "tab" => (0x09, 0x30),
        "space" => (0x20, 0x31),
        "backspace" => (0x08, 0x33),
        "escape" => (0x1B, 0x35),
        "delete" => (0x2E, 0x75),
        "home" => (0x24, 0x73),
        "end" => (0x23, 0x77),
        "pageup" => (0x21, 0x74),
        "pagedown" => (0x22, 0x79),
        "left" => (0x25, 0x7B),
        "right" => (0x27, 0x7C),
        "down" => (0x28, 0x7D),
        "up" => (0x26, 0x7E),
        "-" => (0xBD, 0x1B),
        "=" => (0xBB, 0x18),
        "[" => (0xDB, 0x21),
        "]" => (0xDD, 0x1E),
        "\\" => (0xDC, 0x2A),
        ";" => (0xBA, 0x29),
        "'" => (0xDE, 0x27),
        "," => (0xBC, 0x2B),
        "." => (0xBE, 0x2F),
        "/" => (0xBF, 0x2C),
        "`" => (0xC0, 0x32),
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

wrap_client! {
    struct HostClient;

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(HostRenderHandler::new())
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(HostDisplayHandler::new())
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(HostLoadHandler::new())
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(HostLifeSpanHandler::new())
        }

        fn request_handler(&self) -> Option<RequestHandler> {
            Some(HostRequestHandler::new())
        }
    }
}

wrap_render_handler! {
    struct HostRenderHandler;

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let (width, height, scale) = TAB.with(|tab| tab.size.get());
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
            let Some(screen_info) = screen_info else {
                return 0;
            };
            screen_info.device_scale_factor = TAB.with(|tab| tab.size.get()).2;
            1
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() {
                return;
            }
            let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
                return;
            };
            if width == 0 || height == 0 || width > MAX_WIDTH || height > MAX_HEIGHT {
                return;
            }
            // SAFETY: CEF passes a BGRA buffer of `width * height` pixels that stays valid
            // for the length of this call.
            let pixels =
                unsafe { std::slice::from_raw_parts(buffer, (width * height * 4) as usize) };
            let slot = TAB.with(|tab| {
                tab.frames
                    .borrow_mut()
                    .as_mut()
                    .map(|frames| frames.write(pixels))
            });
            if let Some(slot) = slot {
                send(&Event::Frame {
                    slot,
                    width,
                    height,
                });
            }
        }
    }
}

wrap_display_handler! {
    struct HostDisplayHandler;

    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            send(&Event::Title {
                title: title.map(CefString::to_string).unwrap_or_default(),
            });
        }

        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if frame.is_some_and(|frame| frame.is_main() != 0) {
                send(&Event::Url {
                    url: url.map(CefString::to_string).unwrap_or_default(),
                });
            }
        }
    }
}

wrap_load_handler! {
    struct HostLoadHandler;

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            send(&Event::Loading {
                loading: is_loading != 0,
            });
            send(&Event::History {
                can_go_back: can_go_back != 0,
                can_go_forward: can_go_forward != 0,
            });
        }
    }
}

wrap_life_span_handler! {
    struct HostLifeSpanHandler;

    impl LifeSpanHandler {
        /// A tab shows one page: links that would open a window open in place instead.
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let (Some(browser), Some(url)) = (browser, target_url)
                && let Some(frame) = browser.main_frame()
            {
                frame.load_url(Some(url));
            }
            1
        }
    }
}

wrap_request_handler! {
    struct HostRequestHandler;

    impl RequestHandler {
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            error_code: ::std::os::raw::c_int,
            error_string: Option<&CefString>,
        ) {
            let detail = error_string.map(CefString::to_string).unwrap_or_default();
            send(&Event::Crashed {
                reason: format!("The page's process stopped ({error_code}): {detail}"),
            });
        }
    }
}

/// CEF requires the application object to implement `CefAppProtocol`, which tells it whether an
/// event is being sent.
mod application {
    use std::cell::Cell;

    use cef::application_mac::{CefAppProtocol, CrAppControlProtocol, CrAppProtocol};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Bool, NSObjectProtocol as _};
    use objc2::{
        ClassType as _, DefinedClass as _, MainThreadMarker, define_class, extern_methods, msg_send,
    };
    use objc2_app_kit::{NSApp, NSApplication, NSApplicationActivationPolicy, NSEvent};

    #[derive(Default)]
    pub struct HostApplicationIvars {
        handling_send_event: Cell<Bool>,
    }

    define_class!(
        #[unsafe(super(NSApplication))]
        #[ivars = HostApplicationIvars]
        pub struct HostApplication;

        impl HostApplication {
            #[unsafe(method(sendEvent:))]
            unsafe fn send_event(&self, event: &NSEvent) {
                let was_sending = self.ivars().handling_send_event.replace(Bool::YES);
                let _: () = unsafe { msg_send![super(self), sendEvent: event] };
                self.ivars().handling_send_event.set(was_sending);
            }

            #[unsafe(method(terminate:))]
            unsafe fn terminate(&self, _sender: Option<&AnyObject>) {
                super::quit();
            }
        }

        unsafe impl CrAppControlProtocol for HostApplication {
            #[unsafe(method(setHandlingSendEvent:))]
            unsafe fn set_handling_send_event(&self, handling_send_event: Bool) {
                self.ivars().handling_send_event.set(handling_send_event);
            }
        }

        unsafe impl CrAppProtocol for HostApplication {
            #[unsafe(method(isHandlingSendEvent))]
            unsafe fn is_handling_send_event(&self) -> Bool {
                self.ivars().handling_send_event.get()
            }
        }

        unsafe impl CefAppProtocol for HostApplication {}
    );

    impl HostApplication {
        extern_methods! {
            #[unsafe(method(sharedApplication))]
            fn shared_application() -> Retained<Self>;
        }
    }

    pub fn install() -> anyhow::Result<()> {
        let mtm =
            MainThreadMarker::new().ok_or_else(|| anyhow::anyhow!("not on the main thread"))?;
        HostApplication::shared_application();
        let app = NSApp(mtm);
        if !app.isKindOfClass(HostApplication::class()) {
            anyhow::bail!("the application object was created before CEF's");
        }
        // No Dock icon or menu bar: the page is shown inside Cheetah.
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        Ok(())
    }
}

/// Removes the caches of hosts that are no longer running; a host killed with its tab can't
/// remove its own.
fn remove_stale_caches(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_prefix("cheetah-chromium-"))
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

fn main() -> Result<()> {
    let executable = std::env::current_exe()?;
    let loader = library_loader::LibraryLoader::new(&executable, false);
    if !loader.load() {
        return Err(anyhow!("could not load the Chromium Embedded Framework"));
    }
    api_hash(sys::CEF_API_VERSION_LAST, 0);

    let args = Args::new();
    let mut app = HostApp::new();
    // CEF can start this executable for a child process; that returns its exit code here.
    let code = execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if code >= 0 {
        std::process::exit(code);
    }

    let mut arguments = std::env::args().skip(1);
    let frames_path = match (arguments.next().as_deref(), arguments.next()) {
        (Some("--frames"), Some(path)) => PathBuf::from(path),
        _ => return Err(anyhow!("usage: cheetah-chromium-host --frames <path>")),
    };
    FRAMES_PATH
        .set(frames_path)
        .map_err(|_| anyhow!("frames path set twice"))?;

    // Each host has its own profile, because Chromium allows one process per profile.
    let temporary = std::env::temp_dir();
    remove_stale_caches(&temporary);
    let cache = temporary.join(format!("cheetah-chromium-{}", std::process::id()));
    std::fs::create_dir_all(&cache)?;
    CACHE_PATH
        .set(cache.clone())
        .map_err(|_| anyhow!("cache path set twice"))?;

    application::install()?;

    // Chromium takes the outermost `.app` in the executable's path as its bundle, which is
    // Cheetah's when this bundle ships inside it, so its paths are given explicitly.
    let bundle = executable
        .ancestors()
        .nth(3)
        .context("the host is not in an app bundle")?;
    let frameworks = bundle.join("Contents/Frameworks");
    let path = |path: &Path| CefString::from(path.to_string_lossy().as_ref());
    let settings =
        Settings {
            windowless_rendering_enabled: true as _,
            main_bundle_path: path(bundle),
            framework_dir_path: path(&frameworks.join("Chromium Embedded Framework.framework")),
            browser_subprocess_path: path(&frameworks.join(
                "cheetah-chromium-host Helper.app/Contents/MacOS/cheetah-chromium-host Helper",
            )),
            root_cache_path: path(&cache),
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
    quit();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_codes() {
        assert_eq!(key_codes("a"), (0x41, 0x00));
        assert_eq!(key_codes("z"), (0x5A, 0x06));
        assert_eq!(key_codes("5"), (0x35, 0x17));
        assert_eq!(key_codes("enter"), (0x0D, 0x24));
        assert_eq!(key_codes("f13"), (0, 0));
    }

    #[test]
    fn test_commands_parse() {
        let command: Command =
            serde_json::from_str(r#"{"type":"resize","width":800,"height":600,"scale":2.0}"#)
                .unwrap();
        assert!(matches!(command, Command::Resize { width: 800, .. }));
    }
}
