//! The Chromium engine for the browser item. Chromium runs, through the Chromium Embedded
//! Framework, in its own app bundle, `cheetah-chromium-host.app` (built from `chromium_host/`),
//! because CEF must own its process's NSApplication. Every tab shares the host: this crate starts
//! it with the first tab and stops it with the last, forwards commands and input, and draws the
//! IOSurfaces the host copies frames into, without copying them again.

use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use browser::{BrowserEngine, BrowserEngineProvider, BrowserEvent, BrowserInput};
use futures::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, StreamExt as _, channel::mpsc,
};
use gpui::{App, AppContext as _, Bounds, MouseButton, NavigationDirection, Pixels, Task, Window};
use serde::{Deserialize, Serialize};

const HOST_BINARY: &str = "cheetah-chromium-host";
/// The host's executable inside its bundle.
const HOST_EXECUTABLE: &str = "cheetah-chromium-host.app/Contents/MacOS/cheetah-chromium-host";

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
}

#[derive(Debug, Serialize)]
struct Outgoing {
    tab: u64,
    #[serde(flatten)]
    command: HostCommand,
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
        surface: u32,
        width: u32,
        height: u32,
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

/// A frame the host finished, in the global IOSurface it names.
#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameInfo {
    surface: u32,
    width: u32,
    height: u32,
}

struct TabChannel {
    events: mpsc::UnboundedSender<BrowserEvent>,
    latest_frame: Arc<Mutex<Option<FrameInfo>>>,
}

type Tabs = Arc<Mutex<HashMap<u64, TabChannel>>>;

/// Where the host is: next to Cheetah's executable in a bundle, or in `chromium_host/`'s build
/// output when running from the repository.
fn host_binary() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CHEETAH_CHROMIUM_HOST") {
        return Ok(PathBuf::from(path));
    }
    let bundled = std::env::current_exe()?
        .parent()
        .map(|directory| directory.join(HOST_EXECUTABLE));
    if let Some(bundled) = bundled.filter(|path| path.exists()) {
        return Ok(bundled);
    }
    let built = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../chromium_host/target.noindex/bundle")
        .join(HOST_EXECUTABLE);
    if built.exists() {
        return Ok(built);
    }
    Err(anyhow!(
        "{HOST_BINARY} was not found; build it with script/build-chromium-host"
    ))
}

/// The host process. Every Chromium tab holds it, and the last one to close stops it.
struct Host {
    // Killed when dropped.
    _child: smol::process::Child,
    commands: mpsc::UnboundedSender<Outgoing>,
    tabs: Tabs,
    running: Arc<AtomicBool>,
    _tasks: [Task<()>; 2],
}

impl Host {
    fn start(cx: &mut App) -> Result<Self> {
        let binary = host_binary()?;
        let mut child = smol::process::Command::new(&binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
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
        let read_task = cx.background_spawn(read_events(
            smol::io::BufReader::new(stdout),
            tabs.clone(),
            running.clone(),
        ));

        Ok(Self {
            _child: child,
            commands,
            tabs,
            running,
            _tasks: [write_task, read_task],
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

async fn read_events(stdout: impl AsyncBufRead + Unpin, tabs: Tabs, running: Arc<AtomicBool>) {
    let mut lines = stdout.lines();
    while let Some(line) = lines.next().await {
        let Ok(line) = line else { break };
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
                for channel in tabs.values() {
                    channel
                        .events
                        .unbounded_send(BrowserEvent::Crashed(reason.clone()))
                        .ok();
                }
                continue;
            }
            HostEvent::Crashed { reason } => BrowserEvent::Crashed(reason),
            HostEvent::Title { title } => BrowserEvent::TitleChanged(title),
            HostEvent::Url { url } => BrowserEvent::UrlChanged(url),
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
                if let Some(channel) = tabs.get(&tab)
                    && let Ok(mut latest_frame) = channel.latest_frame.lock()
                {
                    *latest_frame = Some(FrameInfo {
                        surface,
                        width,
                        height,
                    });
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
                .unbounded_send(BrowserEvent::Crashed(
                    "The Chromium process stopped.".into(),
                ))
                .ok();
        }
    }
}

#[derive(Default)]
struct ChromiumProvider {
    host: RefCell<Weak<Host>>,
}

impl ChromiumProvider {
    fn host(&self, cx: &mut App) -> Result<Rc<Host>> {
        let running = self
            .host
            .borrow()
            .upgrade()
            .filter(|host| host.running.load(Ordering::Acquire));
        if let Some(host) = running {
            return Ok(host);
        }
        let host = Rc::new(Host::start(cx)?);
        *self.host.borrow_mut() = Rc::downgrade(&host);
        Ok(host)
    }
}

impl BrowserEngineProvider for ChromiumProvider {
    fn name(&self) -> &'static str {
        "Chromium"
    }

    fn create(
        &self,
        events: mpsc::UnboundedSender<BrowserEvent>,
        _: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        Ok(Box::new(ChromiumEngine::new(self.host(cx)?, events)))
    }
}

struct ChromiumEngine {
    host: Rc<Host>,
    tab: u64,
    latest_frame: Arc<Mutex<Option<FrameInfo>>>,
    #[cfg(target_os = "macos")]
    drawn_frame: Option<(FrameInfo, core_video::pixel_buffer::CVPixelBuffer)>,
    /// The host's surfaces this tab has looked up, by ID.
    #[cfg(target_os = "macos")]
    pixel_buffers: HashMap<u32, core_video::pixel_buffer::CVPixelBuffer>,
}

impl ChromiumEngine {
    fn new(host: Rc<Host>, events: mpsc::UnboundedSender<BrowserEvent>) -> Self {
        static NEXT_TAB: AtomicU64 = AtomicU64::new(1);
        let tab = NEXT_TAB.fetch_add(1, Ordering::Relaxed);
        let latest_frame = Arc::new(Mutex::new(None));
        if let Ok(mut tabs) = host.tabs.lock() {
            tabs.insert(
                tab,
                TabChannel {
                    events,
                    latest_frame: latest_frame.clone(),
                },
            );
        }
        host.send(tab, HostCommand::Create);
        Self {
            host,
            tab,
            latest_frame,
            #[cfg(target_os = "macos")]
            drawn_frame: None,
            #[cfg(target_os = "macos")]
            pixel_buffers: HashMap::new(),
        }
    }

    fn send(&self, command: HostCommand) {
        self.host.send(self.tab, command);
    }

    #[cfg(target_os = "macos")]
    fn pixel_buffer(
        &mut self,
        frame: FrameInfo,
    ) -> Result<core_video::pixel_buffer::CVPixelBuffer> {
        if let Some(buffer) = self.pixel_buffers.get(&frame.surface) {
            return Ok(buffer.clone());
        }
        // A resize replaces the host's surfaces; holding the old ones would keep them alive.
        self.pixel_buffers.retain(|_, buffer| {
            buffer.get_width() == frame.width as usize
                && buffer.get_height() == frame.height as usize
        });
        let buffer = pixel_buffer_for_surface(frame.surface)?;
        self.pixel_buffers.insert(frame.surface, buffer.clone());
        Ok(buffer)
    }
}

/// Wraps the global IOSurface with this ID in a pixel buffer, without copying it.
#[cfg(target_os = "macos")]
fn pixel_buffer_for_surface(id: u32) -> Result<core_video::pixel_buffer::CVPixelBuffer> {
    use core_foundation::base::{CFRelease, TCFType as _, kCFAllocatorDefault};
    use core_video::pixel_buffer::{CVPixelBuffer, CVPixelBufferRef};
    use std::ffi::c_void;

    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        fn IOSurfaceLookup(id: u32) -> *const c_void;
    }
    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferCreateWithIOSurface(
            allocator: *const c_void,
            surface: *const c_void,
            attributes: *const c_void,
            pixel_buffer: *mut CVPixelBufferRef,
        ) -> i32;
    }

    // SAFETY: IOSurfaceLookup returns a retained surface, or null when there is none.
    let surface = unsafe { IOSurfaceLookup(id) };
    if surface.is_null() {
        return Err(anyhow!("there is no IOSurface {id}"));
    }
    let mut pixel_buffer: CVPixelBufferRef = std::ptr::null_mut();
    // SAFETY: the surface is live, and the pixel buffer takes a reference of its own, so the
    // lookup's reference is released either way.
    let status = unsafe {
        let status = CVPixelBufferCreateWithIOSurface(
            kCFAllocatorDefault.cast(),
            surface,
            std::ptr::null(),
            &mut pixel_buffer,
        );
        CFRelease(surface);
        status
    };
    if status != 0 || pixel_buffer.is_null() {
        return Err(anyhow!("CVPixelBufferCreateWithIOSurface failed: {status}"));
    }
    // SAFETY: the pixel buffer was just created, and this takes over its reference.
    Ok(unsafe { CVPixelBuffer::wrap_under_create_rule(pixel_buffer) })
}

impl BrowserEngine for ChromiumEngine {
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
        // A hidden tab's host gives its surfaces up, so this lets go of them too.
        if !visible {
            if let Ok(mut latest_frame) = self.latest_frame.lock() {
                *latest_frame = None;
            }
            #[cfg(target_os = "macos")]
            {
                self.drawn_frame = None;
                self.pixel_buffers.clear();
            }
        }
        self.send(HostCommand::Visible { visible });
    }

    fn focus(&mut self, _: &mut Window) {
        self.send(HostCommand::Focus);
    }

    #[cfg(target_os = "macos")]
    fn frame(&mut self) -> Option<core_video::pixel_buffer::CVPixelBuffer> {
        let latest = (*self.latest_frame.lock().ok()?)?;
        if let Some((drawn, buffer)) = &self.drawn_frame
            && *drawn == latest
        {
            return Some(buffer.clone());
        }
        match self.pixel_buffer(latest) {
            Ok(buffer) => {
                self.drawn_frame = Some((latest, buffer.clone()));
                Some(buffer)
            }
            Err(error) => {
                log::error!("could not draw a Chromium frame: {error:#}");
                self.drawn_frame.as_ref().map(|(_, buffer)| buffer.clone())
            }
        }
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
}
