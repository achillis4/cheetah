//! Runs Chromium, through the Chromium Embedded Framework, for Cheetah's built-in browser: one
//! process for all tabs, with a CEF browser per tab.
//!
//! The protocol is the one `cheetah-servo-host` speaks, so Cheetah drives both the same way: JSON
//! lines, commands on stdin and events on stdout, each naming its tab. CEF renders each browser
//! offscreen and hands its frames over as BGRA, with the rectangles that changed. Those are
//! copied into one of three global IOSurfaces per tab, and a `frame` event names the surface,
//! which Cheetah draws without copying it. Hidden tabs give their surfaces up.
//!
//! Everything that touches CEF runs on its UI thread, the main thread: commands read from stdin
//! are posted there as tasks.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use cef::args::Args;
use cef::*;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
#[expect(deprecated, reason = "see SharedSurface")]
use objc2_io_surface::kIOSurfaceIsGlobal;
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight,
    kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use serde::{Deserialize, Serialize};

/// The largest frame, in device pixels.
const MAX_WIDTH: u32 = 8192;
const MAX_HEIGHT: u32 = 8192;
/// Cheetah draws the latest surface while the next frame is copied into another one.
const SURFACE_COUNT: usize = 3;
const PIXEL_FORMAT_BGRA: i32 = 0x4247_5241;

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
    Quit,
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
    History {
        can_go_back: bool,
        can_go_forward: bool,
    },
    /// The global ID of the IOSurface holding the frame, in BGRA.
    Frame {
        surface: u32,
        width: u32,
        height: u32,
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
    let mut stdout = std::io::stdout().lock();
    let written = serde_json::to_writer(&mut stdout, &Outgoing { tab, event })
        .map_err(anyhow::Error::from)
        .and_then(|()| Ok(stdout.write_all(b"\n")?))
        .and_then(|()| Ok(stdout.flush()?));
    if let Err(error) = written {
        eprintln!("stopping, stdout closed: {error:#}");
        quit();
    }
}

static CACHE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Ends the process without waiting for CEF to shut down: its child processes stop on their own
/// once this one is gone, and nothing here needs saving.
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

/// A global IOSurface that frames are copied into, and the part of the latest frame it lacks.
///
/// Any process can look a global surface up by its ID, which is why Apple deprecated them. The
/// secure handoff is a Mach port per surface, sent through a bootstrap service that Cheetah
/// registers, as Chromium does between its processes; global surfaces keep this prototype small.
struct SharedSurface {
    surface: CFRetained<IOSurfaceRef>,
    missing: Option<Damage>,
}

impl SharedSurface {
    fn new(width: usize, height: usize) -> Result<Self> {
        let width_number = CFNumber::new_i32(width as i32);
        let height_number = CFNumber::new_i32(height as i32);
        let bytes_per_element = CFNumber::new_i32(4);
        let pixel_format = CFNumber::new_i32(PIXEL_FORMAT_BGRA);
        // SAFETY: the keys are constant CFStrings exported by IOSurface.
        #[expect(deprecated, reason = "see SharedSurface")]
        let keys: [&CFString; 5] = unsafe {
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
                kIOSurfaceIsGlobal,
            ]
        };
        let values: [&CFType; 5] = [
            &width_number,
            &height_number,
            &bytes_per_element,
            &pixel_format,
            CFBoolean::new(true),
        ];
        let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        // SAFETY: the properties have the types IOSurfaceCreate expects.
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
            .context("IOSurfaceCreate failed")?;
        Ok(Self {
            surface,
            missing: Some(Damage::full(width, height)),
        })
    }

    /// Copies the part of the frame this surface lacks from CEF's buffer.
    fn update(&mut self, pixels: &[u8], width: usize) -> Result<()> {
        let Some(missing) = self.missing.take() else {
            return Ok(());
        };
        let row_bytes = width * 4;
        // SAFETY: the surface is locked while its memory is written, and the seed may be null.
        unsafe {
            let status = self
                .surface
                .lock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
            if status != 0 {
                return Err(anyhow!("IOSurfaceLock failed: {status}"));
            }
            let base = self.surface.base_address().as_ptr().cast::<u8>();
            let bytes_per_row = self.surface.bytes_per_row();
            let start = missing.left * 4;
            let length = (missing.right - missing.left) * 4;
            for row in missing.top..missing.bottom {
                let source = row * row_bytes + start;
                if let Some(source) = pixels.get(source..source + length) {
                    std::ptr::copy_nonoverlapping(
                        source.as_ptr(),
                        base.add(row * bytes_per_row + start),
                        length,
                    );
                }
            }
            self.surface
                .unlock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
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

    /// Brings the next surface up to date with the frame and returns its ID.
    fn write(&mut self, pixels: &[u8], damage: Damage) -> Result<u32> {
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
        Ok(surface.surface.id())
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

/// A tab's state. CEF calls back into the handlers synchronously from some of the calls made
/// here, so each piece is borrowed only for as long as it is read or written.
struct Tab {
    browser: RefCell<Option<Browser>>,
    surfaces: RefCell<Option<SurfaceRing>>,
    /// The content area in device pixels, and the scale factor.
    size: Cell<(u32, u32, f32)>,
    visible: Cell<bool>,
    pressed_buttons: Cell<u32>,
    last_click: Cell<Option<Click>>,
}

impl Default for Tab {
    fn default() -> Self {
        Self {
            browser: RefCell::default(),
            surfaces: RefCell::default(),
            size: Cell::new((800 * 2, 600 * 2, 2.0)),
            visible: Cell::new(false),
            pressed_buttons: Cell::default(),
            last_click: Cell::default(),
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
                // Without this Chromium asks for access to the login keychain to encrypt
                // cookies.
                "use-mock-keychain",
                "noerrdialogs",
                "hide-crash-restore-bubble",
                // Pages can't show notifications from a tab inside Cheetah, and registering
                // for them makes macOS ask the user for permission.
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
            command_line.append_switch_with_value(
                Some(&"disable-features".into()),
                Some(
                    &"SystemNotifications,NativeNotifications,Translate,MediaRouter,\
                      OptimizationHints,AutofillServerCommunication"
                        .into(),
                ),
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
        quit();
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
            let browser = closed.and_then(|state| state.browser.borrow_mut().take());
            if let Some(host) = browser.and_then(|browser| browser.host()) {
                host.close_browser(1);
            }
            return;
        }
        Command::Quit => quit(),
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
    struct HostClient {
        tab: u64,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(HostRenderHandler::new(self.tab))
        }

        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(HostDisplayHandler::new(self.tab))
        }

        fn load_handler(&self) -> Option<LoadHandler> {
            Some(HostLoadHandler::new(self.tab))
        }

        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(HostLifeSpanHandler::new())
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

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::VIEW || buffer.is_null() {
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
                unsafe { std::slice::from_raw_parts(buffer, width_pixels * height_pixels * 4) };
            let damage = Damage::from_rects(dirty_rects, width_pixels, height_pixels);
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
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if frame.is_some_and(|frame| frame.is_main() != 0) {
                send(
                    self.tab,
                    &Event::Url {
                        url: url.map(CefString::to_string).unwrap_or_default(),
                    },
                );
            }
        }
    }
}

wrap_load_handler! {
    struct HostLoadHandler {
        tab: u64,
    }

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            _browser: Option<&mut Browser>,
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
    struct HostRequestHandler {
        tab: u64,
    }

    impl RequestHandler {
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
        // No Dock icon or menu bar: the pages are shown inside Cheetah.
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        Ok(())
    }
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
}
