//! The system WebKit engine for the browser item: a `WKWebView` placed over the item's content
//! area. WebKit ships with macOS and runs pages in its own processes, so this adds almost
//! nothing to Cheetah's size. Linux (WebKitGTK) and Windows (WebView2) would go through the
//! same trait; the `wry` crate wraps all three.

use anyhow::Result;
use browser::{BrowserEngine, BrowserEngineProvider, BrowserEvent};
use futures::channel::mpsc;
use gpui::{App, Window};

pub fn init(cx: &mut App) {
    browser::set_engine_provider(WebKitProvider, cx);
}

struct WebKitProvider;

impl BrowserEngineProvider for WebKitProvider {
    fn name(&self) -> &'static str {
        "WebKit"
    }

    fn create(
        &self,
        events: mpsc::UnboundedSender<BrowserEvent>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Box<dyn BrowserEngine>> {
        #[cfg(target_os = "macos")]
        {
            Ok(Box::new(macos::WebKitEngine::new(events, window, cx)?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (events, window, cx);
            Err(anyhow::anyhow!("the WebKit engine is only built for macOS"))
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::time::Duration;

    use anyhow::{Context as _, Result};
    use browser::{BrowserEngine, BrowserEvent, native_view};
    use futures::channel::mpsc;
    use gpui::{App, Bounds, Pixels, Task, Window};
    use objc2::{MainThreadMarker, MainThreadOnly as _, rc::Retained};
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSRect, NSString, NSURL, NSURLRequest};
    use objc2_web_kit::{WKWebView, WKWebViewConfiguration};

    /// How often the page's title, URL and load state are read. KVO or a navigation delegate
    /// would report them as they change; reading them is enough for this integration.
    const STATE_INTERVAL: Duration = Duration::from_millis(250);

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

    pub struct WebKitEngine {
        webview: Retained<WKWebView>,
        parent: Retained<NSView>,
        _state_task: Task<()>,
    }

    impl WebKitEngine {
        pub fn new(
            events: mpsc::UnboundedSender<BrowserEvent>,
            window: &mut Window,
            cx: &mut App,
        ) -> Result<Self> {
            let main_thread = MainThreadMarker::new().context("not on the main thread")?;
            let parent =
                native_view::window_content_view(window).context("the window has no view")?;
            // SAFETY: created on the main thread with a fresh configuration.
            let webview = unsafe {
                let configuration = WKWebViewConfiguration::new(main_thread);
                // Off by default for embedded web views; WebKit then shows the element in a
                // fullscreen window of its own and puts the view back afterwards.
                configuration
                    .preferences()
                    .setElementFullscreenEnabled(true);
                WKWebView::initWithFrame_configuration(
                    WKWebView::alloc(main_thread),
                    NSRect::ZERO,
                    &configuration,
                )
            };
            webview.setHidden(true);

            let state_task = cx.spawn({
                let webview = webview.clone();
                async move |cx| {
                    let mut previous = PageState::default();
                    loop {
                        cx.background_executor().timer(STATE_INTERVAL).await;
                        let state = PageState::read(&webview);
                        state.send_changes(&previous, &events);
                        previous = state;
                    }
                }
            });

            Ok(Self {
                webview,
                parent,
                _state_task: state_task,
            })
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

        fn stop(&mut self) {
            // SAFETY: main-thread call on a live web view.
            unsafe { self.webview.stopLoading() };
        }

        fn set_bounds(&mut self, bounds: Bounds<Pixels>, _: &mut Window) {
            native_view::place_native_view(&self.webview, &self.parent, bounds);
        }

        fn shows_native_view(&self) -> bool {
            true
        }

        fn set_visible(&mut self, visible: bool) {
            if !visible {
                self.give_up_keyboard_focus();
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
    }

    impl WebKitEngine {
        /// AppKit keeps sending keys to a hidden or removed view that is first responder, so the
        /// page hands the keyboard back to GPUI's view, which then routes it to the focused item.
        fn give_up_keyboard_focus(&self) {
            let Some(window) = self.webview.window() else {
                return;
            };
            if page_has_focus(&self.webview) {
                window.makeFirstResponder(Some(&self.parent));
            }
        }
    }

    impl Drop for WebKitEngine {
        fn drop(&mut self) {
            self.give_up_keyboard_focus();
            self.webview.removeFromSuperview();
        }
    }
}
