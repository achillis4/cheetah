use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    time::Instant,
};

use anyhow::{Context as _, Result, anyhow};
use browser::{
    BrowserEngine, BrowserEvent, BrowserInput, BrowserRequest, EngineChannels, EnginePage,
    PageStorage, ScriptResult, ScriptWorld, SnapshotResult, WebviewBootstrap, WebviewOptions,
};
use futures::channel::{mpsc, oneshot};
use gpui::{
    App, BackgroundExecutor, Bounds, CursorStyle, DevicePixels, ForegroundExecutor, MouseButton,
    NativeViewVisual, Pixels, Point, Window, point,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    CallDevToolsProtocolMethodCompletedHandler, ClearBrowsingDataCompletedHandler,
    ContentLoadingEventHandler, CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, CursorChangedEventHandler,
    DocumentTitleChangedEventHandler, FocusChangedEventHandler, HistoryChangedEventHandler,
    Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    SourceChangedEventHandler, take_pwstr,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_MBUTTON, VK_MENU},
        WindowsAndMessaging::{PostMessageW, WM_KEYDOWN, WM_SYSKEYDOWN},
    },
};
use windows_core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR};

use crate::{
    page_requests::{self, RequestContext},
    webview,
};

type EnvironmentResult = std::result::Result<ICoreWebView2Environment, String>;
type EnvironmentWaiter = Box<dyn FnOnce(EnvironmentResult)>;

/// The WebView2 environment all tabs share, created with the first tab. It owns the browser
/// process and the profile folder.
#[derive(Clone, Default)]
pub(crate) struct SharedEnvironment {
    state: Rc<RefCell<EnvironmentState>>,
    /// Where WebView2 keeps its data; `paths::data_dir()/webview2` when unset.
    folder: Option<std::path::PathBuf>,
    /// The DevTools protocol's port, for the environment of the pages being debugged.
    debugging_port: Option<u16>,
}

#[derive(Default)]
enum EnvironmentState {
    #[default]
    NotStarted,
    Pending(Vec<EnvironmentWaiter>),
    Ready(ICoreWebView2Environment),
    Failed(String),
}

impl SharedEnvironment {
    #[cfg(test)]
    pub(crate) fn in_folder(folder: std::path::PathBuf) -> Self {
        Self {
            state: Rc::default(),
            folder: Some(folder),
            debugging_port: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn debugging_in_folder(folder: std::path::PathBuf, port: u16) -> Self {
        Self {
            debugging_port: Some(port),
            ..Self::in_folder(folder)
        }
    }

    pub(crate) fn for_debugging(port: u16) -> Self {
        Self {
            state: Rc::default(),
            folder: Some(paths::data_dir().join("webview2-debug")),
            debugging_port: Some(port),
        }
    }

    /// Calls `waiter` with the environment once it exists, on the main thread.
    fn with(&self, waiter: EnvironmentWaiter) {
        let mut state = self.state.borrow_mut();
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
        let folder = self
            .folder
            .clone()
            .unwrap_or_else(|| paths::data_dir().join("webview2"));
        let folder = HSTRING::from(folder.as_os_str());
        let this = self.clone();
        let started = Instant::now();
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, environment| {
                log::info!("WebView2: environment started in {:?}", started.elapsed());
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
                &webview::environment_options(self.debugging_port),
                &handler,
            )
        }
    }

    fn finish(&self, result: EnvironmentResult) {
        let previous = std::mem::replace(
            &mut *self.state.borrow_mut(),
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

/// Where a page is shown: a window, and a visual in it that WebView2 draws in.
pub(crate) struct Host {
    pub window: HWND,
    pub visual: Box<dyn NativeViewVisual>,
    pub scale_factor: f32,
    pub executor: ForegroundExecutor,
    pub background_executor: BackgroundExecutor,
}

impl Host {
    pub(crate) fn for_window(window: &mut Window, cx: &App) -> Result<Self> {
        Ok(Self {
            window: window_handle(window)?,
            visual: window.create_native_view_visual()?,
            scale_factor: window.scale_factor(),
            executor: cx.foreground_executor().clone(),
            background_executor: cx.background_executor().clone(),
        })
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
    /// The GPUI window's zoom. The page's zoom factor is the tab's zoom times this, so that the
    /// page scales with the rest of the window.
    window_zoom: f32,
    visible: bool,
    /// What to do once the controller exists.
    pending_url: Option<String>,
    pending_focus: bool,
    settings: PageSettings,
    /// The engine's own user agent, restored when emulation ends.
    default_user_agent: Option<String>,
    pressed_buttons: COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS,
    requests: RequestContext,
    /// Set once the shared environment exists; popups are created in it.
    environment: Option<ICoreWebView2Environment>,
    profile: Option<Profile>,
    /// For a popup, the opener's request, which waits until the popup's page exists.
    opener: Option<NewWindowRequest>,
    /// Set for a web view: what it serves, and where its pages may go.
    webview: Option<Rc<WebviewOptions>>,
}

struct NewWindowRequest {
    arguments: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

impl Page {
    fn new(
        channels: EngineChannels,
        window: HWND,
        visual: Box<dyn NativeViewVisual>,
        scale_factor: f32,
        profile: Option<Profile>,
        executor: ForegroundExecutor,
        background_executor: BackgroundExecutor,
    ) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            events: channels.events.clone(),
            window,
            visual,
            controller: None,
            running: true,
            bounds: None,
            scale_factor,
            window_zoom: 1.,
            visible: true,
            pending_url: None,
            pending_focus: false,
            pressed_buttons: COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS_NONE,
            settings: PageSettings::default(),
            default_user_agent: None,
            requests: RequestContext {
                events: channels.events,
                requests: channels.requests,
                executor,
                background_executor,
                open_dialog: Rc::default(),
                credentials_host: Rc::default(),
                downloads: Rc::default(),
                next_download_id: Rc::default(),
                logins_waiting: Rc::default(),
            },
            environment: None,
            profile,
            opener: None,
            webview: None,
        }))
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        // A popup closed before its page existed: the opener gets no window, rather than one
        // WebView2 would open outside Cheetah.
        if let Some(opener) = self.opener.take() {
            unsafe {
                opener
                    .arguments
                    .SetHandled(true)
                    .and_then(|()| opener.deferral.Complete())
            }
            .log_webview2_error("refusing a popup");
        }
    }
}

#[derive(Clone)]
struct Controller {
    composition: ICoreWebView2CompositionController,
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
}

impl WebView2Engine {
    #[cfg(test)]
    pub(crate) fn root_visual_target(&self) -> Option<windows_core::IUnknown> {
        let controller = self.page.borrow().controller.clone()?;
        unsafe { controller.composition.RootVisualTarget() }.ok()
    }

    pub(crate) fn place(
        &mut self,
        device_bounds: Bounds<DevicePixels>,
        scale_factor: f32,
        window_zoom: f32,
    ) {
        let controller = {
            let mut page = self.page.borrow_mut();
            if page.bounds == Some(device_bounds)
                && page.scale_factor == scale_factor
                && page.window_zoom == window_zoom
            {
                return;
            }
            page.bounds = Some(device_bounds);
            page.scale_factor = scale_factor;
            let new_page_zoom = (page.window_zoom != window_zoom)
                .then(|| page.settings.zoom.unwrap_or(1.) * window_zoom);
            page.window_zoom = window_zoom;
            if let Err(error) = page.visual.set_origin(device_bounds.origin) {
                log::error!("WebView2, placing a page: {error:#}");
            }
            page.controller
                .clone()
                .map(|controller| (controller, new_page_zoom))
        };
        if let Some((controller, new_page_zoom)) = controller {
            unsafe { controller.controller.SetBounds(rect(device_bounds)) }
                .log_webview2_error("resizing a page");
            if let Some(zoom) = new_page_zoom {
                apply_zoom(&controller, zoom).log_webview2_error("zooming with the window");
            }
        }
    }

    pub(crate) fn new(
        channels: EngineChannels,
        environment: &SharedEnvironment,
        storage: &PageStorage,
        host: Host,
    ) -> Self {
        let profile = Profile::for_storage(storage);
        let hwnd = host.window;
        let page = Page::new(
            channels,
            hwnd,
            host.visual,
            host.scale_factor,
            profile.clone(),
            host.executor,
            host.background_executor,
        );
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
        Self { page }
    }

    /// A web view: `options.entry` from its owner's folder, in a profile of the owner's, with
    /// the bridge to the owner.
    pub(crate) fn new_webview(
        channels: EngineChannels,
        environment: &SharedEnvironment,
        options: &WebviewOptions,
        bootstrap: &WebviewBootstrap,
        host: Host,
    ) -> Result<Self> {
        options.validate()?;
        let storage = PageStorage::Named(format!("webview-{}", options.owner));
        let engine = Self::new(channels, environment, &storage, host);
        {
            let mut page = engine.page.borrow_mut();
            page.webview = Some(Rc::new(options.clone()));
            page.pending_url = Some(options.url(&options.entry));
            page.settings
                .startup_scripts
                .push(bootstrap.script(webview::HOST_POST));
        }
        Ok(engine)
    }

    fn controller(&self) -> Option<Controller> {
        self.page.borrow().controller.clone()
    }

    /// Runs `action` once GPUI's current update is over. Moving the keyboard focus sends GPUI's
    /// window messages at once, whose input events it would drop during an update.
    fn after_update(&self, action: impl FnOnce() + 'static) {
        let executor = self.page.borrow().requests.executor.clone();
        executor.spawn(async move { action() }).detach();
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
#[derive(Clone)]
struct Profile {
    name: String,
    in_private: bool,
}

impl Profile {
    /// `None` for the default profile, which shared storage uses.
    fn for_storage(storage: &PageStorage) -> Option<Self> {
        match storage {
            // The debugging environment has its own folder, whose default profile this is.
            PageStorage::Shared | PageStorage::Debugging => None,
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
    if let Some(page) = page.upgrade() {
        page.borrow_mut().environment = Some(environment.clone());
    }
    let started = Instant::now();
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
        move |result, composition| {
            log::info!("WebView2: page created in {:?}", started.elapsed());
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

fn draw_in_new_visual(page: &Weak<RefCell<Page>>) -> Result<()> {
    let Some(page) = page.upgrade() else {
        return Ok(());
    };
    let (controller, visual) = {
        let page = page.borrow();
        (page.controller.clone(), page.visual.visual())
    };
    if let Some(controller) = controller {
        unsafe { controller.composition.SetRootVisualTarget(&visual) }?;
        page.borrow().visual.commit()?;
    }
    Ok(())
}

/// Opens a page's popup as a new page next to it, in the same profile.
fn open_popup(
    page: &Weak<RefCell<Page>>,
    arguments: ICoreWebView2NewWindowRequestedEventArgs,
) -> Result<()> {
    let Some(page) = page.upgrade() else {
        return Ok(());
    };
    // A web view's popups open in a browser tab, away from its owner's files and profile.
    let is_webview = page.borrow().webview.is_some();
    if is_webview {
        let url = unsafe { read_string(|value| arguments.Uri(value)) }?;
        unsafe { arguments.SetHandled(true) }?;
        let requests = page.borrow().requests.requests.clone();
        requests
            .unbounded_send(BrowserRequest::OpenInNewTab {
                url,
                background: false,
            })
            .ok();
        return Ok(());
    }
    let (
        environment,
        profile,
        window,
        visual,
        scale_factor,
        executor,
        background_executor,
        requests,
    ) = {
        let page = page.borrow();
        let Some(environment) = page.environment.clone() else {
            return Ok(());
        };
        (
            environment,
            page.profile.clone(),
            page.window,
            page.visual.create_sibling()?,
            page.scale_factor,
            page.requests.executor.clone(),
            page.requests.background_executor.clone(),
            page.requests.requests.clone(),
        )
    };
    // Ctrl+click and middle clicks open links behind the current tab, as in browsers.
    let background = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0
        || unsafe { GetKeyState(VK_MBUTTON.0 as i32) } < 0;
    let deferral = unsafe { arguments.GetDeferral() }?;
    let (channels, streams) = browser::engine_channels();
    let popup = Page::new(
        channels,
        window,
        visual,
        scale_factor,
        profile.clone(),
        executor,
        background_executor,
    );
    popup.borrow_mut().opener = Some(NewWindowRequest {
        arguments,
        deferral,
    });
    create_controller(
        &environment,
        window,
        profile.as_ref(),
        Rc::downgrade(&popup),
    )?;
    requests
        .unbounded_send(BrowserRequest::NewPage {
            page: EnginePage {
                engine: Box::new(WebView2Engine { page: popup }),
                streams,
            },
            background,
        })
        .ok();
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
    let (visual, events, requests) = {
        let page = page_rc.borrow();
        (
            page.visual.visual(),
            page.events.clone(),
            page.requests.clone(),
        )
    };
    unsafe { controller.composition.SetRootVisualTarget(&visual) }?;
    page_rc.borrow().visual.commit()?;
    // After a lost graphics device, the window gives the page a visual in its new tree.
    page_rc.borrow().visual.on_replaced(Box::new({
        let page = page.clone();
        let executor = requests.executor.clone();
        move || {
            let page = page.clone();
            executor
                .spawn(async move {
                    if let Err(error) = draw_in_new_visual(&page) {
                        log::error!(
                            "WebView2, showing a page again after a lost device: {error:#}"
                        );
                    }
                })
                .detach();
        }
    }));
    add_event_handlers(&controller, page, events)?;
    page_requests::add_request_handlers(&controller.webview, requests)?;
    let (webview_options, environment, requests) = {
        let page = page_rc.borrow();
        (
            page.webview.clone(),
            page.environment.clone(),
            page.requests.clone(),
        )
    };
    if let (Some(options), Some(environment)) = (webview_options, environment) {
        webview::add_webview_handlers(&controller.webview, &environment, options, &requests)?;
    }
    // A popup's page must be handed to its opener before it loads anything.
    let opener = page_rc.borrow_mut().opener.take();
    if let Some(opener) = opener {
        unsafe {
            opener.arguments.SetNewWindow(&controller.webview)?;
            opener.arguments.SetHandled(true)?;
            opener.deferral.Complete()?;
        }
    }

    let default_user_agent = unsafe {
        let settings: ICoreWebView2Settings2 = controller.webview.Settings()?.cast()?;
        read_string(|value| settings.UserAgent(value))?
    };
    let (bounds, visible, url, focus, settings, window_zoom) = {
        let mut page = page_rc.borrow_mut();
        page.controller = Some(controller.clone());
        page.default_user_agent = Some(default_user_agent.clone());
        (
            page.bounds,
            page.visible,
            page.pending_url.take(),
            std::mem::take(&mut page.pending_focus),
            page.settings.clone(),
            page.window_zoom,
        )
    };
    if settings.zoom.is_some() || window_zoom != 1. {
        apply_zoom(&controller, settings.zoom.unwrap_or(1.) * window_zoom)?;
    }
    if let Some(user_agent) = &settings.user_agent {
        apply_user_agent(&controller, user_agent.as_deref(), &default_user_agent)?;
    }
    if let Some(dark) = settings.dark_mode {
        apply_dark_mode(&controller, dark)?;
    }
    for script in &settings.startup_scripts {
        apply_startup_script(&controller, script)?;
    }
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
        let (webview_options, requests) = match page.upgrade() {
            Some(page) => {
                let page = page.borrow();
                (page.webview.clone(), Some(page.requests.requests.clone()))
            }
            None => (None, None),
        };
        webview.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new({
                let events = events.clone();
                move |_, arguments| {
                    // A web view keeps to its owner's files: other pages open in a tab.
                    if let (Some(options), Some(arguments), Some(requests)) =
                        (&webview_options, &arguments, &requests)
                    {
                        let url = read_string(|value| arguments.Uri(value))?;
                        if let Some(url) = webview::url_leaving_webview(options, &url) {
                            arguments.SetCancel(true)?;
                            requests
                                .unbounded_send(BrowserRequest::OpenInNewTab {
                                    url,
                                    background: false,
                                })
                                .ok();
                            return Ok(());
                        }
                    }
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
                let logins_waiting = page
                    .upgrade()
                    .map(|page| page.borrow().requests.logins_waiting.clone())
                    .unwrap_or_default();
                let created = Cell::new(Some(Instant::now()));
                move |webview, arguments| {
                    if let Some(created) = created.take() {
                        log::info!(
                            "WebView2: first navigation finished {:?} after the page was created",
                            created.elapsed()
                        );
                    }
                    if let (Some(webview), Some(arguments)) = (webview, arguments) {
                        let mut success = BOOL::default();
                        arguments.IsSuccess(&mut success)?;
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        arguments.WebErrorStatus(&mut status)?;
                        // WebView2 fails the navigation while the user is still asked to sign in,
                        // and goes on once they have answered.
                        let waits_for_login = status
                            == COREWEBVIEW2_WEB_ERROR_STATUS_VALID_AUTHENTICATION_CREDENTIALS_REQUIRED
                            && logins_waiting.get() > 0;
                        if !success.as_bool()
                            && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                            && !waits_for_login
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
        webview.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new({
                let page = page.clone();
                move |_, arguments| {
                    if let Some(arguments) = arguments
                        && let Err(error) = open_popup(&page, arguments)
                    {
                        log::error!("WebView2, opening a popup: {error:#}");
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

/// What was asked of the page, applied again once WebView2 has created it.
#[derive(Clone, Default)]
struct PageSettings {
    zoom: Option<f32>,
    /// `Some(None)` goes back to the engine's own user agent.
    user_agent: Option<Option<String>>,
    dark_mode: Option<Option<bool>>,
    startup_scripts: Vec<String>,
}

fn apply_zoom(controller: &Controller, zoom: f32) -> windows_core::Result<()> {
    unsafe { controller.controller.SetZoomFactor(zoom as f64) }
}

fn apply_user_agent(
    controller: &Controller,
    user_agent: Option<&str>,
    default_user_agent: &str,
) -> windows_core::Result<()> {
    let user_agent = HSTRING::from(user_agent.unwrap_or(default_user_agent));
    unsafe {
        let settings: ICoreWebView2Settings2 = controller.webview.Settings()?.cast()?;
        settings.SetUserAgent(PCWSTR(user_agent.as_ptr()))
    }
}

fn apply_dark_mode(controller: &Controller, dark: Option<bool>) -> windows_core::Result<()> {
    let scheme = match dark {
        None => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
        Some(true) => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
        Some(false) => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
    };
    unsafe {
        let webview: ICoreWebView2_13 = controller.webview.cast()?;
        webview.Profile()?.SetPreferredColorScheme(scheme)
    }
}

fn apply_startup_script(controller: &Controller, script: &str) -> windows_core::Result<()> {
    // WebView2 runs these in every frame; Cheetah's are for the main frame only.
    let script = HSTRING::from(format!("if (window === window.top) {{\n{script}\n}}"));
    let handler =
        AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|result, _| {
            result.log_webview2_error("adding a startup script");
            Ok(())
        }));
    unsafe {
        controller
            .webview
            .AddScriptToExecuteOnDocumentCreated(PCWSTR(script.as_ptr()), &handler)
    }
}

/// Calls a Chrome DevTools Protocol method of the page, answering `done` with its result.
fn call_devtools(
    webview: &ICoreWebView2,
    method: &str,
    parameters: serde_json::Value,
    done: impl FnOnce(Result<serde_json::Value>) + 'static,
) {
    let method_name = HSTRING::from(method);
    let parameters = HSTRING::from(parameters.to_string());
    let handler =
        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, json| {
            done(
                status
                    .map_err(anyhow::Error::from)
                    .and_then(|()| serde_json::from_str(&json).map_err(anyhow::Error::from)),
            );
            Ok(())
        }));
    // When the call fails, `done` is dropped with the handler and its receiver is canceled.
    unsafe {
        webview.CallDevToolsProtocolMethod(
            PCWSTR(method_name.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            &handler,
        )
    }
    .log_webview2_error(method);
}

/// What `Runtime.evaluate` answered: the script's value, or what it threw.
fn script_value(response: serde_json::Value) -> Result<serde_json::Value> {
    if let Some(details) = response.get("exceptionDetails") {
        let message = details
            .pointer("/exception/description")
            .or_else(|| details.get("text"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the script failed");
        anyhow::bail!("{message}");
    }
    Ok(response
        .pointer("/result/value")
        .cloned()
        .unwrap_or(serde_json::Value::Null))
}

/// The PNG in what `Page.captureScreenshot` answered.
fn screenshot_png(response: serde_json::Value) -> Result<Vec<u8>> {
    use base64::Engine as _;
    let data = response
        .get("data")
        .and_then(serde_json::Value::as_str)
        .context("WebView2 sent no screenshot")?;
    Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
}

pub(crate) fn read_string(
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

pub(crate) fn describe_web_error(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> String {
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

pub(crate) trait LogWebView2Error {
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
        let window_zoom = window.zoom();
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
        self.place(device_bounds, scale_factor, window_zoom);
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
        self.after_update(move || {
            unsafe {
                controller
                    .controller
                    .MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)
            }
            .log_webview2_error("focusing a page");
        });
    }

    fn cancel_download(&mut self, id: u32) {
        let requests = self.page.borrow().requests.clone();
        page_requests::cancel_download(&requests, id);
    }

    fn answer_dialog(&mut self, accept: bool, text: Option<String>) {
        let requests = self.page.borrow().requests.clone();
        page_requests::answer_dialog(&requests, accept, text);
    }

    fn blur(&mut self) {
        let window = {
            let mut page = self.page.borrow_mut();
            page.pending_focus = false;
            page.window
        };
        // Keyboard focus goes back to GPUI's window, out of WebView2's own.
        self.after_update(move || {
            if let Err(error) = unsafe { SetFocus(Some(window)) } {
                log::error!("WebView2, giving the keyboard back: {error}");
            }
        });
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
        // WebView2 has no isolated world of its own, so every script runs among the page's.
        let expression = format!("(async () => {{\n{script}\n}})()");
        call_devtools(
            &controller.webview,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": expression,
                "awaitPromise": true,
                "returnByValue": true,
            }),
            move |response| {
                done.send(response.and_then(script_value)).ok();
            },
        );
        result
    }

    fn snapshot(&mut self, area: Option<Bounds<f32>>) -> SnapshotResult {
        let (done, result) = oneshot::channel();
        let Some(controller) = self.controller() else {
            done.send(Err(anyhow!("the page hasn't started yet"))).ok();
            return result;
        };
        let Some(area) = area else {
            call_devtools(
                &controller.webview,
                "Page.captureScreenshot",
                serde_json::json!({ "format": "png" }),
                move |response| {
                    done.send(response.and_then(screenshot_png)).ok();
                },
            );
            return result;
        };
        // The clip is in page coordinates, the area in the viewport's.
        let webview = controller.webview.clone();
        call_devtools(
            &controller.webview,
            "Page.getLayoutMetrics",
            serde_json::json!({}),
            move |metrics| {
                let metrics = match metrics {
                    Ok(metrics) => metrics,
                    Err(error) => {
                        done.send(Err(error)).ok();
                        return;
                    }
                };
                let offset = |name: &str| {
                    metrics
                        .pointer(&format!("/cssVisualViewport/{name}"))
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0)
                };
                call_devtools(
                    &webview,
                    "Page.captureScreenshot",
                    serde_json::json!({
                        "format": "png",
                        "clip": {
                            "x": offset("pageX") + area.origin.x as f64,
                            "y": offset("pageY") + area.origin.y as f64,
                            "width": area.size.width,
                            "height": area.size.height,
                            "scale": 1,
                        },
                    }),
                    move |response| {
                        done.send(response.and_then(screenshot_png)).ok();
                    },
                );
            },
        );
        result
    }

    fn reload_from_origin(&mut self) {
        let Some(controller) = self.controller() else {
            return;
        };
        call_devtools(
            &controller.webview,
            "Page.reload",
            serde_json::json!({ "ignoreCache": true }),
            |response| {
                if let Err(error) = response {
                    log::error!("WebView2, reloading from the server: {error:#}");
                }
            },
        );
    }

    fn set_zoom(&mut self, zoom: f32) {
        let window_zoom = {
            let mut page = self.page.borrow_mut();
            page.settings.zoom = Some(zoom);
            page.window_zoom
        };
        if let Some(controller) = self.controller() {
            apply_zoom(&controller, zoom * window_zoom).log_webview2_error("zooming");
        }
    }

    fn set_user_agent(&mut self, user_agent: Option<&str>) {
        let default_user_agent = {
            let mut page = self.page.borrow_mut();
            page.settings.user_agent = Some(user_agent.map(str::to_string));
            page.default_user_agent.clone()
        };
        if let (Some(controller), Some(default_user_agent)) =
            (self.controller(), default_user_agent)
        {
            apply_user_agent(&controller, user_agent, &default_user_agent)
                .log_webview2_error("setting the user agent");
        }
    }

    fn can_emulate_devices(&self) -> bool {
        true
    }

    fn set_dark_mode(&mut self, dark: Option<bool>) {
        self.page.borrow_mut().settings.dark_mode = Some(dark);
        if let Some(controller) = self.controller() {
            apply_dark_mode(&controller, dark).log_webview2_error("setting the color scheme");
        }
    }

    fn add_startup_script(&mut self, script: &str) {
        self.page
            .borrow_mut()
            .settings
            .startup_scripts
            .push(script.to_string());
        if let Some(controller) = self.controller() {
            apply_startup_script(&controller, script).log_webview2_error("adding a startup script");
        }
    }

    fn clear_storage(&mut self) -> oneshot::Receiver<Result<()>> {
        let (done, result) = oneshot::channel();
        let Some(controller) = self.controller() else {
            done.send(Err(anyhow!("the page hasn't started yet"))).ok();
            return result;
        };
        let handler = ClearBrowsingDataCompletedHandler::create(Box::new(move |status| {
            done.send(status.map_err(anyhow::Error::from)).ok();
            Ok(())
        }));
        let cleared = unsafe {
            controller
                .webview
                .cast::<ICoreWebView2_13>()
                .and_then(|webview| webview.Profile())
                .and_then(|profile| profile.cast::<ICoreWebView2Profile2>())
                .and_then(|profile| profile.ClearBrowsingDataAll(&handler))
        };
        cleared.log_webview2_error("clearing storage");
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
    fn test_script_results_and_errors() {
        let value = script_value(serde_json::json!({
            "result": { "type": "object", "value": { "answer": 42 } }
        }))
        .unwrap();
        assert_eq!(value, serde_json::json!({ "answer": 42 }));

        let undefined = script_value(serde_json::json!({ "result": { "type": "undefined" } }));
        assert_eq!(undefined.unwrap(), serde_json::Value::Null);

        let error = script_value(serde_json::json!({
            "result": { "type": "object" },
            "exceptionDetails": {
                "text": "Uncaught",
                "exception": { "description": "Error: nope" }
            }
        }))
        .unwrap_err();
        assert_eq!(error.to_string(), "Error: nope");
    }

    #[test]
    fn test_screenshots_decode_from_base64() {
        let png = screenshot_png(serde_json::json!({ "data": "iVBORw0KGgo=" })).unwrap();
        assert_eq!(png, b"\x89PNG\r\n\x1a\n");
        assert!(screenshot_png(serde_json::json!({})).is_err());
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
