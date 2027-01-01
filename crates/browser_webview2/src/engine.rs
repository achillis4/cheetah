use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use anyhow::{Context as _, Result, anyhow};
use browser::{
    BrowserEngine, BrowserEvent, BrowserInput, EngineChannels, PageStorage, ScriptResult,
    ScriptWorld,
};
use futures::channel::{mpsc, oneshot};
use gpui::{
    Bounds, CursorStyle, DevicePixels, MouseButton, NativeViewVisual, Pixels, Point, Window, point,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, ContentLoadingEventHandler,
    CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, CursorChangedEventHandler,
    DocumentTitleChangedEventHandler, ExecuteScriptCompletedHandler, FocusChangedEventHandler,
    HistoryChangedEventHandler, Microsoft::Web::WebView2::Win32::*,
    NavigationCompletedEventHandler, NavigationStartingEventHandler, ProcessFailedEventHandler,
    SourceChangedEventHandler, take_pwstr,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_MENU},
        WindowsAndMessaging::{PostMessageW, WM_KEYDOWN, WM_SYSKEYDOWN},
    },
};
use windows_core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR};

type EnvironmentResult = std::result::Result<ICoreWebView2Environment, String>;
type EnvironmentWaiter = Box<dyn FnOnce(EnvironmentResult)>;

/// The WebView2 environment all tabs share, created with the first tab. It owns the browser
/// process and the profile folder.
#[derive(Clone, Default)]
pub(crate) struct SharedEnvironment(Rc<RefCell<EnvironmentState>>);

#[derive(Default)]
enum EnvironmentState {
    #[default]
    NotStarted,
    Pending(Vec<EnvironmentWaiter>),
    Ready(ICoreWebView2Environment),
    Failed(String),
}

impl SharedEnvironment {
    /// Calls `waiter` with the environment once it exists, on the main thread.
    fn with(&self, waiter: EnvironmentWaiter) {
        let mut state = self.0.borrow_mut();
        match &mut *state {
            EnvironmentState::Ready(environment) => {
                let environment = environment.clone();
                drop(state);
                waiter(Ok(environment));
            }
            EnvironmentState::Failed(error) => {
                let error = error.clone();
                drop(state);
                waiter(Err(error));
            }
            EnvironmentState::Pending(waiters) => waiters.push(waiter),
            EnvironmentState::NotStarted => {
                *state = EnvironmentState::Pending(vec![waiter]);
                drop(state);
                if let Err(error) = self.start() {
                    self.finish(Err(describe_environment_error(&error)));
                }
            }
        }
    }

    fn start(&self) -> windows_core::Result<()> {
        let folder = HSTRING::from(paths::data_dir().join("webview2").as_os_str());
        let this = self.clone();
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, environment| {
                let environment = result.and_then(|()| {
                    environment.ok_or_else(|| {
                        windows_core::Error::from(windows::Win32::Foundation::E_POINTER)
                    })
                });
                this.finish(environment.map_err(|error| describe_environment_error(&error)));
                Ok(())
            },
        ));
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                PCWSTR(folder.as_ptr()),
                None::<&ICoreWebView2EnvironmentOptions>,
                &handler,
            )
        }
    }

    fn finish(&self, result: EnvironmentResult) {
        let previous = std::mem::replace(
            &mut *self.0.borrow_mut(),
            match &result {
                Ok(environment) => EnvironmentState::Ready(environment.clone()),
                Err(error) => EnvironmentState::Failed(error.clone()),
            },
        );
        if let EnvironmentState::Pending(waiters) = previous {
            for waiter in waiters {
                waiter(result.clone());
            }
        }
    }
}

fn describe_environment_error(error: &windows_core::Error) -> String {
    // What CreateCoreWebView2EnvironmentWithOptions returns when no runtime is installed.
    if error.code() == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND.to_hresult() {
        "The WebView2 Runtime isn't installed. Install it from Microsoft to open web pages."
            .to_string()
    } else {
        format!("WebView2 couldn't start: {error}")
    }
}

/// One page in a WebView2 composition controller.
pub(crate) struct WebView2Engine {
    page: Rc<RefCell<Page>>,
}

struct Page {
    events: mpsc::UnboundedSender<BrowserEvent>,
    window: HWND,
    visual: Box<dyn NativeViewVisual>,
    /// Set once WebView2 has created the controller, which it does asynchronously.
    controller: Option<Controller>,
    running: bool,
    /// The content area in device pixels from the window's top left.
    bounds: Option<Bounds<DevicePixels>>,
    scale_factor: f32,
    visible: bool,
    /// What to do once the controller exists.
    pending_url: Option<String>,
    pending_focus: bool,
    pressed_buttons: COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS,
}

#[derive(Clone)]
struct Controller {
    composition: ICoreWebView2CompositionController,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl WebView2Engine {
    pub(crate) fn new(
        channels: EngineChannels,
        environment: &SharedEnvironment,
        storage: &PageStorage,
        window: &mut Window,
    ) -> Result<Self> {
        let profile = Profile::for_storage(storage);
        let hwnd = window_handle(window)?;
        let visual = window.create_native_view_visual()?;
        let page = Rc::new(RefCell::new(Page {
            events: channels.events,
            window: hwnd,
            visual,
            controller: None,
            running: true,
            bounds: None,
            scale_factor: window.scale_factor(),
            visible: true,
            pending_url: None,
            pending_focus: false,
            pressed_buttons: COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
        }));
        let weak_page = Rc::downgrade(&page);
        environment.with(Box::new(move |environment| {
            let result = environment
                .map_err(|error| anyhow!(error))
                .and_then(|environment| {
                    create_controller(&environment, hwnd, profile.as_ref(), weak_page.clone())
                });
            if let Err(error) = result {
                fail(&weak_page, error);
            }
        }));
        Ok(Self { page })
    }

    fn controller(&self) -> Option<Controller> {
        self.page.borrow().controller.clone()
    }

    fn with_webview(&self, action: impl FnOnce(&ICoreWebView2) -> windows_core::Result<()>) {
        if let Some(controller) = self.controller() {
            if let Err(error) = action(&controller.webview) {
                log::error!("WebView2: {error}");
            }
        }
    }

    fn send_mouse(&self, kind: COREWEBVIEW2_MOUSE_EVENT_KIND, data: u32, position: Point<Pixels>) {
        let (controller, scale_factor, buttons) = {
            let page = self.page.borrow();
            (
                page.controller.clone(),
                page.scale_factor,
                page.pressed_buttons,
            )
        };
        let Some(controller) = controller else {
            return;
        };
        let point = POINT {
            x: (position.x.as_f32() * scale_factor).round() as i32,
            y: (position.y.as_f32() * scale_factor).round() as i32,
        };
        if let Err(error) = unsafe {
            controller
                .composition
                .SendMouseInput(kind, buttons, data, point)
        } {
            log::error!("WebView2 mouse input: {error}");
        }
    }
}

impl Drop for WebView2Engine {
    fn drop(&mut self) {
        if let Some(controller) = self.page.borrow_mut().controller.take() {
            unsafe { controller.controller.Close() }.log_webview2_error("closing a page");
        }
    }
}

fn window_handle(window: &Window) -> Result<HWND> {
    let handle = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow!("the window has no handle: {error:?}"))?;
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        anyhow::bail!("the window isn't a Win32 window");
    };
    Ok(HWND(handle.hwnd.get() as *mut _))
}

fn fail(page: &Weak<RefCell<Page>>, error: anyhow::Error) {
    let Some(page) = page.upgrade() else {
        return;
    };
    let mut page = page.borrow_mut();
    page.running = false;
    page.events
        .unbounded_send(BrowserEvent::Crashed(format!("{error:#}")))
        .ok();
}

/// A WebView2 profile: its own cookies, caches and site data.
struct Profile {
    name: String,
    in_private: bool,
}

impl Profile {
    /// `None` for the default profile, which shared storage uses.
    fn for_storage(storage: &PageStorage) -> Option<Self> {
        match storage {
            PageStorage::Shared => None,
            PageStorage::Named(name) => Some(Self {
                name: profile_name(name),
                in_private: false,
            }),
            // InPrivate profiles of the same name share their data until Cheetah quits.
            PageStorage::Ephemeral(partition) => Some(Self {
                name: profile_name(partition),
                in_private: true,
            }),
        }
    }
}

/// WebView2 takes profile names of up to 64 letters, digits and a few symbols, and folds case.
fn profile_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

fn create_controller(
    environment: &ICoreWebView2Environment,
    window: HWND,
    profile: Option<&Profile>,
    page: Weak<RefCell<Page>>,
) -> Result<()> {
    let too_old = "this WebView2 Runtime is too old to host pages in a composition visual";
    let environment3: ICoreWebView2Environment3 = environment.cast().context(too_old)?;
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
        move |result, composition| {
            let attached = result
                .map_err(anyhow::Error::from)
                .and_then(|()| composition.context("WebView2 created no controller"))
                .and_then(|composition| attach(&page, composition));
            if let Err(error) = attached {
                fail(&page, error);
            }
            Ok(())
        },
    ));
    match profile {
        None => unsafe { environment3.CreateCoreWebView2CompositionController(window, &handler) }?,
        Some(profile) => {
            let environment10: ICoreWebView2Environment10 = environment
                .cast()
                .context("this WebView2 Runtime is too old to keep storage apart")?;
            let name = HSTRING::from(profile.name.as_str());
            unsafe {
                let options = environment10.CreateCoreWebView2ControllerOptions()?;
                options.SetProfileName(PCWSTR(name.as_ptr()))?;
                options.SetIsInPrivateModeEnabled(profile.in_private)?;
                environment10.CreateCoreWebView2CompositionControllerWithOptions(
                    window, &options, &handler,
                )?;
            }
        }
    }
    Ok(())
}

/// Puts a new controller in the page's visual and applies what was asked before it existed.
fn attach(
    page: &Weak<RefCell<Page>>,
    composition: ICoreWebView2CompositionController,
) -> Result<()> {
    let controller: ICoreWebView2Controller = composition.cast()?;
    let Some(page_rc) = page.upgrade() else {
        unsafe { controller.Close() }?;
        return Ok(());
    };
    let webview = unsafe { controller.CoreWebView2() }?;
    let controller = Controller {
        composition,
        controller,
        webview,
    };
    let (visual, events) = {
        let page = page_rc.borrow();
        (page.visual.visual(), page.events.clone())
    };
    unsafe { controller.composition.SetRootVisualTarget(&visual) }?;
    page_rc.borrow().visual.commit()?;
    add_event_handlers(&controller, page, events)?;

    let (bounds, visible, url, focus) = {
        let mut page = page_rc.borrow_mut();
        page.controller = Some(controller.clone());
        (
            page.bounds,
            page.visible,
            page.pending_url.take(),
            std::mem::take(&mut page.pending_focus),
        )
    };
    unsafe {
        if let Some(bounds) = bounds {
            controller.controller.SetBounds(rect(bounds))?;
        }
        controller.controller.SetIsVisible(visible)?;
        if let Some(url) = url {
            let url = HSTRING::from(url);
            controller.webview.Navigate(PCWSTR(url.as_ptr()))?;
        }
        if focus {
            controller
                .controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)?;
        }
    }
    Ok(())
}

fn add_event_handlers(
    controller: &Controller,
    page: &Weak<RefCell<Page>>,
    events: mpsc::UnboundedSender<BrowserEvent>,
) -> Result<()> {
    let webview = &controller.webview;
    let mut token = 0i64;
    unsafe {
        webview.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new({
                let events = events.clone();
                move |_, _| {
                    events
                        .unbounded_send(BrowserEvent::LoadingChanged(true))
                        .ok();
                    events.unbounded_send(BrowserEvent::LoadProgress(0.1)).ok();
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_ContentLoading(
            &ContentLoadingEventHandler::create(Box::new({
                let events = events.clone();
                move |_, _| {
                    events.unbounded_send(BrowserEvent::LoadProgress(0.5)).ok();
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new({
                let events = events.clone();
                move |webview, arguments| {
                    if let (Some(webview), Some(arguments)) = (webview, arguments) {
                        let mut success = BOOL::default();
                        arguments.IsSuccess(&mut success)?;
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        arguments.WebErrorStatus(&mut status)?;
                        if !success.as_bool()
                            && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                        {
                            events
                                .unbounded_send(BrowserEvent::LoadFailed {
                                    url: read_string(|value| webview.Source(value))?,
                                    description: describe_web_error(status),
                                })
                                .ok();
                        }
                    }
                    events.unbounded_send(BrowserEvent::LoadProgress(1.0)).ok();
                    events
                        .unbounded_send(BrowserEvent::LoadingChanged(false))
                        .ok();
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new({
                let events = events.clone();
                move |webview, _| {
                    if let Some(webview) = webview {
                        let url = read_string(|value| webview.Source(value))?;
                        events.unbounded_send(BrowserEvent::UrlChanged(url)).ok();
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new({
                let events = events.clone();
                move |webview, _| {
                    if let Some(webview) = webview {
                        let mut can_go_back = BOOL::default();
                        let mut can_go_forward = BOOL::default();
                        webview.CanGoBack(&mut can_go_back)?;
                        webview.CanGoForward(&mut can_go_forward)?;
                        events
                            .unbounded_send(BrowserEvent::NavigationChanged {
                                can_go_back: can_go_back.as_bool(),
                                can_go_forward: can_go_forward.as_bool(),
                            })
                            .ok();
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_DocumentTitleChanged(
            &DocumentTitleChangedEventHandler::create(Box::new({
                let events = events.clone();
                move |webview, _| {
                    if let Some(webview) = webview {
                        let title = read_string(|value| webview.DocumentTitle(value))?;
                        events
                            .unbounded_send(BrowserEvent::TitleChanged(title))
                            .ok();
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        webview.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new({
                let page = page.clone();
                move |_, arguments| {
                    let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                    if let Some(arguments) = arguments {
                        arguments.ProcessFailedKind(&mut kind)?;
                    }
                    // Other processes, such as the GPU's, restart on their own.
                    if kind == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                        || kind == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE
                    {
                        fail(&page, anyhow!("The page's WebView2 process stopped."));
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
        controller.controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new({
                let page = page.clone();
                move |_, arguments| {
                    let Some(arguments) = arguments else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    arguments.KeyEventKind(&mut kind)?;
                    let message = match kind {
                        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN => WM_KEYDOWN,
                        COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN => WM_SYSKEYDOWN,
                        _ => return Ok(()),
                    };
                    let mut key = 0u32;
                    arguments.VirtualKey(&mut key)?;
                    let control = GetKeyState(VK_CONTROL.0.into()) < 0;
                    let alt = GetKeyState(VK_MENU.0.into()) < 0;
                    if !goes_to_app(key, control, alt) {
                        return Ok(());
                    }
                    let Some(window) = page.upgrade().map(|page| page.borrow().window) else {
                        return Ok(());
                    };
                    let mut lparam = 0i32;
                    arguments.KeyEventLParam(&mut lparam)?;
                    arguments.SetHandled(true)?;
                    PostMessageW(
                        Some(window),
                        message,
                        WPARAM(key as usize),
                        LPARAM(lparam as isize),
                    )?;
                    Ok(())
                }
            })),
            &mut token,
        )?;
        controller.controller.add_GotFocus(
            &FocusChangedEventHandler::create(Box::new({
                let events = events.clone();
                move |_, _| {
                    events.unbounded_send(BrowserEvent::PageFocused).ok();
                    Ok(())
                }
            })),
            &mut token,
        )?;
        controller.composition.add_CursorChanged(
            &CursorChangedEventHandler::create(Box::new({
                move |composition, _| {
                    if let Some(composition) = composition {
                        let mut cursor = 0u32;
                        composition.SystemCursorId(&mut cursor)?;
                        events
                            .unbounded_send(BrowserEvent::CursorChanged(cursor_style(cursor)))
                            .ok();
                    }
                    Ok(())
                }
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Whether a key pressed in the page is one of Cheetah's shortcuts rather than the page's: keys
/// with Control or Alt and function keys, except the editing keys pages handle themselves.
fn goes_to_app(key: u32, control: bool, alt: bool) -> bool {
    const BACKSPACE: u32 = 0x08;
    const SHIFT: u32 = 0x10;
    const CONTROL: u32 = 0x11;
    const ALT: u32 = 0x12;
    const PAGE_UP: u32 = 0x21;
    const DOWN: u32 = 0x28;
    const INSERT: u32 = 0x2D;
    const DELETE: u32 = 0x2E;
    const F1: u32 = 0x70;
    const F24: u32 = 0x87;
    if matches!(key, SHIFT | CONTROL | ALT) {
        return false;
    }
    if (F1..=F24).contains(&key) {
        return true;
    }
    // AltGr, which types characters such as `@` on many layouts, comes as Control and Alt.
    if control == alt {
        return false;
    }
    let editing = control
        && (matches!(char::from_u32(key), Some('A' | 'C' | 'V' | 'X' | 'Y' | 'Z'))
            || matches!(key, BACKSPACE | INSERT | DELETE | PAGE_UP..=DOWN));
    !editing
}

fn read_string(
    read: impl FnOnce(*mut PWSTR) -> windows_core::Result<()>,
) -> windows_core::Result<String> {
    let mut value = PWSTR::null();
    read(&mut value)?;
    Ok(take_pwstr(value))
}

fn rect(bounds: Bounds<DevicePixels>) -> RECT {
    RECT {
        left: bounds.origin.x.0,
        top: bounds.origin.y.0,
        right: bounds.origin.x.0 + bounds.size.width.0,
        bottom: bounds.origin.y.0 + bounds.size.height.0,
    }
}

/// The GPUI cursor for a Win32 system cursor (`IDC_*`).
fn cursor_style(cursor: u32) -> CursorStyle {
    match cursor {
        32513 => CursorStyle::IBeam,
        32515 => CursorStyle::Crosshair,
        32642 => CursorStyle::ResizeUpLeftDownRight,
        32643 => CursorStyle::ResizeUpRightDownLeft,
        32644 => CursorStyle::ResizeLeftRight,
        32645 => CursorStyle::ResizeUpDown,
        32646 => CursorStyle::ClosedHand,
        32648 => CursorStyle::OperationNotAllowed,
        32649 => CursorStyle::PointingHand,
        _ => CursorStyle::Arrow,
    }
}

fn describe_web_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> String {
    match status {
        COREWEBVIEW2_WEB_ERROR_STATUS_HOST_NAME_NOT_RESOLVED => {
            "The server's address couldn't be found.".into()
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_CANNOT_CONNECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_SERVER_UNREACHABLE => {
            "The server couldn't be reached.".into()
        }
        COREWEBVIEW2_WEB_ERROR_STATUS_TIMEOUT => "The server took too long to answer.".into(),
        COREWEBVIEW2_WEB_ERROR_STATUS_DISCONNECTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_RESET => "The connection was lost.".into(),
        COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_COMMON_NAME_IS_INCORRECT
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_EXPIRED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CLIENT_CERTIFICATE_CONTAINS_ERRORS
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_REVOKED
        | COREWEBVIEW2_WEB_ERROR_STATUS_CERTIFICATE_IS_INVALID => {
            "The server's certificate isn't valid.".into()
        }
        _ => format!("The page couldn't be loaded (WebView2 error {}).", status.0),
    }
}

trait LogWebView2Error {
    fn log_webview2_error(self, doing: &str);
}

impl LogWebView2Error for windows_core::Result<()> {
    fn log_webview2_error(self, doing: &str) {
        if let Err(error) = self {
            log::error!("WebView2, {doing}: {error}");
        }
    }
}

impl BrowserEngine for WebView2Engine {
    fn is_running(&self) -> bool {
        self.page.borrow().running
    }

    fn navigate(&mut self, url: &str) {
        if self.controller().is_none() {
            self.page.borrow_mut().pending_url = Some(url.to_string());
            return;
        }
        let url = HSTRING::from(url);
        self.with_webview(|webview| unsafe { webview.Navigate(PCWSTR(url.as_ptr())) });
    }

    fn go_back(&mut self) {
        self.with_webview(|webview| unsafe { webview.GoBack() });
    }

    fn go_forward(&mut self) {
        self.with_webview(|webview| unsafe { webview.GoForward() });
    }

    fn reload(&mut self) {
        self.with_webview(|webview| unsafe { webview.Reload() });
    }

    fn stop(&mut self) {
        self.with_webview(|webview| unsafe { webview.Stop() });
    }

    fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &mut Window) {
        let scale_factor = window.scale_factor();
        let device_bounds = Bounds {
            origin: point(
                DevicePixels((bounds.origin.x.as_f32() * scale_factor).round() as i32),
                DevicePixels((bounds.origin.y.as_f32() * scale_factor).round() as i32),
            ),
            size: gpui::size(
                DevicePixels((bounds.size.width.as_f32() * scale_factor).round() as i32),
                DevicePixels((bounds.size.height.as_f32() * scale_factor).round() as i32),
            ),
        };
        let controller = {
            let mut page = self.page.borrow_mut();
            if page.bounds == Some(device_bounds) && page.scale_factor == scale_factor {
                return;
            }
            page.bounds = Some(device_bounds);
            page.scale_factor = scale_factor;
            if let Err(error) = page.visual.set_origin(device_bounds.origin) {
                log::error!("WebView2, placing a page: {error:#}");
            }
            page.controller.clone()
        };
        if let Some(controller) = controller {
            unsafe { controller.controller.SetBounds(rect(device_bounds)) }
                .log_webview2_error("resizing a page");
        }
    }

    fn set_visible(&mut self, visible: bool) {
        let controller = {
            let mut page = self.page.borrow_mut();
            page.visible = visible;
            page.controller.clone()
        };
        if let Some(controller) = controller {
            unsafe { controller.controller.SetIsVisible(visible) }
                .log_webview2_error("showing or hiding a page");
        }
    }

    fn shows_native_view(&self) -> bool {
        true
    }

    fn focus(&mut self, _window: &mut Window) {
        let Some(controller) = self.controller() else {
            self.page.borrow_mut().pending_focus = true;
            return;
        };
        unsafe {
            controller
                .controller
                .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
        }
        .log_webview2_error("focusing a page");
    }

    fn blur(&mut self) {
        let window = {
            let mut page = self.page.borrow_mut();
            page.pending_focus = false;
            page.window
        };
        // Keyboard focus goes back to GPUI's window, out of WebView2's own.
        if let Err(error) = unsafe { SetFocus(Some(window)) } {
            log::error!("WebView2, giving the keyboard back: {error}");
        }
    }

    fn handle_input(&mut self, input: BrowserInput) {
        match input {
            BrowserInput::MouseDown {
                position,
                button,
                click_count,
            } => {
                let Some((down, double_click, held)) = button_events(button) else {
                    return;
                };
                let kind = if click_count >= 2 { double_click } else { down };
                self.send_mouse(kind, 0, position);
                self.page.borrow_mut().pressed_buttons |= held;
            }
            BrowserInput::MouseUp { position, button } => {
                let Some((_, _, held)) = button_events(button) else {
                    return;
                };
                self.page.borrow_mut().pressed_buttons &= !held;
                let kind = match button {
                    MouseButton::Left => COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP,
                    MouseButton::Right => COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_UP,
                    _ => COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_UP,
                };
                self.send_mouse(kind, 0, position);
            }
            BrowserInput::MouseMove { position } => {
                self.send_mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE, 0, position);
            }
            BrowserInput::Scroll { position, delta } => {
                // A wheel notch is 120, which Chromium scrolls by about 100 pixels.
                let wheel = |pixels: f32| (pixels * 1.2).round() as i32 as u32;
                if delta.y.as_f32() != 0.0 {
                    self.send_mouse(
                        COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL,
                        wheel(delta.y.as_f32()),
                        position,
                    );
                }
                if delta.x.as_f32() != 0.0 {
                    self.send_mouse(
                        COREWEBVIEW2_MOUSE_EVENT_KIND_HORIZONTAL_WHEEL,
                        wheel(-delta.x.as_f32()),
                        position,
                    );
                }
            }
            // Keys reach the page through WebView2's own window once it has the focus.
            BrowserInput::KeyDown { .. } | BrowserInput::KeyUp { .. } => {}
        }
    }

    fn evaluate(&mut self, script: &str, _world: ScriptWorld) -> ScriptResult {
        let (done, result) = oneshot::channel();
        let Some(controller) = self.controller() else {
            done.send(Err(anyhow!("the page hasn't started yet"))).ok();
            return result;
        };
        // WebView2 has no isolated world, so every script runs among the page's own.
        let script = HSTRING::from(script);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |status, json| {
            let value = status
                .map_err(anyhow::Error::from)
                .and_then(|()| serde_json::from_str(&json).map_err(anyhow::Error::from));
            done.send(value).ok();
            Ok(())
        }));
        unsafe {
            controller
                .webview
                .ExecuteScript(PCWSTR(script.as_ptr()), &handler)
        }
        .log_webview2_error("running a script");
        result
    }
}

/// The down and double-click event kinds of a button, and its flag while held.
fn button_events(
    button: MouseButton,
) -> Option<(
    COREWEBVIEW2_MOUSE_EVENT_KIND,
    COREWEBVIEW2_MOUSE_EVENT_KIND,
    COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS,
)> {
    match button {
        MouseButton::Left => Some((
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN,
            COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOUBLE_CLICK,
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_LEFT_BUTTON,
        )),
        MouseButton::Right => Some((
            COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOWN,
            COREWEBVIEW2_MOUSE_EVENT_KIND_RIGHT_BUTTON_DOUBLE_CLICK,
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_RIGHT_BUTTON,
        )),
        MouseButton::Middle => Some((
            COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOWN,
            COREWEBVIEW2_MOUSE_EVENT_KIND_MIDDLE_BUTTON_DOUBLE_CLICK,
            COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_MIDDLE_BUTTON,
        )),
        MouseButton::Navigate(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_maps_to_profiles() {
        assert!(Profile::for_storage(&PageStorage::Shared).is_none());

        let named = Profile::for_storage(&PageStorage::Named("Workspace 42/ä".into())).unwrap();
        assert_eq!(named.name, "workspace_42__");
        assert!(!named.in_private);

        let private = Profile::for_storage(&PageStorage::Ephemeral("agent-1".into())).unwrap();
        assert_eq!(private.name, "agent-1");
        assert!(private.in_private);

        assert_eq!(profile_name(&"x".repeat(100)).len(), 64);
    }

    #[test]
    fn test_shortcuts_go_to_the_app_and_editing_keys_to_the_page() {
        let key = |character: char| character as u32;
        assert!(goes_to_app(key('L'), true, false));
        assert!(goes_to_app(key('W'), true, false));
        assert!(goes_to_app(key('P'), true, false));
        assert!(goes_to_app(0x74, false, false), "F5");
        assert!(goes_to_app(0x25, false, true), "Alt-Left");

        assert!(!goes_to_app(key('C'), true, false));
        assert!(!goes_to_app(key('V'), true, false));
        assert!(!goes_to_app(key('A'), true, false));
        assert!(!goes_to_app(key('Z'), true, false));
        assert!(!goes_to_app(0x25, true, false), "Control-Left");
        assert!(!goes_to_app(0x08, true, false), "Control-Backspace");
        assert!(!goes_to_app(key('L'), false, false));
        assert!(!goes_to_app(key('Q'), true, true), "AltGr-Q types @");
        assert!(!goes_to_app(0x11, true, false), "Control alone");
    }

    #[test]
    fn test_system_cursors_map_to_gpui_cursors() {
        assert_eq!(cursor_style(32513), CursorStyle::IBeam);
        assert_eq!(cursor_style(32649), CursorStyle::PointingHand);
        assert_eq!(cursor_style(32512), CursorStyle::Arrow);
        assert_eq!(cursor_style(1), CursorStyle::Arrow);
    }

    #[test]
    fn test_device_bounds_become_a_rect() {
        let bounds = Bounds {
            origin: point(DevicePixels(10), DevicePixels(20)),
            size: gpui::size(DevicePixels(300), DevicePixels(200)),
        };
        let rect = rect(bounds);
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (10, 20, 310, 220)
        );
    }
}
