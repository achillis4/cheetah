//! Helpers for engines that show a native view (WKWebView, a CEF browser view) over the
//! browser item's content area instead of handing frames to GPUI.

use gpui::{Bounds, Pixels, Window};
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The view GPUI draws the window into, which engine views are added to as subviews.
pub fn window_content_view(window: &Window) -> Option<Retained<NSView>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    let view = handle.ns_view.as_ptr().cast::<NSView>();
    // SAFETY: the handle points at the window's live NSView, which retaining keeps alive.
    unsafe { Retained::retain(view) }
}

/// Places `view` over `bounds`, given in GPUI window coordinates, adding it to `parent` first.
pub fn place_native_view(view: &NSView, parent: &NSView, bounds: Bounds<Pixels>) {
    // SAFETY: called on the main thread, where GPUI runs, with a live view.
    let superview = unsafe { view.superview() };
    let is_subview = superview.is_some_and(|superview| std::ptr::eq(&*superview, parent));
    if !is_subview {
        parent.addSubview(view);
    }

    let x = f64::from(f32::from(bounds.origin.x));
    let y = f64::from(f32::from(bounds.origin.y));
    let width = f64::from(f32::from(bounds.size.width));
    let height = f64::from(f32::from(bounds.size.height));
    // GPUI's coordinates start at the top left; an unflipped AppKit view's at the bottom left.
    let y = if parent.isFlipped() {
        y
    } else {
        parent.bounds().size.height - y - height
    };
    view.setFrame(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)));
}
