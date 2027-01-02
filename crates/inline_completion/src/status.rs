//! The status bar button shown while suggestions are on.

use gpui::{Subscription, prelude::*};
use i18n::t;
use settings::Settings as _;
use ui::{Tooltip, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView};

use crate::{InlineCompletionSettings, Toggle, server_entity, server_error};

pub struct InlineCompletionButton {
    _subscriptions: [Subscription; 2],
}

impl InlineCompletionButton {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let server = server_entity(cx);
        Self {
            _subscriptions: [
                cx.observe(&server, |_, _, cx| cx.notify()),
                cx.observe_global::<settings::SettingsStore>(|_, cx| cx.notify()),
            ],
        }
    }
}

impl Render for InlineCompletionButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !InlineCompletionSettings::get_global(cx).enabled {
            return div();
        }
        let error = server_error(cx);
        let color = if error.is_some() {
            Color::Error
        } else {
            Color::Default
        };
        let tooltip = match error {
            Some(error) => error.into(),
            None => t!("Suggestions are on. Click to turn them off."),
        };
        div().child(
            IconButton::new("inline-completion", IconName::Sparkle)
                .icon_size(IconSize::Small)
                .icon_color(color)
                .tooltip(Tooltip::text(tooltip))
                .on_click(|_, window, cx| window.dispatch_action(Box::new(Toggle), cx)),
        )
    }
}

impl StatusItemView for InlineCompletionButton {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Shown only while the `inline_completion` setting turns suggestions on.
        None
    }
}
