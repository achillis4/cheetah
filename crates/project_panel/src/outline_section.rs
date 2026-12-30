use std::sync::Arc;

use db::kvp::KeyValueStore;
use gpui::{ClickEvent, Context, DragMoveEvent, Empty, Pixels, Task, Window};
use i18n::t;
use serde::{Deserialize, Serialize};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{SERIALIZATION_THROTTLE_TIME, dock::PanelHandle};

const OUTLINE_SECTION_KEY: &str = "ProjectPanelOutline";
const DEFAULT_HEIGHT: Pixels = px(240.);
const MIN_HEIGHT: Pixels = px(80.);
const MAX_HEIGHT: Pixels = px(800.);
const RESIZE_HANDLE_HEIGHT: Pixels = px(6.);

struct DraggedOutlineEdge;

#[derive(Serialize, Deserialize)]
struct SerializedOutlineSection {
    collapsed: bool,
    height: f32,
}

/// A section below the file tree that shows the outline panel, as VS Code's Explorer does.
pub(crate) struct OutlineSection {
    outline_panel: Arc<dyn PanelHandle>,
    collapsed: bool,
    height: Pixels,
    project_panel_active: bool,
    /// The outline panel only tracks the active editor while active, so it is kept active
    /// exactly while the section can be seen.
    outline_panel_active: bool,
    pending_serialization: Task<()>,
}

impl OutlineSection {
    pub(crate) fn new(
        outline_panel: Arc<dyn PanelHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let serialized = KeyValueStore::global(cx)
            .read_kvp(OUTLINE_SECTION_KEY)
            .log_err()
            .flatten()
            .and_then(|value| serde_json::from_str::<SerializedOutlineSection>(&value).log_err());
        let mut this = Self {
            outline_panel,
            collapsed: serialized.as_ref().is_none_or(|state| state.collapsed),
            height: serialized.map_or(DEFAULT_HEIGHT, |state| {
                px(state.height).clamp(MIN_HEIGHT, MAX_HEIGHT)
            }),
            project_panel_active: true,
            outline_panel_active: false,
            pending_serialization: Task::ready(()),
        };
        this.update_outline_panel_active(window, cx);
        this
    }

    pub(crate) fn set_project_panel_active(
        &mut self,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project_panel_active = active;
        self.update_outline_panel_active(window, cx);
    }

    pub(crate) fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.outline_panel
            .panel_focus_handle(cx)
            .contains_focused(window, cx)
    }

    pub(crate) fn expand_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_collapsed(false, window, cx);
        self.outline_panel
            .activation_focus_handle(cx)
            .focus(window, cx);
    }

    fn update_outline_panel_active(&mut self, window: &mut Window, cx: &mut App) {
        let active = self.project_panel_active && !self.collapsed;
        if active != self.outline_panel_active {
            self.outline_panel_active = active;
            self.outline_panel.set_active(active, window, cx);
        }
    }

    fn set_collapsed(&mut self, collapsed: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.collapsed = collapsed;
        self.update_outline_panel_active(window, cx);
        self.serialize(cx);
        cx.notify();
    }

    fn set_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        self.height = height.clamp(MIN_HEIGHT, MAX_HEIGHT);
        self.serialize(cx);
        cx.notify();
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        let store = KeyValueStore::global(cx);
        let state = SerializedOutlineSection {
            collapsed: self.collapsed,
            height: self.height.into(),
        };
        self.pending_serialization = cx.background_spawn({
            let timer = cx.background_executor().timer(SERIALIZATION_THROTTLE_TIME);
            async move {
                timer.await;
                if let Some(value) = serde_json::to_string(&state).log_err() {
                    store
                        .write_kvp(OUTLINE_SECTION_KEY.to_string(), value)
                        .await
                        .log_err();
                }
            }
        });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .id("outline-section-header")
            .debug_selector(|| "outline-section-header".into())
            .flex_none()
            .w_full()
            .h_7()
            .px_2()
            .gap_1()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .on_click(
                cx.listener(|this, _, window, cx| this.set_collapsed(!this.collapsed, window, cx)),
            )
            .child(
                Icon::new(if self.collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(IconSize::XSmall)
                .color(Color::Muted),
            )
            .child(
                Label::new(t!("Outline"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }

    fn render_resize_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("outline-section-resize-handle")
            .absolute()
            .top(-RESIZE_HANDLE_HEIGHT / 2.)
            .left_0()
            .w_full()
            .h(RESIZE_HANDLE_HEIGHT)
            .cursor_row_resize()
            .block_mouse_except_scroll()
            .on_drag(DraggedOutlineEdge, |_, _, _, cx| cx.new(|_| Empty))
            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                if event.click_count() >= 2 {
                    this.set_height(DEFAULT_HEIGHT, cx);
                }
                cx.stop_propagation();
            }))
    }
}

impl Render for OutlineSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("outline-section")
            .debug_selector(|| "outline-section".into())
            .relative()
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(self.render_header(cx))
            .when(!self.collapsed, |this| {
                // Shrinks with the Timeline section when both don't fit, so the
                // file tree above keeps its share.
                this.h(self.height)
                    .max_h(relative(0.8))
                    .flex_shrink_1()
                    .min_h(MIN_HEIGHT)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .overflow_hidden()
                            .child(self.outline_panel.to_any()),
                    )
                    .child(self.render_resize_handle(cx))
                    .on_drag_move(cx.listener(
                        |this, event: &DragMoveEvent<DraggedOutlineEdge>, _, cx| {
                            this.set_height(event.bounds.bottom() - event.event.position.y, cx);
                        },
                    ))
            })
    }
}
