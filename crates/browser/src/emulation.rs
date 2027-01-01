//! Showing a page as a phone or tablet would: at the device's viewport size, scaled down to fit
//! the tab, and with its browser's user agent.

use std::sync::Arc;

use gpui::{
    App, AppContext as _, Bounds, Context, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, Pixels, Task, WeakEntity, Window, point, px, size,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::{ModalView, Workspace};

use crate::BrowserView;

const IOS_USER_AGENT: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const IPADOS_USER_AGENT: &str = "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
const ANDROID_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36";

/// A device whose viewport a tab can take, in CSS pixels.
#[derive(Debug, PartialEq)]
pub struct Device {
    pub name: &'static str,
    pub width: f32,
    pub height: f32,
    pub user_agent: Option<&'static str>,
}

pub const DEVICES: &[Device] = &[
    Device {
        name: "iPhone SE",
        width: 375.,
        height: 667.,
        user_agent: Some(IOS_USER_AGENT),
    },
    Device {
        name: "iPhone 16",
        width: 393.,
        height: 852.,
        user_agent: Some(IOS_USER_AGENT),
    },
    Device {
        name: "iPhone 16 Pro Max",
        width: 440.,
        height: 956.,
        user_agent: Some(IOS_USER_AGENT),
    },
    Device {
        name: "Pixel 9",
        width: 412.,
        height: 923.,
        user_agent: Some(ANDROID_USER_AGENT),
    },
    Device {
        name: "iPad mini",
        width: 744.,
        height: 1133.,
        user_agent: Some(IPADOS_USER_AGENT),
    },
    Device {
        name: "iPad Air",
        width: 820.,
        height: 1180.,
        user_agent: Some(IPADOS_USER_AGENT),
    },
    Device {
        name: "Laptop",
        width: 1280.,
        height: 800.,
        user_agent: None,
    },
];

/// Where a page emulating `device` goes in `bounds`: the device's size, shrunk to fit and
/// centred, and how much it was shrunk, which the page's zoom takes on so that its CSS
/// viewport stays the device's.
pub(crate) fn device_frame(
    bounds: Bounds<Pixels>,
    device: Option<&Device>,
) -> (Bounds<Pixels>, f32) {
    let Some(device) = device else {
        return (bounds, 1.);
    };
    let available_width = f32::from(bounds.size.width);
    let available_height = f32::from(bounds.size.height);
    let scale = (available_width / device.width)
        .min(available_height / device.height)
        .min(1.);
    if !scale.is_finite() || scale <= 0. {
        return (bounds, 1.);
    }
    // WebKit lays the page out in whole points, so the frame's width is whole and the zoom
    // follows from it, which keeps the CSS viewport exactly the device's width.
    let width = (device.width * scale).floor().max(1.);
    let scale = width / device.width;
    let height = (device.height * scale)
        .round()
        .min(available_height.floor());
    let frame = Bounds {
        origin: point(
            bounds.origin.x + px((available_width - width) / 2.),
            bounds.origin.y + px((available_height - height) / 2.),
        ),
        size: size(px(width), px(height)),
    };
    (frame, scale)
}

pub(crate) fn toggle_modal(
    view: WeakEntity<BrowserView>,
    current: Option<&'static Device>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = DevicesDelegate {
            modal: cx.entity().downgrade(),
            view,
            matches: Vec::new(),
            selected_index: 0,
            current,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.refresh(window, cx);
            picker
        });
        DevicesModal { picker }
    });
}

pub(crate) struct DevicesModal {
    picker: Entity<Picker<DevicesDelegate>>,
}

impl Render for DevicesModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(26.)).child(self.picker.clone())
    }
}

impl Focusable for DevicesModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for DevicesModal {}
impl ModalView for DevicesModal {}

pub(crate) struct DevicesDelegate {
    modal: WeakEntity<DevicesModal>,
    view: WeakEntity<BrowserView>,
    /// `None` for the entry that stops emulating.
    matches: Vec<Option<&'static Device>>,
    selected_index: usize,
    current: Option<&'static Device>,
}

impl PickerDelegate for DevicesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "emulated devices"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Show the page as…").as_ref().into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let needle = query.to_lowercase();
        self.matches = std::iter::once(None)
            .chain(DEVICES.iter().map(Some))
            .filter(|device| match device {
                Some(device) => device.name.to_lowercase().contains(&needle),
                None => needle.is_empty(),
            })
            .collect();
        self.selected_index = self
            .matches
            .iter()
            .position(|device| *device == self.current)
            .unwrap_or(0);
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(device) = self.matches.get(self.selected_index).copied() else {
            return;
        };
        self.view
            .update(cx, |view, cx| view.emulate(device, window, cx))
            .ok();
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let device = self.matches.get(index)?;
        let (name, details): (SharedString, Option<SharedString>) = match device {
            Some(device) => (
                device.name.into(),
                Some(format!("{} × {}", device.width, device.height).into()),
            ),
            None => (t!("The Tab's Own Size"), None),
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    h_flex()
                        .w_full()
                        .gap_2()
                        .justify_between()
                        .child(Label::new(name))
                        .children(details.map(|details| {
                            Label::new(details)
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                        })),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_device_frame_fits_and_centres() {
        let bounds = Bounds {
            origin: point(px(10.), px(20.)),
            size: size(px(1000.), px(600.)),
        };
        assert_eq!(device_frame(bounds, None), (bounds, 1.));

        let laptop = DEVICES.iter().find(|device| device.name == "Laptop");
        let (frame, scale) = device_frame(bounds, laptop);
        assert_eq!(scale, 0.75);
        assert_eq!(frame.size, size(px(960.), px(600.)));
        assert_eq!(frame.origin, point(px(30.), px(20.)));

        let phone = DEVICES.iter().find(|device| device.name == "iPhone SE");
        let tall = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1000.), px(1000.)),
        };
        let (frame, scale) = device_frame(tall, phone);
        assert_eq!(scale, 1.);
        assert_eq!(frame.size, size(px(375.), px(667.)));
        assert_eq!(frame.origin, point(px(312.5), px(166.5)));
    }
}
