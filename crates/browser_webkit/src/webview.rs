//! Web views on WebKit: the configuration that serves an owner's files, runs the bridge script
//! and carries messages, with the rules from `browser::WebviewOptions`.

use std::{cell::RefCell, collections::HashSet, sync::Arc};

use anyhow::{Context as _, Result};
use browser::{
    BrowserEvent, EngineChannels, WEBVIEW_SCHEME, WebviewBootstrap, WebviewOptions, parse_message,
};
use futures::channel::mpsc;
use gpui::{BackgroundExecutor, ForegroundExecutor};
use objc2::{
    AllocAnyThread as _, DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class,
    msg_send, rc::Retained, runtime::ProtocolObject,
};
use objc2_foundation::{
    NSData, NSDictionary, NSHTTPURLResponse, NSObject, NSObjectProtocol, NSString, NSUUID,
};
use objc2_web_kit::{
    WKScriptMessage, WKScriptMessageHandler, WKURLSchemeHandler, WKURLSchemeTask,
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebView,
    WKWebViewConfiguration, WKWebsiteDataStore,
};
use sha2::{Digest as _, Sha256};

/// The name pages post to, as `window.webkit.messageHandlers.cheetah`.
const MESSAGE_HANDLER_NAME: &str = "cheetah";
const HOST_POST: &str = "message => window.webkit.messageHandlers.cheetah.postMessage(message)";

/// The configuration for a web view, and the handlers it needs kept alive.
pub fn configuration(
    channels: &EngineChannels,
    options: &WebviewOptions,
    bootstrap: &WebviewBootstrap,
    foreground_executor: ForegroundExecutor,
    background_executor: BackgroundExecutor,
    main_thread: MainThreadMarker,
) -> Result<Retained<WKWebViewConfiguration>> {
    let scheme_handler = {
        let policy = options.content_security_policy();
        let options = options.clone();
        SchemeHandler::new(
            Arc::new(move |address: &str| options.read_file(address)),
            vec![
                ("Content-Security-Policy", policy),
                ("Cache-Control", "no-cache".to_string()),
            ],
            foreground_executor,
            background_executor,
            main_thread,
        )
    };
    let message_handler = MessageHandler::new(channels.events.clone(), main_thread);
    let identifier = data_store_identifier(&options.owner)?;
    // SAFETY: a fresh configuration, set up on the main thread. The configuration retains the
    // scheme handler and the content controller retains the message handler.
    unsafe {
        let configuration = WKWebViewConfiguration::new(main_thread);
        configuration.setURLSchemeHandler_forURLScheme(
            Some(ProtocolObject::from_ref(&*scheme_handler)),
            &NSString::from_str(WEBVIEW_SCHEME),
        );
        configuration.setWebsiteDataStore(&WKWebsiteDataStore::dataStoreForIdentifier(
            &identifier,
            main_thread,
        ));
        let controller = configuration.userContentController();
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
            WKUserScript::alloc(main_thread),
            &NSString::from_str(&bootstrap.script(HOST_POST)),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
        );
        controller.addUserScript(&script);
        controller.addScriptMessageHandler_name(
            ProtocolObject::from_ref(&*message_handler),
            &NSString::from_str(MESSAGE_HANDLER_NAME),
        );
        Ok(configuration)
    }
}

/// The data store an owner's web views share, apart from every other owner's and from browser
/// tabs. Derived from the owner, so the same owner gets the same store each time.
fn data_store_identifier(owner: &str) -> Result<Retained<NSUUID>> {
    store_identifier(&format!("{WEBVIEW_SCHEME}:{owner}"))
}

/// The identifier of the persistent data store named `name`: the same name gives the same
/// store in every run.
pub(crate) fn store_identifier(name: &str) -> Result<Retained<NSUUID>> {
    let digest = Sha256::digest(name.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // A name-based UUID: version 5, RFC 4122 variant.
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let text = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    NSUUID::initWithUUIDString(NSUUID::alloc(), &NSString::from_str(&text))
        .context("could not make the web view's data store identifier")
}

/// Answers a request for an address with its body and MIME type.
pub type Responder = Arc<dyn Fn(&str) -> Result<(Vec<u8>, &'static str)> + Send + Sync>;

pub struct SchemeHandlerIvars {
    respond: Responder,
    /// Sent with every response, besides its type.
    headers: Vec<(&'static str, String)>,
    foreground_executor: ForegroundExecutor,
    background_executor: BackgroundExecutor,
    /// Tasks WebKit hasn't stopped. Answering a stopped task raises an exception.
    running: RefCell<HashSet<usize>>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `SchemeHandler` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = SchemeHandlerIvars]
    pub struct SchemeHandler;

    unsafe impl NSObjectProtocol for SchemeHandler {}

    unsafe impl WKURLSchemeHandler for SchemeHandler {
        #[unsafe(method(webView:startURLSchemeTask:))]
        fn start_task(&self, _web_view: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            let key = task as *const _ as *const () as usize;
            self.ivars().running.borrow_mut().insert(key);
            let task: Retained<ProtocolObject<dyn WKURLSchemeTask>> = Retained::from(task);
            // SAFETY: getters on the task WebKit passed, on the main thread.
            let url = unsafe { task.request().URL() };
            let Some(url) = url else {
                self.ivars().running.borrow_mut().remove(&key);
                return;
            };
            let address = url.absoluteString().map(|address| address.to_string());
            let respond = self.ivars().respond.clone();
            let read = self.ivars().background_executor.spawn(async move {
                let address = address.context("the request has no address")?;
                respond(&address)
            });
            let this: Retained<Self> = Retained::from(self);
            self.ivars()
                .foreground_executor
                .spawn(async move {
                    let result = read.await;
                    if !this.ivars().running.borrow_mut().remove(&key) {
                        return;
                    }
                    let (status, body, mime) = match result {
                        Ok((body, mime)) => (200, body, mime),
                        Err(error) => {
                            log::debug!("web view request refused: {error:#}");
                            (
                                404,
                                format!("{error:#}").into_bytes(),
                                "text/plain; charset=utf-8",
                            )
                        }
                    };
                    let names = std::iter::once("Content-Type")
                        .chain(this.ivars().headers.iter().map(|(name, _)| *name))
                        .map(NSString::from_str)
                        .collect::<Vec<_>>();
                    let values = std::iter::once(NSString::from_str(mime))
                        .chain(
                            this.ivars()
                                .headers
                                .iter()
                                .map(|(_, value)| NSString::from_str(value)),
                        )
                        .collect::<Vec<_>>();
                    let names = names.iter().map(|name| &**name).collect::<Vec<_>>();
                    let headers = NSDictionary::from_retained_objects(&names, &values);
                    let response =
                        NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
                            NSHTTPURLResponse::alloc(),
                            &url,
                            status,
                            Some(&NSString::from_str("HTTP/1.1")),
                            Some(&headers),
                        );
                    let Some(response) = response else {
                        return;
                    };
                    // SAFETY: the task is still running, and these calls are made once each,
                    // in order, on the main thread.
                    unsafe {
                        task.didReceiveResponse(&response);
                        task.didReceiveData(&NSData::with_bytes(&body));
                        task.didFinish();
                    }
                })
                .detach();
        }

        #[unsafe(method(webView:stopURLSchemeTask:))]
        fn stop_task(&self, _web_view: &WKWebView, task: &ProtocolObject<dyn WKURLSchemeTask>) {
            let key = task as *const _ as *const () as usize;
            self.ivars().running.borrow_mut().remove(&key);
        }
    }
);

impl SchemeHandler {
    pub fn new(
        respond: Responder,
        headers: Vec<(&'static str, String)>,
        foreground_executor: ForegroundExecutor,
        background_executor: BackgroundExecutor,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(SchemeHandlerIvars {
            respond,
            headers,
            foreground_executor,
            background_executor,
            running: RefCell::default(),
        });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

pub struct MessageHandlerIvars {
    events: mpsc::UnboundedSender<BrowserEvent>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `MessageHandler` does not
    // implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = MessageHandlerIvars]
    pub struct MessageHandler;

    unsafe impl NSObjectProtocol for MessageHandler {}

    unsafe impl WKScriptMessageHandler for MessageHandler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive_message(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
        ) {
            // SAFETY: a getter on the message WebKit passed, on the main thread.
            let body = unsafe { message.body() };
            // The bridge sends JSON text; anything else came from the page calling the handler
            // itself.
            let Ok(text) = body.downcast::<NSString>() else {
                return;
            };
            if let Some(event) = parse_message(&text.to_string()) {
                self.ivars().events.unbounded_send(event).ok();
            }
        }
    }
);

impl MessageHandler {
    fn new(
        events: mpsc::UnboundedSender<BrowserEvent>,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(MessageHandlerIvars { events });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}
