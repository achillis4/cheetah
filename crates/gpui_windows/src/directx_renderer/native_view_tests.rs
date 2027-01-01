use std::{cell::Cell, rc::Rc};

use gpui::{DevicePixels, point};
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::Dxgi::IDXGIDevice,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        },
    },
    core::{IUnknown, Interface, w},
};

use super::{DirectComposition, NativeViewSlots};
use crate::directx_devices::DirectXDevices;

struct HiddenWindow(HWND);

impl HiddenWindow {
    fn new() -> Self {
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("native view test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                400,
                300,
                None,
                None,
                None,
                None,
            )
        }
        .expect("the window is created");
        Self(window)
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) }.expect("the window is destroyed");
    }
}

fn identity(visual: IUnknown) -> IUnknown {
    visual.cast().expect("a visual is an IUnknown")
}

#[test]
fn test_native_views_move_to_the_new_tree_after_a_lost_device() {
    let window = HiddenWindow::new();
    let devices = DirectXDevices::new().expect("Direct3D starts");
    let dxgi_device: IDXGIDevice = devices.device.cast().expect("a DXGI device");
    let slots = NativeViewSlots::default();

    let lost = DirectComposition::new(&dxgi_device, window.0).expect("DirectComposition starts");
    let view = lost
        .create_native_view_visual(&slots)
        .expect("a native view is made");
    view.set_origin(point(DevicePixels(12), DevicePixels(34)))
        .expect("the view is placed");
    let replaced = Rc::new(Cell::new(0));
    view.on_replaced(Box::new({
        let replaced = replaced.clone();
        move || replaced.set(replaced.get() + 1)
    }));
    let closed = lost
        .create_native_view_visual(&slots)
        .expect("a second native view is made");
    drop(closed);
    let old_visual = identity(view.visual());
    // A window has one composition target, so the old tree goes first, as after a lost device.
    drop(lost);

    let composition =
        DirectComposition::new(&dxgi_device, window.0).expect("DirectComposition starts again");
    composition
        .adopt_native_views(&slots)
        .expect("the views move to the new tree");
    assert_eq!(replaced.get(), 1, "the view's owner is told once");
    assert_ne!(identity(view.visual()), old_visual);
    assert_eq!(slots.borrow().len(), 1, "closed views are forgotten");

    // The view now lives in the new tree: it moves, commits, and opens siblings there.
    view.set_origin(point(DevicePixels(1), DevicePixels(2)))
        .expect("the view is placed in the new tree");
    let sibling = view.create_sibling().expect("a sibling is made");
    sibling.commit().expect("the sibling commits");
    assert_eq!(slots.borrow().len(), 2);
}
