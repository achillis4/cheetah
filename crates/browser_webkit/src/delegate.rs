//! The web view's delegate: WebKit asks it what to do about failed loads, crashed pages,
//! popups and, later, dialogs, uploads, downloads and logins. It turns those into the browser
//! crate's events and requests.

use block2::DynBlock;
use browser::{BrowserEvent, BrowserRequest, EngineChannels, EnginePage};
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
};
use objc2_app_kit::NSEventModifierFlags;
use objc2_foundation::{NSError, NSObject, NSObjectProtocol, NSString};
use objc2_web_kit::{
    WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate,
    WKNavigationType, WKUIDelegate, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
};

use crate::macos::{EngineContext, WebKitEngine};

/// `NSURLErrorDomain`'s code for a load that was stopped, by the user or by a newer load.
const URL_ERROR_CANCELLED: isize = -999;
/// `WebKitErrorDomain`'s code for a load that became a download or was refused by a policy.
const WEBKIT_ERROR_FRAME_LOAD_INTERRUPTED: isize = 102;

/// `WKNavigationAction.buttonNumber` for the middle mouse button.
const MIDDLE_BUTTON: isize = 2;

pub struct DelegateIvars {
    channels: EngineChannels,
    context: EngineContext,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `PageDelegate` does not implement
    // `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = DelegateIvars]
    pub struct PageDelegate;

    unsafe impl NSObjectProtocol for PageDelegate {}

    unsafe impl WKNavigationDelegate for PageDelegate {
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy_for_navigation_action(
            &self,
            _web_view: &WKWebView,
            action: &WKNavigationAction,
            decision_handler: &DynBlock<dyn Fn(WKNavigationActionPolicy)>,
        ) {
            // SAFETY: getters on the action WebKit passed, on the main thread.
            let new_tab_url = unsafe {
                let in_main_frame = action
                    .targetFrame()
                    .is_some_and(|frame| frame.isMainFrame());
                (action.navigationType() == WKNavigationType::LinkActivated
                    && in_main_frame
                    && opens_in_background(action))
                .then(|| action.request().URL())
                .flatten()
                .and_then(|url| url.absoluteString())
            };
            match new_tab_url {
                Some(url) => {
                    self.request(BrowserRequest::OpenInNewTab {
                        url: url.to_string(),
                        background: true,
                    });
                    decision_handler.call((WKNavigationActionPolicy::Cancel,));
                }
                None => decision_handler.call((WKNavigationActionPolicy::Allow,)),
            }
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional_navigation(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.load_failed(error);
        }

        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail_navigation(
            &self,
            _web_view: &WKWebView,
            _navigation: Option<&WKNavigation>,
            error: &NSError,
        ) {
            self.load_failed(error);
        }

        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn web_content_process_did_terminate(&self, _web_view: &WKWebView) {
            self.send(BrowserEvent::Crashed(
                "The page's process stopped, perhaps because it ran out of memory.".into(),
            ));
        }
    }

    unsafe impl WKUIDelegate for PageDelegate {
        /// Popups open as tabs. WebKit itself refuses `window.open` calls the user didn't
        /// cause, because `javaScriptCanOpenWindowsAutomatically` is off.
        #[unsafe(method_id(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:))]
        fn create_web_view(
            &self,
            _web_view: &WKWebView,
            configuration: &WKWebViewConfiguration,
            action: &WKNavigationAction,
            _window_features: &WKWindowFeatures,
        ) -> Option<Retained<WKWebView>> {
            let main_thread = self.mtm();
            let (channels, streams) = browser::engine_channels();
            let engine = WebKitEngine::build(
                configuration,
                self.ivars().context.clone(),
                channels,
                main_thread,
            );
            let webview = engine.webview.clone();
            self.request(BrowserRequest::NewPage {
                page: EnginePage {
                    engine: Box::new(engine),
                    streams,
                },
                background: opens_in_background(action),
            });
            Some(webview)
        }

        #[unsafe(method(webViewDidClose:))]
        fn web_view_did_close(&self, _web_view: &WKWebView) {
            self.send(BrowserEvent::CloseRequested);
        }
    }
);

/// Whether the user asked for a link in a background tab, with Cmd+click or a middle click.
fn opens_in_background(action: &WKNavigationAction) -> bool {
    // SAFETY: getters on the action WebKit passed, on the main thread.
    unsafe {
        action
            .modifierFlags()
            .contains(NSEventModifierFlags::Command)
            || action.buttonNumber() == MIDDLE_BUTTON
    }
}

impl PageDelegate {
    pub fn new(
        channels: EngineChannels,
        context: EngineContext,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(DelegateIvars { channels, context });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn send(&self, event: BrowserEvent) {
        self.ivars().channels.events.unbounded_send(event).ok();
    }

    fn request(&self, request: BrowserRequest) {
        self.ivars().channels.requests.unbounded_send(request).ok();
    }

    fn load_failed(&self, error: &NSError) {
        let domain = error.domain();
        let code = error.code();
        let stopped = (domain.to_string() == "NSURLErrorDomain" && code == URL_ERROR_CANCELLED)
            || (domain.to_string() == "WebKitErrorDomain"
                && code == WEBKIT_ERROR_FRAME_LOAD_INTERRUPTED);
        if stopped {
            return;
        }
        self.send(BrowserEvent::LoadFailed {
            url: failing_url(error).unwrap_or_default(),
            description: error.localizedDescription().to_string(),
        });
    }
}

fn failing_url(error: &NSError) -> Option<String> {
    let user_info = error.userInfo();
    let url = user_info.objectForKey(&NSString::from_str("NSErrorFailingURLStringKey"))?;
    let url = url.downcast::<NSString>().ok()?;
    Some(url.to_string())
}
