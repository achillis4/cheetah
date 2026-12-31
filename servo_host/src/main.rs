//! Runs Servo for Cheetah's built-in browser: one process and one Servo for all tabs, with a
//! webview per tab.
//!
//! Cheetah talks to this process in JSON lines: commands on stdin, events on stdout, each naming
//! its tab. Servo renders each webview with the GPU into a framebuffer of its own, which is then
//! copied on the GPU, the right way up, into one of three global IOSurfaces. A `frame` event names
//! the surface, which Cheetah looks up and draws without copying it. Hidden tabs give their
//! surfaces up. The window this process creates is never shown: it only provides the OpenGL
//! context.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::{BufRead as _, Write as _};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use dpi::PhysicalSize;
use euclid::Scale;
use euclid::default::Size2D as UntypedSize2D;
use gleam::gl::{self, Gl};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
#[expect(deprecated, reason = "see SharedSurface")]
use objc2_io_surface::kIOSurfaceIsGlobal;
use objc2_io_surface::{
    IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight, kIOSurfacePixelFormat,
    kIOSurfaceWidth,
};
use serde::{Deserialize, Serialize};
use servo::{
    Code, DeviceIntRect, DevicePoint, EventLoopWaker, InputEvent, Key, KeyState, KeyboardEvent,
    LoadStatus, Location, Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseMoveEvent, NamedKey, Preferences, RenderingContext, RgbaImage, Servo, ServoBuilder,
    WebView, WebViewBuilder, WebViewDelegate, WebViewPoint, WheelDelta, WheelEvent, WheelMode,
    WindowRenderingContext,
};
use surfman::{Connection, Surface, SurfaceTexture};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS as _};
use winit::raw_window_handle::{HasDisplayHandle as _, HasWindowHandle as _};
use winit::window::{Window, WindowId};

/// The largest frame, in device pixels.
const MAX_WIDTH: u32 = 8192;
const MAX_HEIGHT: u32 = 8192;
/// Cheetah draws the latest surface while the next frame is copied into another one.
const SURFACE_COUNT: usize = 3;
const PIXEL_FORMAT_BGRA: i32 = 0x4247_5241;
const TEXTURE_RECTANGLE: gl::GLenum = 0x84F5;
const UNSIGNED_INT_8_8_8_8_REV: gl::GLenum = 0x8367;
/// Pages that animate all the time, such as one with a pulsing badge, make Servo produce more
/// frames than the display shows.
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

#[link(name = "OpenGL", kind = "framework")]
unsafe extern "C" {
    fn CGLGetCurrentContext() -> *mut c_void;
    fn CGLTexImageIOSurface2D(
        context: *mut c_void,
        target: gl::GLenum,
        internal_format: gl::GLenum,
        width: gl::GLsizei,
        height: gl::GLsizei,
        format: gl::GLenum,
        kind: gl::GLenum,
        surface: &IOSurfaceRef,
        plane: u32,
    ) -> i32;
}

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
        // Cheetah closed its end: nobody is left to show the tabs.
        log::info!("stopping, stdout closed: {error:#}");
        std::process::exit(0);
    }
}

#[derive(Debug)]
enum UserEvent {
    Wake,
    Command(Incoming),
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

/// The framebuffer Servo renders a webview into. Like Servo's own offscreen context, it is upside
/// down: OpenGL's rows start at the bottom.
struct RenderTarget {
    gl: Rc<dyn Gl>,
    framebuffer: gl::GLuint,
    texture: gl::GLuint,
    depth: gl::GLuint,
}

impl RenderTarget {
    fn new(gl: Rc<dyn Gl>, size: PhysicalSize<u32>) -> Self {
        let (width, height) = (size.width as gl::GLsizei, size.height as gl::GLsizei);
        let framebuffer = gl.gen_framebuffers(1)[0];
        gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer);

        let texture = gl.gen_textures(1)[0];
        gl.bind_texture(gl::TEXTURE_2D, texture);
        gl.tex_image_2d(
            gl::TEXTURE_2D,
            0,
            gl::RGBA as gl::GLint,
            width,
            height,
            0,
            gl::RGBA,
            gl::UNSIGNED_BYTE,
            None,
        );
        gl.tex_parameter_i(
            gl::TEXTURE_2D,
            gl::TEXTURE_MAG_FILTER,
            gl::NEAREST as gl::GLint,
        );
        gl.tex_parameter_i(
            gl::TEXTURE_2D,
            gl::TEXTURE_MIN_FILTER,
            gl::NEAREST as gl::GLint,
        );
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            gl::TEXTURE_2D,
            texture,
            0,
        );
        gl.bind_texture(gl::TEXTURE_2D, 0);

        let depth = gl.gen_renderbuffers(1)[0];
        gl.bind_renderbuffer(gl::RENDERBUFFER, depth);
        gl.renderbuffer_storage(gl::RENDERBUFFER, gl::DEPTH_COMPONENT24, width, height);
        gl.framebuffer_renderbuffer(
            gl::FRAMEBUFFER,
            gl::DEPTH_ATTACHMENT,
            gl::RENDERBUFFER,
            depth,
        );
        Self {
            gl,
            framebuffer,
            texture,
            depth,
        }
    }
}

impl Drop for RenderTarget {
    fn drop(&mut self) {
        self.gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
        self.gl.delete_textures(&[self.texture]);
        self.gl.delete_renderbuffers(&[self.depth]);
        self.gl.delete_framebuffers(&[self.framebuffer]);
    }
}

/// A global IOSurface that frames are copied into, with the framebuffer that writes to it.
///
/// Any process can look a global surface up by its ID, which is why Apple deprecated them. The
/// secure handoff is a Mach port per surface, sent through a bootstrap service that Cheetah
/// registers, as Chromium does between its processes; global surfaces keep this prototype small.
struct SharedSurface {
    gl: Rc<dyn Gl>,
    surface: CFRetained<IOSurfaceRef>,
    framebuffer: gl::GLuint,
    texture: gl::GLuint,
}

impl SharedSurface {
    fn new(gl: Rc<dyn Gl>, size: PhysicalSize<u32>) -> Result<Self> {
        let width = CFNumber::new_i32(size.width as i32);
        let height = CFNumber::new_i32(size.height as i32);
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
            &width,
            &height,
            &bytes_per_element,
            &pixel_format,
            CFBoolean::new(true),
        ];
        let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        // SAFETY: the properties have the types IOSurfaceCreate expects.
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
            .context("IOSurfaceCreate failed")?;

        let texture = gl.gen_textures(1)[0];
        gl.bind_texture(TEXTURE_RECTANGLE, texture);
        // SAFETY: Servo keeps its OpenGL context current on this thread.
        let error = unsafe {
            CGLTexImageIOSurface2D(
                CGLGetCurrentContext(),
                TEXTURE_RECTANGLE,
                gl::RGBA,
                size.width as gl::GLsizei,
                size.height as gl::GLsizei,
                gl::BGRA,
                UNSIGNED_INT_8_8_8_8_REV,
                &surface,
                0,
            )
        };
        gl.bind_texture(TEXTURE_RECTANGLE, 0);
        let framebuffer = gl.gen_framebuffers(1)[0];
        let shared = Self {
            gl: gl.clone(),
            surface,
            framebuffer,
            texture,
        };
        if error != 0 {
            return Err(anyhow!("CGLTexImageIOSurface2D failed: {error}"));
        }
        gl.bind_framebuffer(gl::FRAMEBUFFER, framebuffer);
        gl.framebuffer_texture_2d(
            gl::FRAMEBUFFER,
            gl::COLOR_ATTACHMENT0,
            TEXTURE_RECTANGLE,
            texture,
            0,
        );
        let status = gl.check_frame_buffer_status(gl::FRAMEBUFFER);
        if status != gl::FRAMEBUFFER_COMPLETE {
            return Err(anyhow!(
                "the IOSurface framebuffer is incomplete: {status:#x}"
            ));
        }
        Ok(shared)
    }
}

impl Drop for SharedSurface {
    fn drop(&mut self) {
        self.gl.delete_framebuffers(&[self.framebuffer]);
        self.gl.delete_textures(&[self.texture]);
    }
}

/// Renders a webview into a framebuffer of its own, as Servo's `OffscreenRenderingContext` does,
/// and copies finished frames into shared IOSurfaces.
struct SurfaceRenderingContext {
    parent: Rc<WindowRenderingContext>,
    size: Cell<PhysicalSize<u32>>,
    target: RefCell<RenderTarget>,
    surfaces: RefCell<Vec<SharedSurface>>,
    next_surface: Cell<usize>,
}

impl SurfaceRenderingContext {
    fn new(parent: Rc<WindowRenderingContext>, size: PhysicalSize<u32>) -> Self {
        let target = RenderTarget::new(parent.gleam_gl_api(), size);
        Self {
            parent,
            size: Cell::new(size),
            target: RefCell::new(target),
            surfaces: RefCell::new(Vec::new()),
            next_surface: Cell::new(0),
        }
    }

    /// Copies the last rendered frame into the next surface and returns that surface's ID.
    fn publish(&self) -> Result<u32> {
        let gl = self.parent.gleam_gl_api();
        let size = self.size.get();
        let mut surfaces = self.surfaces.borrow_mut();
        if surfaces.is_empty() {
            for _ in 0..SURFACE_COUNT {
                surfaces.push(SharedSurface::new(gl.clone(), size)?);
            }
        }
        let index = self.next_surface.get() % surfaces.len();
        self.next_surface.set(index + 1);
        let surface = surfaces.get(index).context("no surface")?;

        let (width, height) = (size.width as gl::GLint, size.height as gl::GLint);
        let source = self.target.borrow().framebuffer;
        gl.bind_framebuffer(gl::READ_FRAMEBUFFER, source);
        gl.bind_framebuffer(gl::DRAW_FRAMEBUFFER, surface.framebuffer);
        // Flips the frame: IOSurface rows start at the top.
        gl.blit_framebuffer(
            0,
            0,
            width,
            height,
            0,
            height,
            width,
            0,
            gl::COLOR_BUFFER_BIT,
            gl::NEAREST,
        );
        gl.bind_framebuffer(gl::FRAMEBUFFER, source);
        // Cheetah draws the surface as soon as it hears of it, from another process.
        gl.finish();
        Ok(surface.surface.id())
    }

    fn release_surfaces(&self) {
        self.surfaces.borrow_mut().clear();
    }
}

impl RenderingContext for SurfaceRenderingContext {
    fn prepare_for_rendering(&self) {
        let target = self.target.borrow();
        target
            .gl
            .bind_framebuffer(gl::FRAMEBUFFER, target.framebuffer);
    }

    fn read_to_image(&self, source_rectangle: DeviceIntRect) -> Option<RgbaImage> {
        let target = self.target.borrow();
        let gl = &target.gl;
        gl.bind_framebuffer(gl::FRAMEBUFFER, target.framebuffer);
        let mut pixels = gl.read_pixels(
            source_rectangle.min.x,
            source_rectangle.min.y,
            source_rectangle.width(),
            source_rectangle.height(),
            gl::RGBA,
            gl::UNSIGNED_BYTE,
        );
        let source_rectangle = source_rectangle.to_usize();
        let stride = source_rectangle.width() * 4;
        let height = source_rectangle.height();
        for y in 0..height / 2 {
            let (top, bottom) = pixels.split_at_mut((height - y - 1) * stride);
            top[y * stride..(y + 1) * stride].swap_with_slice(&mut bottom[..stride]);
        }
        RgbaImage::from_raw(
            source_rectangle.width() as u32,
            source_rectangle.height() as u32,
            pixels,
        )
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if self.size.get() == size {
            return;
        }
        self.size.set(size);
        self.release_surfaces();
        *self.target.borrow_mut() = RenderTarget::new(self.parent.gleam_gl_api(), size);
    }

    fn present(&self) {}

    fn make_current(&self) -> Result<(), surfman::Error> {
        self.parent.make_current()
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.parent.gleam_gl_api()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.parent.glow_gl_api()
    }

    fn create_texture(
        &self,
        surface: Surface,
    ) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        self.parent.create_texture(surface)
    }

    fn destroy_texture(&self, surface_texture: SurfaceTexture) -> Option<Surface> {
        self.parent.destroy_texture(surface_texture)
    }

    fn connection(&self) -> Option<Connection> {
        self.parent.connection()
    }
}

struct Delegate {
    tab: u64,
    needs_paint: Cell<bool>,
}

impl WebViewDelegate for Delegate {
    fn notify_new_frame_ready(&self, _: WebView) {
        self.needs_paint.set(true);
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        send(
            self.tab,
            &Event::Title {
                title: title.unwrap_or_default(),
            },
        );
    }

    fn notify_url_changed(&self, webview: WebView, url: Url) {
        send(self.tab, &Event::Url { url: url.into() });
        send_history(self.tab, &webview);
    }

    fn notify_load_status_changed(&self, _: WebView, status: LoadStatus) {
        send(
            self.tab,
            &Event::Loading {
                loading: status != LoadStatus::Complete,
            },
        );
    }

    fn notify_history_changed(&self, webview: WebView, _: Vec<Url>, _: usize) {
        send_history(self.tab, &webview);
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        send(self.tab, &Event::Crashed { reason });
    }
}

fn send_history(tab: u64, webview: &WebView) {
    send(
        tab,
        &Event::History {
            can_go_back: webview.can_go_back(),
            can_go_forward: webview.can_go_forward(),
        },
    );
}

struct Tab {
    webview: WebView,
    context: Rc<SurfaceRenderingContext>,
    delegate: Rc<Delegate>,
    scale: f32,
    visible: bool,
}

impl Tab {
    fn handle(&mut self, command: Command) {
        let scale = self.scale;
        let point = |x: f32, y: f32| WebViewPoint::Device(DevicePoint::new(x * scale, y * scale));
        match command {
            Command::Create | Command::Close | Command::Quit => {}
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
                self.scale = scale;
                // This resizes the rendering context too.
                self.webview.resize(size);
                self.webview.set_hidpi_scale_factor(Scale::new(scale));
            }
            Command::Visible { visible } => {
                self.visible = visible;
                if visible {
                    self.webview.show();
                    self.delegate.needs_paint.set(true);
                } else {
                    self.webview.hide();
                    self.context.release_surfaces();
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
                let scale = f64::from(scale);
                self.webview
                    .notify_input_event(InputEvent::Wheel(WheelEvent::new(
                        // Servo's wheel deltas are positive upwards, as GPUI's are, and Servo
                        // scrolls by their inverse.
                        WheelDelta {
                            x: dx * scale,
                            y: dy * scale,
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
        }
    }

    fn needs_paint(&self) -> bool {
        self.visible && self.delegate.needs_paint.get()
    }

    fn paint_if_needed(&self, tab: u64) {
        if !self.visible || !self.delegate.needs_paint.replace(false) {
            return;
        }
        self.webview.paint();
        let size = self.context.size();
        match self.context.publish() {
            Ok(surface) => send(
                tab,
                &Event::Frame {
                    surface,
                    width: size.width,
                    height: size.height,
                },
            ),
            Err(error) => log::error!("could not share a frame: {error:#}"),
        }
    }
}

struct Running {
    // Keeps the OpenGL context's window alive.
    _window: Window,
    servo: Servo,
    window_context: Rc<WindowRenderingContext>,
    tabs: HashMap<u64, Tab>,
    last_paint: Instant,
}

impl Running {
    fn start(event_loop: &ActiveEventLoop, waker: Waker) -> Result<Self> {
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

        let servo = ServoBuilder::default()
            .preferences(preferences())
            .event_loop_waker(Box::new(waker))
            .build();
        servo.setup_logging();

        Ok(Self {
            _window: window,
            servo,
            window_context,
            tabs: HashMap::new(),
            last_paint: Instant::now(),
        })
    }

    fn handle(&mut self, incoming: Incoming, event_loop: &ActiveEventLoop) {
        let tab = incoming.tab;
        match incoming.command {
            Command::Quit => event_loop.exit(),
            Command::Create => {
                let context = Rc::new(SurfaceRenderingContext::new(
                    self.window_context.clone(),
                    PhysicalSize::new(800, 600),
                ));
                let delegate = Rc::new(Delegate {
                    tab,
                    needs_paint: Cell::new(false),
                });
                let webview = WebViewBuilder::new(&self.servo, context.clone())
                    .delegate(delegate.clone())
                    .build();
                webview.hide();
                self.tabs.insert(
                    tab,
                    Tab {
                        webview,
                        context,
                        delegate,
                        scale: 1.,
                        visible: false,
                    },
                );
            }
            Command::Close => {
                self.tabs.remove(&tab);
            }
            command => match self.tabs.get_mut(&tab) {
                Some(state) => state.handle(command),
                None => log::error!("no tab {tab} for {command:?}"),
            },
        }
    }

    fn paint(&mut self, event_loop: &ActiveEventLoop) {
        if !self.tabs.values().any(Tab::needs_paint) {
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let due = self.last_paint + FRAME_INTERVAL;
        if Instant::now() < due {
            event_loop.set_control_flow(ControlFlow::WaitUntil(due));
            return;
        }
        for (tab, state) in &self.tabs {
            state.paint_if_needed(*tab);
        }
        self.last_paint = Instant::now();
        event_loop.set_control_flow(ControlFlow::Wait);
    }
}

/// Fewer worker threads than Servo's defaults: the pages share one Servo, which runs inside an
/// editor rather than a browser that has the machine to itself.
fn preferences() -> Preferences {
    Preferences {
        layout_threads: 2,
        thread_pool_workers_max: 2,
        thread_pool_async_runtime_workers_max: 2,
        thread_pool_fallback_workers: 2,
        thread_pool_canvas_workers: 1,
        thread_pool_webrender_workers_max: 2,
        ..Preferences::default()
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

enum App {
    Starting {
        waker: Waker,
        /// Commands that arrived before Servo was ready, such as the first tab's.
        pending: Vec<Incoming>,
    },
    Running(Box<Running>),
    Failed,
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Self::Starting { waker, pending } = self else {
            return;
        };
        let pending = std::mem::take(pending);
        match Running::start(event_loop, waker.clone()) {
            Ok(mut running) => {
                for incoming in pending {
                    running.handle(incoming, event_loop);
                }
                *self = Self::Running(Box::new(running));
                send(0, &Event::Ready);
            }
            Err(error) => {
                send(
                    0,
                    &Event::Crashed {
                        reason: format!("{error:#}"),
                    },
                );
                *self = Self::Failed;
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        if let Self::Starting { pending, .. } = self {
            match event {
                UserEvent::Command(incoming) => pending.push(incoming),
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
            UserEvent::Command(incoming) => running.handle(incoming, event_loop),
            UserEvent::StdinClosed => {
                event_loop.exit();
                return;
            }
        }
        running.servo.spin_event_loop();
        running.paint(event_loop);
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if let (Self::Running(running), StartCause::ResumeTimeReached { .. }) = (self, cause) {
            running.paint(event_loop);
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

fn main() -> Result<()> {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow!("could not install the TLS crypto provider"))?;

    let event_loop = EventLoop::<UserEvent>::with_user_event()
        // No Dock icon or menu bar: the pages are shown inside Cheetah.
        .with_activation_policy(ActivationPolicy::Prohibited)
        .with_default_menu(false)
        .build()?;
    let proxy = event_loop.create_proxy();

    std::thread::spawn({
        let proxy = proxy.clone();
        move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Incoming>(&line) {
                    Ok(incoming) => {
                        if proxy.send_event(UserEvent::Command(incoming)).is_err() {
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
        let incoming: Incoming = serde_json::from_str(
            r#"{"tab":3,"type":"resize","width":800,"height":600,"scale":2.0}"#,
        )
        .unwrap();
        assert_eq!(incoming.tab, 3);
        assert!(matches!(
            incoming.command,
            Command::Resize { width: 800, .. }
        ));
        let quit: Incoming = serde_json::from_str(r#"{"type":"quit"}"#).unwrap();
        assert!(matches!(quit.command, Command::Quit));
    }

    #[test]
    fn test_events_name_their_tab() {
        let line = serde_json::to_string(&Outgoing {
            tab: 2,
            event: &Event::Frame {
                surface: 7,
                width: 10,
                height: 20,
            },
        })
        .unwrap();
        assert_eq!(
            line,
            r#"{"tab":2,"type":"frame","surface":7,"width":10,"height":20}"#
        );
    }
}
