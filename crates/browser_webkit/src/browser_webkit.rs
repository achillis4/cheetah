//! The system WebKit engine for the browser item: a `WKWebView` placed over the item's content
//! area. WebKit ships with macOS and runs pages in its own processes, so this adds almost
//! nothing to Cheetah's size. Linux (WebKitGTK) and Windows (WebView2) would go through the
//! same trait; the `wry` crate wraps all three.

#[cfg(target_os = "macos")]
mod delegate;
#[cfg(target_os = "macos")]
mod inspector;
#[cfg(target_os = "macos")]
mod webview;

use anyhow::Result;
use browser::{BrowserEngine, BrowserEngineProvider, EngineChannels};
#[cfg(target_os = "macos")]
use browser::{WebviewBootstrap, WebviewOptions};
use gpui::{App, Window};

pub fn init(cx: &mut App) {
    browser::set_engine_provider(WebKitProvider::default(), cx);
}

#[derive(Default)]
struct WebKitProvider {
    /// The in-memory data stores of private pages, by partition, kept while Cheetah runs so
    /// that a partition's pages share them.
    #[cfg(target_os = "macos")]
    private_stores: std::cell::RefCell<
        collections::HashMap<String, objc2::rc::Retained<objc2_web_kit::WKWebsiteDataStore>>,
    >,
}

impl BrowserEngineProvider for WebKitProvider {
    fn name(&self) -> &'static str {
        "WebKit"
    }

    fn shows_files(&self) -> bool {
        true
    }

    fn streams_media(&self) -> bool {
        true
    }

    fn reads_only_the_page_folder(&self) -> bool {
        // `navigate` lets a file page read the folder it is in, and no more.
        true
    }

    fn create(
        &self,
        channels: EngineChannels,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(macos::WebKitEngine::new(channels, window, cx)?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (channels, window, cx);
            Err(anyhow::anyhow!("the WebKit engine is only built for macOS"))
        }
    }

    #[cfg(target_os = "macos")]
    fn create_webview(
        &self,
        channels: EngineChannels,
        options: &WebviewOptions,
        bootstrap: &WebviewBootstrap,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        Ok(Box::new(macos::WebKitEngine::new_webview(
            channels, options, bootstrap, window, cx,
        )?))
    }

    #[cfg(target_os = "macos")]
    fn create_with_storage(
        &self,
        channels: EngineChannels,
        storage: &browser::PageStorage,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        match storage {
            browser::PageStorage::Debugging => {
                anyhow::bail!("the WebKit engine has no debugging protocol")
            }
            browser::PageStorage::Shared => self.create(channels, window, cx),
            browser::PageStorage::Ephemeral(partition) => {
                self.create_private(channels, partition, window, cx)
            }
            browser::PageStorage::Named(name) => {
                let identifier = webview::store_identifier(&format!("browser:{name}"))?;
                // SAFETY: a class method, on the main thread that every engine is made on.
                let store = unsafe {
                    objc2_web_kit::WKWebsiteDataStore::dataStoreForIdentifier(
                        &identifier,
                        objc2::MainThreadMarker::new_unchecked(),
                    )
                };
                Ok(Box::new(macos::WebKitEngine::new_with_store(
                    channels,
                    Some(&store),
                    window,
                    cx,
                )?))
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn create_private(
        &self,
        channels: EngineChannels,
        partition: &str,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        let store = self
            .private_stores
            .borrow_mut()
            .entry(partition.to_string())
            .or_insert_with(|| {
                // SAFETY: a class method, on the main thread that every engine is made on.
                unsafe {
                    objc2_web_kit::WKWebsiteDataStore::nonPersistentDataStore(
                        objc2::MainThreadMarker::new_unchecked(),
                    )
                }
            })
            .clone();
        Ok(Box::new(macos::WebKitEngine::new_with_store(
            channels,
            Some(&store),
            window,
            cx,
        )?))
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{ffi::c_void, ptr, time::Duration};

    use anyhow::{Context as _, Result};
    use std::cell::RefCell;

    use block2::RcBlock;
    use browser::{
        BrowserEngine, BrowserEvent, EngineChannels, ScriptResult, ScriptWorld, SnapshotResult,
        WebviewBootstrap, WebviewOptions, native_view,
    };
    use futures::channel::oneshot;
    use futures::{StreamExt as _, channel::mpsc};
    use gpui::{App, BackgroundExecutor, Bounds, ForegroundExecutor, Pixels, Task, Window};
    use objc2::{
        DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, ProtocolObject},
    };
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua,
        NSAppearanceNameDarkAqua, NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSView,
        NSWindow,
    };
    use objc2_foundation::NSError;
    use objc2_foundation::{
        NSKeyValueObservingOptions, NSObject, NSObjectNSKeyValueObserverRegistration as _,
        NSObjectProtocol, NSOperatingSystemVersion, NSPoint, NSProcessInfo, NSRect, NSSize,
        NSString, NSURL, NSURLRequest,
    };
    use objc2_web_kit::{
        WKContentWorld, WKSnapshotConfiguration, WKUserScript, WKUserScriptInjectionTime,
        WKWebView, WKWebViewConfiguration, WKWebsiteDataStore,
    };

    use crate::delegate::PageDelegate;

    /// The web view's properties that make up [`PageState`], all documented as KVO compliant.
    const WEBVIEW_KEY_PATHS: [&str; 6] = [
        "title",
        "URL",
        "loading",
        "estimatedProgress",
        "canGoBack",
        "canGoForward",
    ];
    /// The window's property that tells when the page takes the keyboard.
    const WINDOW_KEY_PATH: &str = "firstResponder";

    /// How long a tab stays hidden before its web view leaves the window. Out of the window,
    /// WebKit releases the page's tiles and layers (about 90 MB over five tabs), but showing the
    /// tab again then flashes one blank frame while it redraws, so quick tab switches keep them.
    const DETACH_DELAY: Duration = Duration::from_secs(30);

    /// The oldest macOS the engine runs on. It uses WebKit API from up to macOS 14 (per-workspace
    /// data stores, proxies, media permissions, `isInspectable`); a version check for each would
    /// leave older systems with a browser that is missing features at random, and calling one
    /// that is absent raises an Objective-C exception.
    const MINIMUM_MACOS: NSOperatingSystemVersion = NSOperatingSystemVersion {
        majorVersion: 14,
        minorVersion: 0,
        patchVersion: 0,
    };

    pub fn supported() -> bool {
        NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(MINIMUM_MACOS)
    }

    struct ObserverIvars {
        changed: mpsc::UnboundedSender<()>,
    }

    define_class!(
        // SAFETY: `NSObject` has no subclassing requirements and `PageObserver` does not
        // implement `Drop`.
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[ivars = ObserverIvars]
        struct PageObserver;

        unsafe impl NSObjectProtocol for PageObserver {}

        impl PageObserver {
            #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
            fn observe_value(
                &self,
                _key_path: Option<&NSString>,
                _object: Option<&AnyObject>,
                _change: Option<&AnyObject>,
                _context: *mut c_void,
            ) {
                self.ivars().changed.unbounded_send(()).ok();
            }
        }
    );

    impl PageObserver {
        fn new(
            changed: mpsc::UnboundedSender<()>,
            main_thread: MainThreadMarker,
        ) -> Retained<Self> {
            let this = Self::alloc(main_thread).set_ivars(ObserverIvars { changed });
            // SAFETY: `NSObject`'s designated initializer.
            unsafe { msg_send![super(this), init] }
        }
    }

    #[derive(Clone, Default, PartialEq)]
    struct PageState {
        title: String,
        url: String,
        loading: bool,
        progress: u8,
        can_go_back: bool,
        can_go_forward: bool,
        focused: bool,
    }

    /// Whether the keyboard goes to the page: AppKit makes the web view, or one of its subviews,
    /// first responder when it is clicked.
    fn page_has_focus(webview: &WKWebView) -> bool {
        webview
            .window()
            .and_then(|window| window.firstResponder())
            .and_then(|responder| responder.downcast::<NSView>().ok())
            .is_some_and(|view| view.isDescendantOf(webview))
    }

    impl PageState {
        fn read(webview: &WKWebView) -> Self {
            // SAFETY: these getters are called on the main thread on a live web view.
            unsafe {
                Self {
                    title: webview
                        .title()
                        .map(|title| title.to_string())
                        .unwrap_or_default(),
                    url: webview
                        .URL()
                        .and_then(|url| url.absoluteString())
                        .map(|url| url.to_string())
                        .unwrap_or_default(),
                    loading: webview.isLoading(),
                    progress: (webview.estimatedProgress() * 100.) as u8,
                    can_go_back: webview.canGoBack(),
                    can_go_forward: webview.canGoForward(),
                    focused: page_has_focus(webview),
                }
            }
        }

        fn send_changes(&self, previous: &Self, events: &mpsc::UnboundedSender<BrowserEvent>) {
            let mut changes = Vec::new();
            if self.title != previous.title {
                changes.push(BrowserEvent::TitleChanged(self.title.clone()));
            }
            if self.url != previous.url {
                changes.push(BrowserEvent::UrlChanged(self.url.clone()));
            }
            if self.loading != previous.loading {
                changes.push(BrowserEvent::LoadingChanged(self.loading));
            }
            if self.progress != previous.progress {
                changes.push(BrowserEvent::LoadProgress(f32::from(self.progress) / 100.));
            }
            if (self.can_go_back, self.can_go_forward)
                != (previous.can_go_back, previous.can_go_forward)
            {
                changes.push(BrowserEvent::NavigationChanged {
                    can_go_back: self.can_go_back,
                    can_go_forward: self.can_go_forward,
                });
            }
            if self.focused && !previous.focused {
                changes.push(BrowserEvent::PageFocused);
            }
            for change in changes {
                if events.unbounded_send(change).is_err() {
                    return;
                }
            }
        }
    }

    /// What every page in a window needs, kept so that the delegate can build popups.
    #[derive(Clone)]
    pub struct EngineContext {
        pub parent: Retained<NSView>,
        pub foreground_executor: ForegroundExecutor,
        pub background_executor: BackgroundExecutor,
    }

    pub struct WebKitEngine {
        pub(crate) webview: Retained<WKWebView>,
        parent: Retained<NSView>,
        observer: Retained<PageObserver>,
        /// The web view holds its delegate weakly.
        _delegate: Retained<PageDelegate>,
        observed_window: Option<Retained<NSWindow>>,
        /// In GPUI's logical pixels, which are `window_zoom` of the view's points.
        bounds: Option<Bounds<Pixels>>,
        window_zoom: f32,
        /// The zoom the tab asked for. WebKit's page zoom is this times the window's zoom, so
        /// that the page scales with the window.
        zoom: f32,
        foreground_executor: ForegroundExecutor,
        background_executor: BackgroundExecutor,
        detach_task: Option<Task<()>>,
        _state_task: Task<()>,
        /// Kept, since WebKit discards a named world's globals once nothing holds the world,
        /// and scripts in it rely on what earlier ones left.
        isolated_world: Retained<WKContentWorld>,
        /// WebKit's Web Inspector, when this WebKit has the private methods it takes.
        inspector: Option<crate::inspector::Inspector>,
    }

    impl WebKitEngine {
        pub fn new(channels: EngineChannels, window: &mut Window, cx: &mut App) -> Result<Self> {
            Self::new_with_store(channels, None, window, cx)
        }

        /// A page in `store`, or in the default store, which keeps the user's logins.
        pub fn new_with_store(
            channels: EngineChannels,
            store: Option<&WKWebsiteDataStore>,
            window: &mut Window,
            cx: &mut App,
        ) -> Result<Self> {
            anyhow::ensure!(
                supported(),
                "The browser needs macOS {} or later.",
                MINIMUM_MACOS.majorVersion
            );
            let main_thread = MainThreadMarker::new().context("not on the main thread")?;
            let parent =
                native_view::window_content_view(window).context("the window has no view")?;
            let context = EngineContext {
                parent,
                foreground_executor: cx.foreground_executor().clone(),
                background_executor: cx.background_executor().clone(),
            };
            // SAFETY: a fresh configuration, on the main thread.
            let configuration = unsafe {
                let configuration = WKWebViewConfiguration::new(main_thread);
                // Off by default for embedded web views; WebKit then shows the element in a
                // fullscreen window of its own and puts the view back afterwards.
                configuration
                    .preferences()
                    .setElementFullscreenEnabled(true);
                if let Some(store) = store {
                    configuration.setWebsiteDataStore(store);
                }
                // Retained by the configuration.
                let media = crate::webview::SchemeHandler::new(
                    std::sync::Arc::new(browser::respond_to_media_request),
                    vec![
                        // The player page is a file, whose origin is opaque.
                        ("Access-Control-Allow-Origin", "*".to_string()),
                        ("Cache-Control", "no-store".to_string()),
                    ],
                    cx.foreground_executor().clone(),
                    cx.background_executor().clone(),
                    main_thread,
                );
                configuration.setURLSchemeHandler_forURLScheme(
                    Some(ProtocolObject::from_ref(&*media)),
                    &NSString::from_str(browser::MEDIA_SCHEME),
                );
                configuration
            };
            Ok(Self::build(
                &configuration,
                context,
                channels,
                false,
                main_thread,
            ))
        }

        /// A web view: the owner's files, with the bridge, in the owner's own data store.
        pub fn new_webview(
            channels: EngineChannels,
            options: &WebviewOptions,
            bootstrap: &WebviewBootstrap,
            window: &mut Window,
            cx: &mut App,
        ) -> Result<Self> {
            anyhow::ensure!(
                supported(),
                "The browser needs macOS {} or later.",
                MINIMUM_MACOS.majorVersion
            );
            let main_thread = MainThreadMarker::new().context("not on the main thread")?;
            let parent =
                native_view::window_content_view(window).context("the window has no view")?;
            let context = EngineContext {
                parent,
                foreground_executor: cx.foreground_executor().clone(),
                background_executor: cx.background_executor().clone(),
            };
            let configuration = crate::webview::configuration(
                &channels,
                options,
                bootstrap,
                context.foreground_executor.clone(),
                context.background_executor.clone(),
                main_thread,
            )?;
            Ok(Self::build(
                &configuration,
                context,
                channels,
                true,
                main_thread,
            ))
        }

        /// A page with the given configuration. Popups must use the one WebKit passes for them,
        /// which shares the opener's process and data.
        pub fn build(
            configuration: &WKWebViewConfiguration,
            context: EngineContext,
            channels: EngineChannels,
            is_webview: bool,
            main_thread: MainThreadMarker,
        ) -> Self {
            let EngineContext {
                parent,
                foreground_executor,
                background_executor,
            } = context.clone();
            // SAFETY: main-thread call on a live configuration.
            let preferences = unsafe { configuration.preferences() };
            crate::inspector::enable_developer_extras(&preferences);
            // SAFETY: created on the main thread.
            let webview = unsafe {
                WKWebView::initWithFrame_configuration(
                    WKWebView::alloc(main_thread),
                    NSRect::ZERO,
                    configuration,
                )
            };
            webview.setHidden(true);
            // Lets Safari's Web Inspector, in its Develop menu, inspect the page.
            // SAFETY: main-thread call on a live web view.
            unsafe { webview.setInspectable(true) };
            let events = channels.events.clone();
            let delegate = PageDelegate::new(channels, context, is_webview, main_thread);
            // SAFETY: the engine keeps the delegate alive for as long as the web view.
            unsafe {
                webview.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate)));
                webview.setUIDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            }

            // KVO reports changes while WebKit makes them, so nothing runs while the page is
            // quiet; the task reads the whole state once for each batch of changes.
            let (changed, mut changes) = mpsc::unbounded();
            let observer = PageObserver::new(changed, main_thread);
            let observed_window = parent.window();
            // SAFETY: both are removed in `Drop`, before the observer can be deallocated.
            unsafe {
                for key_path in WEBVIEW_KEY_PATHS {
                    webview.addObserver_forKeyPath_options_context(
                        &observer,
                        &NSString::from_str(key_path),
                        NSKeyValueObservingOptions::empty(),
                        ptr::null_mut(),
                    );
                }
                if let Some(window) = &observed_window {
                    window.addObserver_forKeyPath_options_context(
                        &observer,
                        &NSString::from_str(WINDOW_KEY_PATH),
                        NSKeyValueObservingOptions::empty(),
                        ptr::null_mut(),
                    );
                }
            }

            let state_task = foreground_executor.spawn({
                let webview = webview.clone();
                async move {
                    let mut previous = PageState::default();
                    while changes.next().await.is_some() {
                        while changes.try_recv().is_ok() {}
                        let state = PageState::read(&webview);
                        state.send_changes(&previous, &events);
                        previous = state;
                    }
                }
            });

            // SAFETY: content worlds are created on the main thread.
            let isolated_world = unsafe {
                WKContentWorld::worldWithName(&NSString::from_str(ISOLATED_WORLD_NAME), main_thread)
            };
            let inspector = crate::inspector::Inspector::new(&webview, main_thread);
            Self {
                webview,
                parent,
                observer,
                _delegate: delegate,
                observed_window,
                bounds: None,
                window_zoom: 1.,
                zoom: 1.,
                foreground_executor,
                background_executor,
                detach_task: None,
                _state_task: state_task,
                isolated_world,
                inspector,
            }
        }
    }

    impl BrowserEngine for WebKitEngine {
        fn navigate(&mut self, url: &str) {
            let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
                log::error!("not a URL: {url}");
                return;
            };
            // SAFETY: main-thread calls on a live web view.
            unsafe {
                if ns_url.isFileURL() {
                    let directory = ns_url
                        .URLByDeletingLastPathComponent()
                        .unwrap_or(ns_url.clone());
                    self.webview
                        .loadFileURL_allowingReadAccessToURL(&ns_url, &directory);
                } else {
                    self.webview
                        .loadRequest(&NSURLRequest::requestWithURL(&ns_url));
                }
            }
        }

        fn go_back(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.goBack() };
        }

        fn go_forward(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.goForward() };
        }

        fn reload(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.reload() };
        }

        fn set_dark_mode(&mut self, dark: Option<bool>) {
            let appearance = dark.and_then(|dark| {
                // SAFETY: AppKit's constant appearance names.
                let name = unsafe {
                    if dark {
                        NSAppearanceNameDarkAqua
                    } else {
                        NSAppearanceNameAqua
                    }
                };
                NSAppearance::appearanceNamed(name)
            });
            // The page's `prefers-color-scheme` follows the view's appearance; without one the
            // view inherits the window's, which follows the system.
            self.webview.setAppearance(appearance.as_deref());
        }

        fn reload_from_origin(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.reloadFromOrigin() };
        }

        fn stop(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.stopLoading() };
        }

        fn set_bounds(&mut self, bounds: Bounds<Pixels>, window: &mut Window) {
            self.bounds = Some(bounds);
            if self.window_zoom != window.zoom() {
                self.window_zoom = window.zoom();
                self.apply_page_zoom();
            }
            self.place();
        }

        fn shows_native_view(&self) -> bool {
            true
        }

        fn set_visible(&mut self, visible: bool) {
            if visible {
                self.detach_task = None;
                // The item only places the view again when its bounds change.
                self.place();
            } else if self.detach_task.is_none() {
                self.give_up_keyboard_focus();
                // A hidden view is still in the window as far as WebKit is concerned, so it
                // keeps the page's tiles and layers.
                let timer = self.background_executor.timer(DETACH_DELAY);
                let webview = self.webview.clone();
                let parent = self.parent.clone();
                self.detach_task = Some(self.foreground_executor.spawn(async move {
                    timer.await;
                    // A view WebKit moved into its own fullscreen window stays where it is.
                    if webview.window() == parent.window() {
                        webview.removeFromSuperview();
                    }
                }));
            }
            self.webview.setHidden(!visible);
        }

        fn focus(&mut self, _: &mut Window) {
            if let Some(window) = self.webview.window() {
                window.makeFirstResponder(Some(&self.webview));
            }
        }

        fn blur(&mut self) {
            self.give_up_keyboard_focus();
        }

        fn set_zoom(&mut self, zoom: f32) {
            self.zoom = zoom;
            self.apply_page_zoom();
        }

        fn set_user_agent(&mut self, user_agent: Option<&str>) {
            let user_agent = user_agent.map(NSString::from_str);
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.setCustomUserAgent(user_agent.as_deref()) };
        }

        fn has_inspector_window(&self) -> bool {
            self.inspector.is_some()
        }

        fn toggle_inspector_window(&mut self) {
            if let Some(inspector) = &self.inspector {
                inspector.toggle();
            }
        }

        fn inspect_in_window(&mut self) {
            if let Some(inspector) = &self.inspector {
                inspector.select_element();
            }
        }

        fn can_emulate_devices(&self) -> bool {
            true
        }

        fn add_startup_script(&mut self, script: &str) {
            let main_thread = self.webview.mtm();
            // SAFETY: main-thread calls on a live web view's configuration.
            unsafe {
                let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    WKUserScript::alloc(main_thread),
                    &NSString::from_str(script),
                    WKUserScriptInjectionTime::AtDocumentStart,
                    true,
                );
                self.webview
                    .configuration()
                    .userContentController()
                    .addUserScript(&script);
            }
        }

        fn clear_storage(&mut self) -> oneshot::Receiver<Result<()>> {
            let (done, result) = oneshot::channel();
            let done = RefCell::new(Some(done));
            let completion_handler = RcBlock::new(move || {
                if let Some(done) = done.borrow_mut().take() {
                    done.send(Ok(())).ok();
                }
            });
            // SAFETY: main-thread calls on a live web view; WebKit calls the handler once.
            unsafe {
                let store = self.webview.configuration().websiteDataStore();
                store.removeDataOfTypes_modifiedSince_completionHandler(
                    &WKWebsiteDataStore::allWebsiteDataTypes(self.webview.mtm()),
                    &objc2_foundation::NSDate::distantPast(),
                    &completion_handler,
                );
            }
            result
        }

        fn snapshot(&mut self, area: Option<gpui::Bounds<f32>>) -> SnapshotResult {
            let (done, result) = oneshot::channel();
            let done = RefCell::new(Some(done));
            let completion_handler =
                RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
                    let Some(done) = done.borrow_mut().take() else {
                        return;
                    };
                    // SAFETY: WebKit passes an image or an error, alive for the call.
                    let (image, error) = unsafe { (image.as_ref(), error.as_ref()) };
                    let outcome = match image {
                        Some(image) => png_data(image),
                        None => Err(anyhow::anyhow!(
                            "{}",
                            error.map_or_else(
                                || "the page couldn't be drawn".to_string(),
                                |error| error.localizedDescription().to_string()
                            )
                        )),
                    };
                    done.send(outcome).ok();
                });
            // SAFETY: main-thread calls on a live web view; WebKit calls the handler once.
            unsafe {
                let configuration = area.map(|area| {
                    // The view's points are the page's CSS pixels times its zoom.
                    let zoom = self.webview.pageZoom();
                    let configuration = WKSnapshotConfiguration::new(self.webview.mtm());
                    configuration.setRect(NSRect::new(
                        NSPoint::new(
                            f64::from(area.origin.x) * zoom,
                            f64::from(area.origin.y) * zoom,
                        ),
                        NSSize::new(
                            f64::from(area.size.width) * zoom,
                            f64::from(area.size.height) * zoom,
                        ),
                    ));
                    configuration
                });
                self.webview
                    .takeSnapshotWithConfiguration_completionHandler(
                        configuration.as_deref(),
                        &completion_handler,
                    )
            };
            result
        }

        fn evaluate(&mut self, script: &str, world: ScriptWorld) -> ScriptResult {
            let (done, result) = oneshot::channel();
            let main_thread = self.webview.mtm();
            let world = match world {
                // SAFETY: content worlds are created on the main thread.
                ScriptWorld::Page => unsafe { WKContentWorld::pageWorld(main_thread) },
                ScriptWorld::Isolated => self.isolated_world.clone(),
            };
            // WebKit returns plain objects as dictionaries; JSON keeps the script's values exact.
            let body =
                format!("return JSON.stringify(await (async () => {{\n{script}\n}})() ?? null);");
            let done = RefCell::new(Some(done));
            let completion_handler =
                RcBlock::new(move |value: *mut AnyObject, error: *mut NSError| {
                    let Some(done) = done.borrow_mut().take() else {
                        return;
                    };
                    // SAFETY: WebKit passes valid objects or null.
                    let outcome = unsafe { script_outcome(value.as_ref(), error.as_ref()) };
                    done.send(outcome).ok();
                });
            // SAFETY: main-thread call on a live web view; the handler is copied by WebKit.
            unsafe {
                self.webview
                    .callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
                        &NSString::from_str(&body),
                        None,
                        None,
                        &world,
                        Some(&completion_handler),
                    );
            }
            result
        }
    }

    impl WebKitEngine {
        fn place(&self) {
            if let Some(bounds) = self.bounds {
                let window_zoom = self.window_zoom;
                let bounds = bounds.map(|value| value * window_zoom);
                native_view::place_native_view(&self.webview, &self.parent, bounds);
            }
        }

        fn apply_page_zoom(&self) {
            let page_zoom = f64::from(self.zoom) * f64::from(self.window_zoom);
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.setPageZoom(page_zoom) };
        }

        /// AppKit keeps sending keys to a hidden or removed view that is first responder, so the
        /// page hands the keyboard back to GPUI's view, which then routes it to the focused item.
        fn give_up_keyboard_focus(&self) {
            let Some(window) = self.webview.window() else {
                return;
            };
            // In WebKit's fullscreen window the page keeps the keyboard: GPUI's window blurs the
            // view when that window becomes key, and its view isn't in that window to take keys.
            if Some(&window) != self.parent.window().as_ref() {
                return;
            }
            if page_has_focus(&self.webview) {
                window.makeFirstResponder(Some(&self.parent));
            }
        }
    }

    /// The content world Cheetah's own scripts run in, apart from the page's and from other
    /// clients'.
    const ISOLATED_WORLD_NAME: &str = "Cheetah";

    fn png_data(image: &NSImage) -> anyhow::Result<Vec<u8>> {
        let tiff = image
            .TIFFRepresentation()
            .context("the screenshot has no image data")?;
        let bitmap = NSBitmapImageRep::imageRepWithData(&tiff)
            .context("the screenshot's image data couldn't be read")?;
        // SAFETY: an empty dictionary of properties is valid for every file type.
        let png = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &objc2_foundation::NSDictionary::new(),
            )
        }
        .context("the screenshot couldn't be made a PNG")?;
        Ok(png.to_vec())
    }

    fn script_outcome(
        value: Option<&AnyObject>,
        error: Option<&NSError>,
    ) -> anyhow::Result<serde_json::Value> {
        if let Some(error) = error {
            // A script's exception carries its message in the error's user info.
            let message = error
                .userInfo()
                .objectForKey(&NSString::from_str("WKJavaScriptExceptionMessage"))
                .and_then(|message| message.downcast::<NSString>().ok())
                .map(|message| message.to_string())
                .unwrap_or_else(|| error.localizedDescription().to_string());
            anyhow::bail!("{message}");
        }
        let Some(json) = value.and_then(|value| value.downcast_ref::<NSString>()) else {
            return Ok(serde_json::Value::Null);
        };
        Ok(serde_json::from_str(&json.to_string())?)
    }

    impl Drop for WebKitEngine {
        fn drop(&mut self) {
            // SAFETY: the same observer and key paths that `new` added.
            unsafe {
                for key_path in WEBVIEW_KEY_PATHS {
                    self.webview
                        .removeObserver_forKeyPath(&self.observer, &NSString::from_str(key_path));
                }
                if let Some(window) = &self.observed_window {
                    window.removeObserver_forKeyPath(
                        &self.observer,
                        &NSString::from_str(WINDOW_KEY_PATH),
                    );
                }
            }
            if let Some(inspector) = &self.inspector {
                inspector.close();
            }
            self.give_up_keyboard_focus();
            self.webview.removeFromSuperview();
        }
    }
}
