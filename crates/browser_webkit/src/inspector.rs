//! WebKit's Web Inspector for a page, in a window of its own, through WebKit's private API
//! (`_WKInspector`). Each private call is checked with `respondsToSelector:` first: on a
//! WebKit without one of them, pages are still inspectable from Safari's Develop menu, as
//! before.
//!
//! WebKit would otherwise start the inspector attached to the page, splitting the page view's
//! superview, which is Cheetah's whole window. Pointing the inspector's attachment at a 1×1
//! hidden view makes WebKit decide it can't attach, so the inspector always opens in its own
//! window and its dock buttons are off.

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol as _, Sel};
use objc2::{MainThreadMarker, MainThreadOnly as _, msg_send, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_web_kit::{WKPreferences, WKWebView};

/// Adds "Inspect Element" to WebKit's context menu and lets the inspector open. Set before
/// the web view is created.
pub(crate) fn enable_developer_extras(preferences: &WKPreferences) {
    let selector = sel!(_setDeveloperExtrasEnabled:);
    if preferences.respondsToSelector(selector) {
        // SAFETY: the method exists, as checked, takes a BOOL and returns nothing.
        unsafe {
            let _: () = msg_send![preferences, _setDeveloperExtrasEnabled: Bool::YES];
        }
    }
}

fn inspector_selectors() -> [Sel; 5] {
    [
        sel!(show),
        sel!(close),
        sel!(isVisible),
        sel!(toggleElementSelection),
        sel!(isElementSelectionActive),
    ]
}

pub(crate) struct Inspector {
    inspector: Retained<NSObject>,
    /// The inspector's attachment view, too small to attach to.
    _attachment: Retained<NSView>,
}

impl Inspector {
    /// The inspector of `webview`, or `None` when this WebKit lacks a method it needs.
    pub(crate) fn new(webview: &WKWebView, main_thread: MainThreadMarker) -> Option<Self> {
        if !webview.respondsToSelector(sel!(_inspector))
            || !webview.respondsToSelector(sel!(_setInspectorAttachmentView:))
        {
            return None;
        }
        // SAFETY: the method exists, as checked, and returns the web view's `_WKInspector`.
        let inspector: Option<Retained<NSObject>> = unsafe { msg_send![webview, _inspector] };
        let inspector = inspector?;
        if !inspector_selectors()
            .iter()
            .all(|selector| inspector.respondsToSelector(*selector))
        {
            return None;
        }
        let attachment = NSView::initWithFrame(
            NSView::alloc(main_thread),
            NSRect::new(NSPoint::new(0., 0.), NSSize::new(1., 1.)),
        );
        attachment.setHidden(true);
        // SAFETY: main-thread calls on live views; the method exists, as checked, and takes a
        // view, which the web view keeps weakly, so this keeps it alive.
        unsafe {
            webview.addSubview(&attachment);
            let _: () = msg_send![webview, _setInspectorAttachmentView: &*attachment];
        }
        Some(Self {
            inspector,
            _attachment: attachment,
        })
    }

    fn flag(&self, selector: Sel) -> bool {
        let send: unsafe extern "C-unwind" fn(&AnyObject, Sel) -> Bool =
            // SAFETY: `objc_msgSend` called through a pointer of the method's type; the
            // methods read here, checked in `new`, take nothing and return a BOOL.
            unsafe { std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn()) };
        // SAFETY: as above.
        unsafe { send(&self.inspector, selector) }.as_bool()
    }

    fn send(&self, selector: Sel) {
        let send: unsafe extern "C-unwind" fn(&AnyObject, Sel) =
            // SAFETY: `objc_msgSend` called through a pointer of the method's type; the
            // methods sent here, checked in `new`, take nothing and return nothing.
            unsafe { std::mem::transmute(objc2::ffi::objc_msgSend as unsafe extern "C-unwind" fn()) };
        // SAFETY: as above.
        unsafe { send(&self.inspector, selector) }
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.flag(sel!(isVisible))
    }

    pub(crate) fn toggle(&self) {
        if self.is_visible() {
            self.send(sel!(close));
        } else {
            self.send(sel!(show));
        }
    }

    /// Shows the inspector with element selection on, so that the next click in the page
    /// shows that element.
    pub(crate) fn select_element(&self) {
        self.send(sel!(show));
        if !self.flag(sel!(isElementSelectionActive)) {
            self.send(sel!(toggleElementSelection));
        }
    }

    pub(crate) fn close(&self) {
        if self.is_visible() {
            self.send(sel!(close));
        }
    }
}
