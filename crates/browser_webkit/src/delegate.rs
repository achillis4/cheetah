//! The web view's delegate: WebKit asks it what to do about failed loads, crashed pages,
//! popups and, later, dialogs, uploads, downloads and logins. It turns those into the browser
//! crate's events and requests.

use block2::DynBlock;
use browser::{BrowserEvent, BrowserRequest, EngineChannels, EnginePage};
use futures::channel::oneshot;
use gpui::ForegroundExecutor;
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::Bool,
};
use objc2_app_kit::NSEventModifierFlags;
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString, NSURL};
use objc2_web_kit::{
    WKFrameInfo, WKNavigation, WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate,
    WKNavigationType, WKOpenPanelParameters, WKUIDelegate, WKWebView, WKWebViewConfiguration,
    WKWindowFeatures,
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

        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn run_alert_panel(
            &self,
            _web_view: &WKWebView,
            message: &NSString,
            frame: &WKFrameInfo,
            completion_handler: &DynBlock<dyn Fn()>,
        ) {
            let (done, answer) = oneshot::channel();
            self.request(BrowserRequest::Alert {
                origin: frame_origin(frame),
                message: message.to_string(),
                done,
            });
            let completion_handler = completion_handler.copy();
            answer_later(self.executor(), answer, (), move |()| {
                completion_handler.call(())
            });
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn run_confirm_panel(
            &self,
            _web_view: &WKWebView,
            message: &NSString,
            frame: &WKFrameInfo,
            completion_handler: &DynBlock<dyn Fn(Bool)>,
        ) {
            let (done, answer) = oneshot::channel();
            self.request(BrowserRequest::Confirm {
                origin: frame_origin(frame),
                message: message.to_string(),
                done,
            });
            let completion_handler = completion_handler.copy();
            answer_later(self.executor(), answer, false, move |accepted| {
                completion_handler.call((Bool::new(accepted),))
            });
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn run_text_input_panel(
            &self,
            _web_view: &WKWebView,
            prompt: &NSString,
            default_text: Option<&NSString>,
            frame: &WKFrameInfo,
            completion_handler: &DynBlock<dyn Fn(*mut NSString)>,
        ) {
            let (done, answer) = oneshot::channel();
            self.request(BrowserRequest::Prompt {
                origin: frame_origin(frame),
                message: prompt.to_string(),
                default_text: default_text
                    .map(|text| text.to_string())
                    .unwrap_or_default(),
                done,
            });
            let completion_handler = completion_handler.copy();
            answer_later(
                self.executor(),
                answer,
                None,
                move |text: Option<String>| {
                    let text = text.map(|text| NSString::from_str(&text));
                    let pointer = text.as_deref().map_or(std::ptr::null_mut(), |text| {
                        std::ptr::from_ref(text).cast_mut()
                    });
                    completion_handler.call((pointer,));
                },
            );
        }

        #[unsafe(method(webView:runOpenPanelWithParameters:initiatedByFrame:completionHandler:))]
        fn run_open_panel(
            &self,
            _web_view: &WKWebView,
            parameters: &WKOpenPanelParameters,
            _frame: &WKFrameInfo,
            completion_handler: &DynBlock<dyn Fn(*mut NSArray<NSURL>)>,
        ) {
            let (done, answer) = oneshot::channel();
            // SAFETY: getters on the parameters WebKit passed, on the main thread.
            let (multiple, directories) = unsafe {
                (
                    parameters.allowsMultipleSelection(),
                    parameters.allowsDirectories(),
                )
            };
            self.request(BrowserRequest::ChooseFiles {
                multiple,
                directories,
                done,
            });
            let completion_handler = completion_handler.copy();
            answer_later(self.executor(), answer, None, move |paths| {
                let urls = paths.map(|paths: Vec<std::path::PathBuf>| {
                    let urls = paths
                        .iter()
                        .map(|path| {
                            NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()))
                        })
                        .collect::<Vec<_>>();
                    NSArray::from_retained_slice(&urls)
                });
                let pointer = urls.as_deref().map_or(std::ptr::null_mut(), |urls| {
                    std::ptr::from_ref(urls).cast_mut()
                });
                completion_handler.call((pointer,));
            });
        }
    }
);

/// Calls a completion handler with the item's answer once it comes, or with `default` if the
/// request is dropped unanswered, as when its tab closes. WebKit raises an exception for a
/// completion handler that is released without being called.
fn answer_later<T: 'static>(
    executor: &ForegroundExecutor,
    answer: oneshot::Receiver<T>,
    default: T,
    call: impl FnOnce(T) + 'static,
) {
    executor
        .spawn(async move { call(answer.await.unwrap_or(default)) })
        .detach();
}

/// Who is asking, for the dialog's title: the frame's host, or its scheme for local pages.
fn frame_origin(frame: &WKFrameInfo) -> String {
    // SAFETY: getters on the frame WebKit passed, on the main thread.
    let origin = unsafe { frame.securityOrigin() };
    let host = unsafe { origin.host() }.to_string();
    if host.is_empty() {
        unsafe { origin.protocol() }.to_string()
    } else {
        host
    }
}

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

    fn executor(&self) -> &ForegroundExecutor {
        &self.ivars().context.foreground_executor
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
