//! The web view's delegate: WebKit asks it what to do about failed loads, crashed pages,
//! popups and, later, dialogs, uploads, downloads and logins. It turns those into the browser
//! crate's events and requests.

use std::{cell::RefCell, collections::HashMap, ffi::c_void, path::PathBuf};

use block2::{DynBlock, RcBlock};
use browser::{BrowserEvent, BrowserRequest, EngineChannels, EnginePage, PermissionKind};
use core_foundation::base::TCFType as _;
use futures::channel::oneshot;
use gpui::ForegroundExecutor;
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, class, define_class,
    encode::{Encode, Encoding},
    msg_send,
    rc::Retained,
    runtime::{Bool, ProtocolObject},
};
use objc2_app_kit::NSEventModifierFlags;
use objc2_foundation::{
    NSArray, NSData, NSError, NSHTTPURLResponse, NSObject, NSObjectProtocol, NSString, NSURL,
    NSURLAuthenticationChallenge, NSURLAuthenticationMethodDefault,
    NSURLAuthenticationMethodHTTPBasic, NSURLAuthenticationMethodHTTPDigest,
    NSURLAuthenticationMethodServerTrust, NSURLCredential, NSURLCredentialPersistence,
    NSURLProtectionSpace, NSURLResponse, NSURLSessionAuthChallengeDisposition,
};
use objc2_web_kit::{
    WKDownload, WKDownloadDelegate, WKFrameInfo, WKMediaCaptureType, WKNavigation,
    WKNavigationAction, WKNavigationActionPolicy, WKNavigationDelegate, WKNavigationResponse,
    WKNavigationResponsePolicy, WKNavigationType, WKOpenPanelParameters, WKPermissionDecision,
    WKSecurityOrigin, WKUIDelegate, WKWebView, WKWebViewConfiguration, WKWindowFeatures,
};
use security_framework::trust::SecTrust;
use sha2::{Digest as _, Sha256};

use crate::macos::{EngineContext, WebKitEngine};

/// `NSURLErrorDomain`'s code for a load that was stopped, by the user or by a newer load.
const URL_ERROR_CANCELLED: isize = -999;
/// `WebKitErrorDomain`'s code for a load that became a download or was refused by a policy.
const WEBKIT_ERROR_FRAME_LOAD_INTERRUPTED: isize = 102;

/// How many times a refused user name and password are asked for again.
const MAX_CREDENTIAL_RETRIES: isize = 3;

/// A certificate, as the host it was presented for and the SHA-256 of its DER encoding.
type CertificateKey = (String, Vec<u8>);

type ChallengeHandler = RcBlock<dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential)>;

thread_local! {
    /// Certificates the user is being asked about, with the challenges waiting for the answer.
    /// A page opens several connections at once, and each one is challenged.
    static PENDING_CERTIFICATES: RefCell<HashMap<CertificateKey, Vec<oneshot::Sender<bool>>>> =
        RefCell::default();
}

/// A `SecTrustRef`, with the encoding the Objective-C runtime checks message arguments against.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct SecTrustPointer(*mut c_void);

// SAFETY: a pointer to the opaque `__SecTrust` struct, as `SecTrustRef` is declared.
unsafe impl Encode for SecTrustPointer {
    const ENCODING: Encoding = Encoding::Pointer(&Encoding::Struct("__SecTrust", &[]));
}

/// `WKNavigationAction.buttonNumber` for the middle mouse button.
const MIDDLE_BUTTON: isize = 2;

pub struct DelegateIvars {
    channels: EngineChannels,
    context: EngineContext,
    /// Whether the page is a web view, which keeps to its owner's files: links that leave them
    /// open in a browser tab.
    webview: bool,
    /// Downloads in progress, with where each is saved.
    downloads: RefCell<Vec<(Retained<WKDownload>, PathBuf)>>,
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
            // SAFETY: a getter on the action WebKit passed, on the main thread.
            if unsafe { action.shouldPerformDownload() } {
                decision_handler.call((WKNavigationActionPolicy::Download,));
                return;
            }
            if let Some(url) = self.url_leaving_webview(action) {
                self.request(BrowserRequest::OpenInNewTab {
                    url,
                    background: opens_in_background(action),
                });
                decision_handler.call((WKNavigationActionPolicy::Cancel,));
                return;
            }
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

        /// Responses the page can't show, or that the server marked as attachments, are saved.
        #[unsafe(method(webView:decidePolicyForNavigationResponse:decisionHandler:))]
        fn decide_policy_for_navigation_response(
            &self,
            _web_view: &WKWebView,
            response: &WKNavigationResponse,
            decision_handler: &DynBlock<dyn Fn(WKNavigationResponsePolicy)>,
        ) {
            // SAFETY: getters on the response WebKit passed, on the main thread.
            let download =
                unsafe { !response.canShowMIMEType() || is_attachment(&response.response()) };
            decision_handler.call((if download {
                WKNavigationResponsePolicy::Download
            } else {
                WKNavigationResponsePolicy::Allow
            },));
        }

        #[unsafe(method(webView:navigationAction:didBecomeDownload:))]
        fn navigation_action_did_become_download(
            &self,
            _web_view: &WKWebView,
            _action: &WKNavigationAction,
            download: &WKDownload,
        ) {
            self.adopt_download(download);
        }

        #[unsafe(method(webView:navigationResponse:didBecomeDownload:))]
        fn navigation_response_did_become_download(
            &self,
            _web_view: &WKWebView,
            _response: &WKNavigationResponse,
            download: &WKDownload,
        ) {
            self.adopt_download(download);
        }

        #[unsafe(method(webView:didReceiveAuthenticationChallenge:completionHandler:))]
        fn did_receive_authentication_challenge(
            &self,
            _web_view: &WKWebView,
            challenge: &NSURLAuthenticationChallenge,
            completion_handler: &DynBlock<
                dyn Fn(NSURLSessionAuthChallengeDisposition, *mut NSURLCredential),
            >,
        ) {
            let completion_handler = completion_handler.copy();
            let Some(space) = protection_space(challenge) else {
                completion_handler.call((
                    NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                    std::ptr::null_mut(),
                ));
                return;
            };
            let previous_failure_count = previous_failure_count(challenge);
            let method = space.authenticationMethod();
            // SAFETY: Foundation's constant strings.
            let (server_trust, login_methods) = unsafe {
                (
                    NSURLAuthenticationMethodServerTrust,
                    [
                        NSURLAuthenticationMethodDefault,
                        NSURLAuthenticationMethodHTTPBasic,
                        NSURLAuthenticationMethodHTTPDigest,
                    ],
                )
            };
            if method.isEqualToString(server_trust) {
                self.check_server_trust(&space, completion_handler);
            } else if login_methods
                .iter()
                .any(|login_method| method.isEqualToString(login_method))
                && previous_failure_count <= MAX_CREDENTIAL_RETRIES
            {
                self.ask_for_credentials(&space, previous_failure_count > 0, completion_handler);
            } else {
                completion_handler.call((
                    NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                    std::ptr::null_mut(),
                ));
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

    unsafe impl WKDownloadDelegate for PageDelegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide_destination(
            &self,
            download: &WKDownload,
            _response: &NSURLResponse,
            suggested_filename: &NSString,
            completion_handler: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let path = browser::download_path(&suggested_filename.to_string());
            self.ivars()
                .downloads
                .borrow_mut()
                .push((Retained::from(download), path.clone()));
            self.send(BrowserEvent::DownloadStarted { path: path.clone() });
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            completion_handler.call((Retained::as_ptr(&url).cast_mut(),));
        }

        #[unsafe(method(downloadDidFinish:))]
        fn download_did_finish(&self, download: &WKDownload) {
            self.finish_download(download, None);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn download_did_fail(
            &self,
            download: &WKDownload,
            error: &NSError,
            _resume_data: Option<&NSData>,
        ) {
            self.finish_download(download, Some(error.localizedDescription().to_string()));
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
            if self.ivars().webview {
                self.open_popup_in_tab(action);
                None
            } else {
                self.create_popup(configuration, action)
            }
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

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn request_media_capture_permission(
            &self,
            _web_view: &WKWebView,
            origin: &WKSecurityOrigin,
            _frame: &WKFrameInfo,
            capture_type: WKMediaCaptureType,
            decision_handler: &DynBlock<dyn Fn(WKPermissionDecision)>,
        ) {
            let kind = match capture_type {
                WKMediaCaptureType::Camera => PermissionKind::Camera,
                WKMediaCaptureType::Microphone => PermissionKind::Microphone,
                _ => PermissionKind::CameraAndMicrophone,
            };
            let origin = security_origin(origin);
            // The tab answers at once when the user has answered for the site before.
            let (done, answer) = oneshot::channel();
            self.request(BrowserRequest::Permission { origin, kind, done });
            let decision_handler = decision_handler.copy();
            self.executor()
                .spawn(async move {
                    let decision = if answer.await.unwrap_or(false) {
                        WKPermissionDecision::Grant
                    } else {
                        WKPermissionDecision::Deny
                    };
                    decision_handler.call((decision,));
                })
                .detach();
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

unsafe extern "C" {
    /// Available from macOS 12; the certificate accessors before it are deprecated.
    fn SecTrustCopyCertificateChain(
        trust: security_framework_sys::trust::SecTrustRef,
    ) -> core_foundation::array::CFArrayRef;
}

/// The SHA-256 of the server's own certificate, the first in its chain.
fn leaf_certificate_fingerprint(trust: &SecTrust) -> Vec<u8> {
    // SAFETY: a valid trust; the chain comes back retained, or null.
    let chain = unsafe { SecTrustCopyCertificateChain(trust.as_concrete_TypeRef()) };
    if chain.is_null() {
        return Vec::new();
    }
    // SAFETY: a retained `CFArray` of `SecCertificate`s, released when dropped.
    let chain = unsafe {
        core_foundation::array::CFArray::<security_framework::certificate::SecCertificate>::wrap_under_create_rule(chain)
    };
    chain
        .get(0)
        .map(|certificate| Sha256::digest(certificate.to_der()).to_vec())
        .unwrap_or_default()
}

/// Asks the user whether to accept a certificate, once for all the connections that present
/// it while the question is open.
async fn ask_about_certificate(
    key: CertificateKey,
    host: String,
    reason: String,
    requests: &futures::channel::mpsc::UnboundedSender<BrowserRequest>,
) -> bool {
    let (done, answer) = oneshot::channel();
    let already_asking = PENDING_CERTIFICATES.with(|pending| {
        let mut pending = pending.borrow_mut();
        let waiting = pending.entry(key.clone()).or_default();
        waiting.push(done);
        waiting.len() > 1
    });
    if !already_asking {
        let (done, user_answer) = oneshot::channel();
        let fingerprint = key.1.iter().map(|byte| format!("{byte:02x}")).collect();
        requests
            .unbounded_send(BrowserRequest::UntrustedCertificate {
                host,
                fingerprint,
                reason,
                done,
            })
            .ok();
        let accepted = user_answer.await.unwrap_or(false);
        let waiting = PENDING_CERTIFICATES
            .with(|pending| pending.borrow_mut().remove(&key))
            .unwrap_or_default();
        for waiter in waiting {
            waiter.send(accepted).ok();
        }
    }
    answer.await.unwrap_or(false)
}

/// Whether the server asked for the response to be saved instead of shown.
fn is_attachment(response: &NSURLResponse) -> bool {
    response
        .downcast_ref::<NSHTTPURLResponse>()
        .and_then(|response| {
            response.valueForHTTPHeaderField(&NSString::from_str("Content-Disposition"))
        })
        .is_some_and(|disposition| {
            disposition
                .to_string()
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("attachment")
        })
}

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
    // SAFETY: a getter on the frame WebKit passed, on the main thread.
    let origin = unsafe { frame.securityOrigin() };
    security_origin(&origin)
}

fn security_origin(origin: &WKSecurityOrigin) -> String {
    // SAFETY: getters on an origin WebKit passed, on the main thread.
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
        webview: bool,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(DelegateIvars {
            channels,
            context,
            webview,
            downloads: RefCell::default(),
        });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    /// A web view keeps to its owner's files, so its popups open in a browser tab instead.
    fn open_popup_in_tab(&self, action: &WKNavigationAction) {
        // SAFETY: getters on the action WebKit passed, on the main thread.
        let url = unsafe { action.request().URL() }.and_then(|url| url.absoluteString());
        if let Some(url) = url {
            self.request(BrowserRequest::OpenInNewTab {
                url: url.to_string(),
                background: opens_in_background(action),
            });
        }
    }

    /// A popup's page, which opens in a tab next to its opener.
    fn create_popup(
        &self,
        configuration: &WKWebViewConfiguration,
        action: &WKNavigationAction,
    ) -> Option<Retained<WKWebView>> {
        let main_thread = self.mtm();
        let (channels, streams) = browser::engine_channels();
        let engine = WebKitEngine::build(
            configuration,
            self.ivars().context.clone(),
            channels,
            false,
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

    /// For a web view, where a top-level navigation to somewhere other than its owner's files
    /// would go.
    fn url_leaving_webview(&self, action: &WKNavigationAction) -> Option<String> {
        if !self.ivars().webview {
            return None;
        }
        // SAFETY: getters on the action WebKit passed, on the main thread.
        let (in_main_frame, url) = unsafe {
            (
                action.targetFrame().is_none_or(|frame| frame.isMainFrame()),
                action.request().URL()?,
            )
        };
        let scheme = url.scheme().map(|scheme| scheme.to_string());
        if !in_main_frame || scheme.as_deref() == Some(browser::WEBVIEW_SCHEME) {
            return None;
        }
        if url.absoluteString()?.to_string() == "about:blank" {
            return None;
        }
        Some(url.absoluteString()?.to_string())
    }

    fn ask_for_credentials(
        &self,
        space: &NSURLProtectionSpace,
        retry: bool,
        completion_handler: ChallengeHandler,
    ) {
        let (done, answer) = oneshot::channel();
        self.request(BrowserRequest::Credentials {
            host: space.host().to_string(),
            realm: space.realm().map(|realm| realm.to_string()),
            retry,
            done,
        });
        answer_later(self.executor(), answer, None, move |credentials| {
            match credentials {
                Some((user, password)) => {
                    let credential = NSURLCredential::credentialWithUser_password_persistence(
                        &NSString::from_str(&user),
                        &NSString::from_str(&password),
                        NSURLCredentialPersistence::ForSession,
                    );
                    completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::UseCredential,
                        Retained::as_ptr(&credential).cast_mut(),
                    ));
                }
                // Going on without a login shows the page the server sends with its refusal.
                None => completion_handler.call((
                    NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                    std::ptr::null_mut(),
                )),
            }
        });
    }

    /// Lets WebKit handle trusted certificates as usual, and asks about the others.
    fn check_server_trust(
        &self,
        space: &NSURLProtectionSpace,
        completion_handler: ChallengeHandler,
    ) {
        // SAFETY: `serverTrust` returns a `SecTrustRef` the space keeps alive, or null.
        let pointer: SecTrustPointer = unsafe { msg_send![space, serverTrust] };
        if pointer.0.is_null() {
            completion_handler.call((
                NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                std::ptr::null_mut(),
            ));
            return;
        }
        // SAFETY: a valid `SecTrustRef`, retained for as long as the wrapper lives.
        let trust = unsafe { SecTrust::wrap_under_get_rule(pointer.0.cast()) };
        let host = space.host().to_string();
        let requests = self.ivars().channels.requests.clone();
        let background_executor = self.ivars().context.background_executor.clone();
        self.executor()
            .spawn(async move {
                // Evaluating trust can wait on the network, to check for revoked certificates.
                let (trust, evaluation, fingerprint) = background_executor
                    .spawn(async move {
                        let evaluation = trust
                            .evaluate_with_error()
                            .map_err(|error| error.description().to_string());
                        let fingerprint = leaf_certificate_fingerprint(&trust);
                        (trust, evaluation, fingerprint)
                    })
                    .await;
                let reason = match evaluation {
                    Ok(()) => {
                        completion_handler.call((
                            NSURLSessionAuthChallengeDisposition::PerformDefaultHandling,
                            std::ptr::null_mut(),
                        ));
                        return;
                    }
                    Err(reason) => reason,
                };
                // The tab answers at once for a certificate the user accepted before.
                let key = (host.clone(), fingerprint);
                if ask_about_certificate(key, host, reason, &requests).await {
                    let pointer = SecTrustPointer(trust.as_concrete_TypeRef().cast());
                    // SAFETY: `credentialForTrust:` takes a valid `SecTrustRef`.
                    let credential: Retained<NSURLCredential> =
                        unsafe { msg_send![class!(NSURLCredential), credentialForTrust: pointer] };
                    completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::UseCredential,
                        Retained::as_ptr(&credential).cast_mut(),
                    ));
                } else {
                    completion_handler.call((
                        NSURLSessionAuthChallengeDisposition::CancelAuthenticationChallenge,
                        std::ptr::null_mut(),
                    ));
                }
            })
            .detach();
    }

    fn adopt_download(&self, download: &WKDownload) {
        // SAFETY: the download keeps a weak reference to its delegate, which the engine
        // keeps alive.
        unsafe { download.setDelegate(Some(ProtocolObject::from_ref(self))) };
    }

    fn finish_download(&self, download: &WKDownload, error: Option<String>) {
        let mut downloads = self.ivars().downloads.borrow_mut();
        let Some(index) = downloads
            .iter()
            .position(|(candidate, _)| std::ptr::eq(&**candidate, download))
        else {
            return;
        };
        let (_, path) = downloads.remove(index);
        drop(downloads);
        self.send(BrowserEvent::DownloadFinished { path, error });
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

// WebKit's challenge (`WKNSURLAuthenticationChallenge`) forwards these messages to the challenge
// it wraps rather than implementing them. objc2's checks in debug builds look the method up on
// the class, find nothing and panic, so the two messages are sent without those checks.
fn protection_space(
    challenge: &NSURLAuthenticationChallenge,
) -> Option<Retained<NSURLProtectionSpace>> {
    // SAFETY: `protectionSpace` takes no arguments and returns an object, which is what the
    // function type says. `objc_msgSend` must be called through a function pointer of the
    // method's actual type.
    let space = unsafe {
        let send: unsafe extern "C-unwind" fn(
            &NSURLAuthenticationChallenge,
            objc2::runtime::Sel,
        ) -> *mut NSURLProtectionSpace =
            std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
        send(challenge, objc2::sel!(protectionSpace))
    };
    // SAFETY: the protection space is returned autoreleased, and retaining it keeps it alive.
    unsafe { Retained::retain(space) }
}

fn previous_failure_count(challenge: &NSURLAuthenticationChallenge) -> isize {
    // SAFETY: as in `protection_space`; `previousFailureCount` returns an `NSInteger`.
    unsafe {
        let send: unsafe extern "C-unwind" fn(
            &NSURLAuthenticationChallenge,
            objc2::runtime::Sel,
        ) -> isize = std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn());
        send(challenge, objc2::sel!(previousFailureCount))
    }
}
