//! Helpers for engines that show a native view (such as a WKWebView) for the browser item
//! instead of handing frames to GPUI. The view goes below the window's GPUI view, which paints a
//! transparent hole over the content area, so GPUI's menus, popovers and modals draw over the
//! page and GPUI routes the hole's mouse events to it.

use gpui::{Bounds, Pixels, Window};
use objc2::rc::Retained;
use objc2_app_kit::{NSView, NSWindowOrderingMode};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The view GPUI draws the window into. Engine views are placed below it, in its superview.
pub fn window_content_view(window: &Window) -> Option<Retained<NSView>> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    let view = handle.ns_view.as_ptr().cast::<NSView>();
    // SAFETY: the handle points at the window's live NSView, which retaining keeps alive.
    unsafe { Retained::retain(view) }
}

/// Places `view` below `gpui_view` over `bounds`, given in GPUI window coordinates.
pub fn place_native_view(view: &NSView, gpui_view: &NSView, bounds: Bounds<Pixels>) {
    // SAFETY: called on the main thread, where GPUI runs, with live views.
    let (Some(container), current) = (unsafe { gpui_view.superview() }, unsafe {
        view.superview()
    }) else {
        return;
    };
    // The engine moved the view elsewhere, as WebKit does for an element in fullscreen; it
    // puts it back itself.
    if current.is_some() && view.window() != gpui_view.window() {
        return;
    }
    let in_container = current.is_some_and(|current| std::ptr::eq(&*current, &*container));
    if !in_container {
        container.addSubview_positioned_relativeTo(
            view,
            NSWindowOrderingMode::Below,
            Some(gpui_view),
        );
    }

    let x = f64::from(f32::from(bounds.origin.x));
    let y = f64::from(f32::from(bounds.origin.y));
    let width = f64::from(f32::from(bounds.size.width));
    let height = f64::from(f32::from(bounds.size.height));
    // GPUI's coordinates start at the top left; an unflipped AppKit view's at the bottom left.
    let y = if gpui_view.isFlipped() {
        y
    } else {
        gpui_view.bounds().size.height - y - height
    };
    let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(width, height));
    view.setFrame(container.convertRect_fromView(frame, Some(gpui_view)));
}
