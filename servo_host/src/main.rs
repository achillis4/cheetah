//! Runs Servo for one browser tab of Cheetah.
//!
//! Cheetah starts this process with `--frames <path>` and talks to it in JSON lines: commands on
//! stdin, events on stdout. Servo renders with the GPU into an offscreen framebuffer; each new
//! frame is copied as BGRA into one of two slots of the shared file at `<path>`, and a `frame`
//! event names the slot. The window this process creates is never shown: it only provides the
//! OpenGL context.

use std::cell::Cell;
use std::fs::OpenOptions;
use std::io::{BufRead as _, Write as _};
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::{Context as _, Result, anyhow};
use euclid::{Box2D, Point2D, Scale};
use memmap2::MmapMut;
use serde::{Deserialize, Serialize};
use servo::{
    Code, DevicePoint, EventLoopWaker, InputEvent, Key, KeyState, KeyboardEvent, LoadStatus,
    Location, Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent, MouseMoveEvent,
    NamedKey, OffscreenRenderingContext, RenderingContext, Servo, ServoBuilder, WebView,
    WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
    WindowRenderingContext,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS as _};
use winit::raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};
use winit::window::{Window, WindowId};

/// The largest frame a slot holds, in device pixels.
const MAX_WIDTH: u32 = 4096;
const MAX_HEIGHT: u32 = 2560;
const SLOT_BYTES: usize = (MAX_WIDTH * MAX_HEIGHT * 4) as usize;
const SLOT_COUNT: usize = 2;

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
        // Cheetah closed its end: nobody is left to show this tab.
        log::info!("stopping, stdout closed: {error:#}");
        std::process::exit(0);
    }
}

#[derive(Debug)]
enum UserEvent {
    Wake,
    Command(Command),
    StdinClosed,
}

#[derive(Clone)]
struct Waker(EventLoopProxy<UserEvent>);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        self.0.send_event(UserEvent::Wake).ok();
    }
}

struct FrameWriter {
    map: MmapMut,
    next_slot: usize,
}

impl FrameWriter {
    fn create(path: &PathBuf) -> Result<Self> {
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

    /// Copies an RGBA frame into the next slot as BGRA and returns the slot.
    fn write(&mut self, rgba: &[u8]) -> usize {
        let slot = self.next_slot;
        self.next_slot = (slot + 1) % SLOT_COUNT;
        let start = slot * SLOT_BYTES;
        let target = &mut self.map[start..start + rgba.len().min(SLOT_BYTES)];
        for (target, source) in target.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
            target[0] = source[2];
            target[1] = source[1];
            target[2] = source[0];
            target[3] = source[3];
        }
        slot
    }
}

struct Delegate {
    needs_paint: Cell<bool>,
}

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.needs_paint.set(true);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        send(&Event::Title {
            title: title.unwrap_or_default(),
        });
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        send(&Event::Url { url: url.into() });
        send_history(&webview);
    }

    fn notify_load_status_changed(&self, _: WebView, status: LoadStatus) {
        send(&Event::Loading {
            loading: status != LoadStatus::Complete,
        });
    }

    fn notify_history_changed(&self, webview: WebView, _: Vec<Url>, _: usize) {
        send_history(&webview);
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        send(&Event::Crashed { reason });
    }
}

fn send_history(webview: &WebView) {
    send(&Event::History {
        can_go_back: webview.can_go_back(),
        can_go_forward: webview.can_go_forward(),
    });
}

struct Running {
    // Keeps the OpenGL context's window alive.
    _window: Window,
    servo: Servo,
    rendering_context: Rc<OffscreenRenderingContext>,
    webview: WebView,
    delegate: Rc<Delegate>,
    frames: FrameWriter,
    scale: Cell<f32>,
}

enum App {
    Starting {
        waker: Waker,
        frames_path: PathBuf,
        /// Commands that arrived before Servo was ready, such as the first resize.
        pending: Vec<Command>,
    },
    Running(Box<Running>),
    Failed,
}

impl App {
    fn start(event_loop: &ActiveEventLoop, waker: Waker, frames_path: &PathBuf) -> Result<Running> {
        let window = event_loop.create_window(
            Window::default_attributes()
                .with_visible(false)
                .with_inner_size(PhysicalSize::new(1, 1)),
        )?;
        let display_handle = event_loop.display_handle()?;
        let window_handle = window.window_handle()?;
        let window_context = Rc::new(
            WindowRenderingContext::new(display_handle, window_handle, window.inner_size())
                .map_err(|error| anyhow!("creating the OpenGL context: {error:?}"))?,
        );
        window_context
            .make_current()
            .map_err(|error| anyhow!("making the OpenGL context current: {error:?}"))?;
        let rendering_context =
            Rc::new(window_context.offscreen_context(PhysicalSize::new(800, 600)));

        let servo = ServoBuilder::default()
            .event_loop_waker(Box::new(waker))
            .build();
        servo.setup_logging();

        let delegate = Rc::new(Delegate {
            needs_paint: Cell::new(false),
        });
        let webview = WebViewBuilder::new(&servo, rendering_context.clone())
            .delegate(delegate.clone())
            .build();
        webview.set_focused(true);

        Ok(Running {
            _window: window,
            servo,
            rendering_context,
            webview,
            delegate,
            frames: FrameWriter::create(frames_path)?,
            scale: Cell::new(1.),
        })
    }
}

impl Running {
    fn handle(&mut self, command: Command, event_loop: &ActiveEventLoop) {
        let point = |x: f32, y: f32| {
            let scale = self.scale.get();
            WebViewPoint::Device(DevicePoint::new(x * scale, y * scale))
        };
        match command {
            Command::Navigate { url } => match Url::parse(&url) {
                Ok(url) => self.webview.load(url),
                Err(error) => log::error!("not a URL: {url}: {error}"),
            },
            Command::Back => {
                self.webview.go_back(1);
            }
            Command::Forward => {
                self.webview.go_forward(1);
            }
            Command::Reload => self.webview.reload(),
            Command::Resize {
                width,
                height,
                scale,
            } => {
                let size =
                    PhysicalSize::new(width.clamp(1, MAX_WIDTH), height.clamp(1, MAX_HEIGHT));
                self.scale.set(scale);
                // This resizes the rendering context too, and does nothing if the context
                // already has the size, so the context must not be resized first.
                self.webview.resize(size);
                self.webview.set_hidpi_scale_factor(Scale::new(scale));
            }
            Command::Visible { visible } => {
                if visible {
                    self.webview.show();
                } else {
                    self.webview.hide();
                }
            }
            Command::MouseMove { x, y } => {
                self.webview
                    .notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point(x, y))));
            }
            Command::MouseButton { x, y, button, down } => {
                let button = match button {
                    0 => MouseButton::Primary,
                    1 => MouseButton::Auxiliary,
                    2 => MouseButton::Secondary,
                    3 => MouseButton::Back,
                    4 => MouseButton::Forward,
                    other => MouseButton::Other(other),
                };
                let action = if down {
                    MouseButtonAction::Down
                } else {
                    MouseButtonAction::Up
                };
                self.webview
                    .notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                        action,
                        button,
                        point(x, y),
                    )));
            }
            Command::Wheel { x, y, dx, dy } => {
                let scale = f64::from(self.scale.get());
                self.webview
                    .notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        WheelDelta {
                            x: -dx * scale,
                            y: -dy * scale,
                            z: 0.,
                            mode: WheelMode::DeltaPixel,
                        },
                        point(x, y),
                        Modifiers::empty(),
                    )));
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
                let mut modifiers = Modifiers::empty();
                modifiers.set(Modifiers::SHIFT, shift);
                modifiers.set(Modifiers::CONTROL, control);
                modifiers.set(Modifiers::ALT, alt);
                modifiers.set(Modifiers::META, meta);
                let state = if down { KeyState::Down } else { KeyState::Up };
                self.webview.notify_input_event(InputEvent::Keyboard(
                    KeyboardEvent::new_without_event(
                        state,
                        key_from_name(&key, text),
                        Code::Unidentified,
                        Location::Standard,
                        modifiers,
                        false,
                        false,
                    ),
                ));
            }
            Command::Focus => self.webview.set_focused(true),
            Command::Quit => event_loop.exit(),
        }
    }

    fn paint_if_needed(&mut self) {
        if !self.delegate.needs_paint.replace(false) {
            return;
        }
        self.webview.paint();
        let size = self.rendering_context.size();
        let rectangle = Box2D::new(
            Point2D::zero(),
            Point2D::new(size.width as i32, size.height as i32),
        );
        let Some(image) = self.rendering_context.read_to_image(rectangle) else {
            return;
        };
        let slot = self.frames.write(image.as_raw());
        send(&Event::Frame {
            slot,
            width: image.width(),
            height: image.height(),
        });
    }
}

/// Maps GPUI's key names to DOM keys.
fn key_from_name(name: &str, text: Option<String>) -> Key {
    let named = match name {
        "enter" => Some(NamedKey::Enter),
        "backspace" => Some(NamedKey::Backspace),
        "tab" => Some(NamedKey::Tab),
        "escape" => Some(NamedKey::Escape),
        "left" => Some(NamedKey::ArrowLeft),
        "right" => Some(NamedKey::ArrowRight),
        "up" => Some(NamedKey::ArrowUp),
        "down" => Some(NamedKey::ArrowDown),
        "delete" => Some(NamedKey::Delete),
        "home" => Some(NamedKey::Home),
        "end" => Some(NamedKey::End),
        "pageup" => Some(NamedKey::PageUp),
        "pagedown" => Some(NamedKey::PageDown),
        "shift" => Some(NamedKey::Shift),
        "control" => Some(NamedKey::Control),
        "alt" => Some(NamedKey::Alt),
        "cmd" | "platform" => Some(NamedKey::Meta),
        _ => None,
    };
    match named {
        Some(named) => Key::Named(named),
        None if name == "space" => Key::Character(" ".into()),
        None => Key::Character(text.unwrap_or_else(|| name.to_string())),
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Self::Starting {
            waker,
            frames_path,
            pending,
        } = self
        else {
            return;
        };
        let pending = std::mem::take(pending);
        match App::start(event_loop, waker.clone(), frames_path) {
            Ok(mut running) => {
                for command in pending {
                    running.handle(command, event_loop);
                }
                *self = Self::Running(Box::new(running));
                send(&Event::Ready);
            }
            Err(error) => {
                send(&Event::Crashed {
                    reason: format!("{error:#}"),
                });
                *self = Self::Failed;
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        if let Self::Starting { pending, .. } = self {
            match event {
                UserEvent::Command(command) => pending.push(command),
                UserEvent::StdinClosed => event_loop.exit(),
                UserEvent::Wake => {}
            }
            return;
        }
        let Self::Running(running) = self else {
            return;
        };
        match event {
            UserEvent::Wake => {}
            UserEvent::Command(command) => running.handle(command, event_loop),
            UserEvent::StdinClosed => {
                event_loop.exit();
                return;
            }
        }
        running.servo.spin_event_loop();
        running.paint_if_needed();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let frames_path = match (arguments.next().as_deref(), arguments.next()) {
        (Some("--frames"), Some(path)) => PathBuf::from(path),
        _ => return Err(anyhow!("usage: cheetah-servo-host --frames <path>")),
    };

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow!("could not install the TLS crypto provider"))?;

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        // No Dock icon or menu bar: the page is shown inside Cheetah.
        .with_activation_policy(ActivationPolicy::Prohibited)
        .with_default_menu(false)
        .build()?;
    let proxy = event_loop.create_proxy();

    std::thread::spawn({
        let proxy = proxy.clone();
        move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Command>(&line) {
                    Ok(command) => {
                        if proxy.send_event(UserEvent::Command(command)).is_err() {
                            return;
                        }
                    }
                    Err(error) => log::error!("bad command {line:?}: {error}"),
                }
            }
            proxy.send_event(UserEvent::StdinClosed).ok();
        }
    });

    let mut app = App::Starting {
        waker: Waker(proxy),
        frames_path,
        pending: Vec::new(),
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_key_from_name() {
        assert_eq!(key_from_name("enter", None), Key::Named(NamedKey::Enter));
        assert_eq!(
            key_from_name("space", Some(" ".into())),
            Key::Character(" ".into())
        );
        assert_eq!(
            key_from_name("a", Some("A".into())),
            Key::Character("A".into())
        );
    }

    #[test]
    fn test_commands_parse() {
        let command: Command =
            serde_json::from_str(r#"{"type":"resize","width":800,"height":600,"scale":2.0}"#)
                .unwrap();
        assert!(matches!(command, Command::Resize { width: 800, .. }));
    }
}
