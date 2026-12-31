//! The Servo engine for the browser item. Servo runs in its own process, `cheetah-servo-host`
//! (built from `servo_host/`), which renders offscreen and hands each frame over through a
//! shared file; this crate starts it, forwards commands and input, and turns frames into pixel
//! buffers that the browser item draws.

use std::{
    io::{BufReader, Write as _},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use browser::{BrowserEngine, BrowserEngineProvider, BrowserEvent, BrowserInput};
use futures::channel::mpsc;
use gpui::{App, Bounds, MouseButton, NavigationDirection, Pixels, Window};
use serde::{Deserialize, Serialize};

const HOST_BINARY: &str = "cheetah-servo-host";
const SLOT_BYTES: usize = 4096 * 2560 * 4;

pub fn init(cx: &mut App) {
    browser::set_engine_provider(ServoProvider, cx);
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HostCommand {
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
        slot: usize,
        width: u32,
        height: u32,
    },
    Crashed {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct FrameInfo {
    sequence: usize,
    slot: usize,
    width: u32,
    height: u32,
}

/// Where the host binary is: next to Cheetah's executable in a bundle, or in `servo_host/`'s
/// build output when running from the repository.
fn host_binary() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CHEETAH_SERVO_HOST") {
        return Ok(PathBuf::from(path));
    }
    let bundled = std::env::current_exe()?
        .parent()
        .map(|directory| directory.join(HOST_BINARY));
    if let Some(bundled) = bundled.filter(|path| path.exists()) {
        return Ok(bundled);
    }
    let built = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../servo_host/target.noindex/release")
        .join(HOST_BINARY);
    if built.exists() {
        return Ok(built);
    }
    Err(anyhow!(
        "{HOST_BINARY} was not found; build it with script/build-servo-host"
    ))
}

struct ServoProvider;

impl BrowserEngineProvider for ServoProvider {
    fn name(&self) -> &'static str {
        "Servo"
    }

    fn create(
        &self,
        events: mpsc::UnboundedSender<BrowserEvent>,
        _: &mut Window,
        _: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        Ok(Box::new(ServoEngine::start(events)?))
    }
}

struct ServoEngine {
    child: Child,
    commands: std::sync::mpsc::Sender<HostCommand>,
    frames_path: PathBuf,
    latest_frame: Arc<Mutex<Option<FrameInfo>>>,
    #[cfg(target_os = "macos")]
    drawn_frame: Option<(FrameInfo, core_video::pixel_buffer::CVPixelBuffer)>,
    /// Frames are copied into these in turn. Allocating an IOSurface for every frame grew
    /// Cheetah's memory by gigabytes before they were released.
    #[cfg(target_os = "macos")]
    pixel_buffers: Vec<core_video::pixel_buffer::CVPixelBuffer>,
    #[cfg(target_os = "macos")]
    next_pixel_buffer: usize,
}

impl ServoEngine {
    fn start(events: mpsc::UnboundedSender<BrowserEvent>) -> Result<Self> {
        static NEXT_ENGINE: AtomicUsize = AtomicUsize::new(0);
        let frames_path = std::env::temp_dir().join(format!(
            "cheetah-servo-{}-{}.frames",
            std::process::id(),
            NEXT_ENGINE.fetch_add(1, Ordering::Relaxed)
        ));
        let binary = host_binary()?;
        let mut child = Command::new(&binary)
            .arg("--frames")
            .arg(&frames_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("starting {}", binary.display()))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let stdout = child.stdout.take().context("no stdout")?;

        // Writes happen on their own thread so that a busy host never blocks the UI.
        let (commands, command_queue) = std::sync::mpsc::channel::<HostCommand>();
        std::thread::Builder::new()
            .name("servo-host-commands".into())
            .spawn(move || {
                for command in command_queue {
                    let line = match serde_json::to_string(&command) {
                        Ok(line) => line,
                        Err(error) => {
                            log::error!("could not encode {command:?}: {error}");
                            continue;
                        }
                    };
                    if writeln!(stdin, "{line}")
                        .and_then(|()| stdin.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        let latest_frame = Arc::new(Mutex::new(None));
        std::thread::Builder::new()
            .name("servo-host-events".into())
            .spawn({
                let latest_frame = latest_frame.clone();
                move || read_events(BufReader::new(stdout), events, latest_frame)
            })?;

        Ok(Self {
            child,
            commands,
            frames_path,
            latest_frame,
            #[cfg(target_os = "macos")]
            drawn_frame: None,
            #[cfg(target_os = "macos")]
            pixel_buffers: Vec::new(),
            #[cfg(target_os = "macos")]
            next_pixel_buffer: 0,
        })
    }

    fn send(&self, command: HostCommand) {
        if self.commands.send(command).is_err() {
            log::debug!("the Servo host has stopped");
        }
    }

    #[cfg(target_os = "macos")]
    fn read_frame(&mut self, frame: FrameInfo) -> Result<core_video::pixel_buffer::CVPixelBuffer> {
        use core_foundation::{
            base::{CFType, TCFType as _},
            boolean::CFBoolean,
            dictionary::CFDictionary,
            string::CFString,
        };
        use core_video::pixel_buffer::{
            CVPixelBuffer, CVPixelBufferKeys, kCVPixelFormatType_32BGRA,
        };
        use std::os::unix::fs::FileExt as _;

        let width = frame.width as usize;
        let height = frame.height as usize;
        let options = CFDictionary::<CFString, CFType>::from_CFType_pairs(&[
            (
                CFString::from(CVPixelBufferKeys::IOSurfaceProperties),
                CFDictionary::<CFString, CFType>::from_CFType_pairs(&[]).as_CFType(),
            ),
            (
                CFString::from(CVPixelBufferKeys::MetalCompatibility),
                CFBoolean::true_value().as_CFType(),
            ),
        ]);
        const PIXEL_BUFFER_COUNT: usize = 3;
        let index = self.next_pixel_buffer;
        self.next_pixel_buffer = (index + 1) % PIXEL_BUFFER_COUNT;
        let reusable = self
            .pixel_buffers
            .get(index)
            .filter(|buffer| buffer.get_width() == width && buffer.get_height() == height);
        let buffer = match reusable {
            Some(buffer) => buffer.clone(),
            None => {
                let buffer =
                    CVPixelBuffer::new(kCVPixelFormatType_32BGRA, width, height, Some(&options))
                        .map_err(|status| anyhow!("CVPixelBufferCreate failed: {status}"))?;
                if index < self.pixel_buffers.len() {
                    self.pixel_buffers[index] = buffer.clone();
                } else {
                    self.pixel_buffers.push(buffer.clone());
                }
                buffer
            }
        };

        let file = std::fs::File::open(&self.frames_path)?;
        let row_bytes = width * 4;
        let slot_start = (frame.slot * SLOT_BYTES) as u64;
        buffer.lock_base_address(0);
        let result = (|| {
            let bytes_per_row = buffer.get_bytes_per_row();
            // SAFETY: the base address is locked and spans `bytes_per_row * height` bytes.
            let pixels = unsafe {
                std::slice::from_raw_parts_mut(
                    buffer.get_base_address().cast::<u8>(),
                    bytes_per_row * height,
                )
            };
            if bytes_per_row == row_bytes {
                file.read_exact_at(pixels, slot_start)?;
            } else {
                for (row, target) in pixels.chunks_exact_mut(bytes_per_row).enumerate() {
                    file.read_exact_at(
                        &mut target[..row_bytes],
                        slot_start + (row * row_bytes) as u64,
                    )?;
                }
            }
            anyhow::Ok(())
        })();
        buffer.unlock_base_address(0);
        result?;
        Ok(buffer)
    }
}

fn read_events(
    stdout: impl std::io::BufRead,
    events: mpsc::UnboundedSender<BrowserEvent>,
    latest_frame: Arc<Mutex<Option<FrameInfo>>>,
) {
    let mut sequence = 0;
    for line in stdout.lines() {
        let Ok(line) = line else { break };
        let event = match serde_json::from_str::<HostEvent>(&line) {
            Ok(event) => event,
            Err(error) => {
                log::error!("bad event from the Servo host {line:?}: {error}");
                continue;
            }
        };
        let event = match event {
            HostEvent::Ready => continue,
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
                slot,
                width,
                height,
            } => {
                sequence += 1;
                if let Ok(mut latest_frame) = latest_frame.lock() {
                    *latest_frame = Some(FrameInfo {
                        sequence,
                        slot,
                        width,
                        height,
                    });
                }
                BrowserEvent::FrameReady
            }
            HostEvent::Crashed { reason } => BrowserEvent::Crashed(reason),
        };
        if events.unbounded_send(event).is_err() {
            return;
        }
    }
    if events
        .unbounded_send(BrowserEvent::Crashed("The Servo process stopped.".into()))
        .is_err()
    {
        log::debug!("the Servo host stopped after its tab closed");
    }
}

impl BrowserEngine for ServoEngine {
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
        match self.read_frame(latest) {
            Ok(buffer) => {
                self.drawn_frame = Some((latest, buffer.clone()));
                Some(buffer)
            }
            Err(error) => {
                log::error!("could not read a Servo frame: {error:#}");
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

impl Drop for ServoEngine {
    fn drop(&mut self) {
        if let Err(error) = self.child.kill().and_then(|()| self.child.wait().map(drop)) {
            log::debug!("stopping the Servo host: {error}");
        }
        if let Err(error) = std::fs::remove_file(&self.frames_path) {
            log::debug!("removing {}: {error}", self.frames_path.display());
        }
    }
}
