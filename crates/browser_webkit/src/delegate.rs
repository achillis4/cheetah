//! The web view's delegate: WebKit asks it what to do about failed loads, crashed pages and,
//! later, popups, dialogs, uploads, downloads and logins. It turns those into the browser
//! crate's events and requests.

use browser::BrowserEvent;
use futures::channel::mpsc;
use objc2::{
    DefinedClass as _, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
};
use objc2_foundation::{NSError, NSObject, NSObjectProtocol, NSString};
use objc2_web_kit::{WKNavigation, WKNavigationDelegate, WKWebView};

/// `NSURLErrorDomain`'s code for a load that was stopped, by the user or by a newer load.
const URL_ERROR_CANCELLED: isize = -999;
/// `WebKitErrorDomain`'s code for a load that became a download or was refused by a policy.
const WEBKIT_ERROR_FRAME_LOAD_INTERRUPTED: isize = 102;

pub struct DelegateIvars {
    events: mpsc::UnboundedSender<BrowserEvent>,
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
);

impl PageDelegate {
    pub fn new(
        events: mpsc::UnboundedSender<BrowserEvent>,
        main_thread: MainThreadMarker,
    ) -> Retained<Self> {
        let this = Self::alloc(main_thread).set_ivars(DelegateIvars { events });
        // SAFETY: `NSObject`'s designated initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn send(&self, event: BrowserEvent) {
        self.ivars().events.unbounded_send(event).ok();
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
