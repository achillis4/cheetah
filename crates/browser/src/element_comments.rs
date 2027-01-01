//! Comments on a page's elements for the chat, like VS Code's element commenting mode: pick an
//! element, write a comment in a box by it, and a numbered pin marks it until the comments go
//! to the chat or the page changes.

use editor::Editor;
use gpui::{
    Anchor, AnyElement, Bounds, Context, Entity, Focusable as _, Pixels, Point, Task, Window,
    anchored, deferred, point, px, size,
};
use i18n::t;
use serde_json::Value;
use ui::{IconButton, IconName, Tooltip, prelude::*};
use util::ResultExt as _;

use crate::{BrowserView, CommentOnElements};

/// Outlines the element under the pointer until the user picks one, and describes it, with
/// where it is in the viewport.
pub const ELEMENT_PICKER: &str = include_str!("element_picker.js");

const PIN_SIZE: Pixels = px(20.);

const ELEMENT_TRACKER: &str = include_str!("element_tracker.js");

const STOP_PICKING: &str = r#"dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })); return null;"#;

/// A comment on one of the page's elements.
pub struct ElementComment {
    pub number: usize,
    /// What the element picker said about the element.
    pub element: Value,
    pub text: String,
    /// Where the element is, in the page's CSS pixels from the top left of the viewport, or
    /// `None` while it isn't in the page.
    pub(crate) rect: Option<Bounds<f32>>,
}

pub(crate) struct Draft {
    pub(crate) element: Value,
    rect: Bounds<f32>,
    editor: Entity<Editor>,
}

#[derive(Default)]
pub(crate) struct ElementComments {
    comments: Vec<ElementComment>,
    pub(crate) draft: Option<Draft>,
    /// Picking the next element to comment on, while the mode is on.
    picking: Option<Task<()>>,
    tracking: Option<Task<()>>,
    hovered: Option<usize>,
    next_number: usize,
    /// The address of the page the comments are on.
    pub(crate) url: Option<String>,
}

impl ElementComments {
    fn is_active(&self) -> bool {
        self.picking.is_some() || self.draft.is_some() || !self.comments.is_empty()
    }
}

fn rect_from(value: &Value) -> Option<Bounds<f32>> {
    let field = |name: &str| value.get(name)?.as_f64().map(|value| value as f32);
    Some(Bounds::new(
        point(field("x")?, field("y")?),
        size(field("width")?, field("height")?),
    ))
}

impl BrowserView {
    /// The comments on the page's elements, in the order they were made.
    pub fn element_comments(&self) -> &[ElementComment] {
        &self.element_comments.comments
    }

    /// Whether the tab is in the mode where clicking an element comments on it.
    pub fn is_commenting(&self) -> bool {
        self.element_comments.picking.is_some() || self.element_comments.draft.is_some()
    }

    pub(crate) fn toggle_commenting(
        &mut self,
        _: &CommentOnElements,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_commenting() {
            self.stop_commenting(cx);
        } else {
            self.pick_element_to_comment(window, cx);
        }
    }

    fn pick_element_to_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picked) = self.evaluate_isolated(ELEMENT_PICKER) else {
            return;
        };
        let comments = &mut self.element_comments;
        if comments.comments.is_empty() && comments.draft.is_none() {
            comments.url = Some(self.url.to_string());
        }
        self.focus_handle.focus(window, cx);
        self.element_comments.picking = Some(cx.spawn_in(window, async move |this, cx| {
            let picked = picked.await;
            this.update_in(cx, |this, window, cx| {
                this.element_comments.picking = None;
                match picked {
                    Ok(Ok(element)) if !element.is_null() => {
                        this.open_comment_box(element, window, cx)
                    }
                    // Escape in the page ends the mode.
                    _ => cx.notify(),
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn open_comment_box(&mut self, element: Value, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rect) = element.get("rect").and_then(rect_from) else {
            return;
        };
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(t!("Add a comment…").as_ref(), window, cx);
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        self.element_comments.draft = Some(Draft {
            element,
            rect,
            editor,
        });
        cx.notify();
    }

    fn add_drafted_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.element_comments.draft.take() else {
            return;
        };
        let text = draft.editor.read(cx).text(cx).trim().to_string();
        if !text.is_empty() {
            let comments = &mut self.element_comments;
            comments.next_number += 1;
            comments.comments.push(ElementComment {
                number: comments.next_number,
                element: draft.element,
                text,
                rect: Some(draft.rect),
            });
            self.track_commented_elements(window, cx);
        }
        // The mode stays on for the next element.
        self.pick_element_to_comment(window, cx);
    }

    fn cancel_drafted_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.element_comments.draft.take().is_some() {
            self.pick_element_to_comment(window, cx);
        }
    }

    /// Ends the mode. The comments made stay until they go to the chat.
    fn stop_commenting(&mut self, cx: &mut Context<Self>) {
        let comments = &mut self.element_comments;
        comments.draft = None;
        if comments.picking.take().is_some() {
            // The picker is waiting in the page, where Escape ends it. Its answer no longer
            // matters.
            drop(self.evaluate_isolated(STOP_PICKING));
        }
        cx.notify();
    }

    pub(crate) fn remove_element_comment(&mut self, number: usize, cx: &mut Context<Self>) {
        let comments = &mut self.element_comments;
        comments.comments.retain(|comment| comment.number != number);
        comments.hovered = None;
        if comments.comments.is_empty() {
            comments.tracking = None;
            comments.next_number = 0;
        }
        cx.notify();
    }

    /// Takes the comments to send them to the chat, which ends the mode and clears the pins.
    pub fn take_element_comments(&mut self, cx: &mut Context<Self>) -> Vec<ElementComment> {
        self.stop_commenting(cx);
        let comments = std::mem::take(&mut self.element_comments.comments);
        self.clear_element_comments(cx);
        comments
    }

    /// Forgets the comments and ends the mode, for a page that changed.
    pub(crate) fn clear_element_comments(&mut self, cx: &mut Context<Self>) {
        if self.element_comments.is_active() {
            self.element_comments = ElementComments::default();
            cx.notify();
        }
    }

    pub(crate) fn set_commented_element_rects(
        &mut self,
        rects: Vec<Option<Bounds<f32>>>,
        cx: &mut Context<Self>,
    ) {
        for (comment, rect) in self.element_comments.comments.iter_mut().zip(rects) {
            comment.rect = rect;
        }
        cx.notify();
    }

    /// Keeps the pins at their elements as the page scrolls, resizes or changes.
    fn track_commented_elements(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.element_comments.tracking.is_some() {
            return;
        }
        self.element_comments.tracking = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(Some(positions)) = this.update(cx, |this, _| {
                    let selectors = this
                        .element_comments
                        .comments
                        .iter()
                        .map(|comment| comment.element["selector"].clone())
                        .collect::<Vec<_>>();
                    if selectors.is_empty() {
                        return None;
                    }
                    let script = format!(
                        "const selectors = {};\n{ELEMENT_TRACKER}",
                        Value::Array(selectors)
                    );
                    this.evaluate_isolated(&script)
                }) else {
                    break;
                };
                // A page that went away, or failed the script, answers with something else.
                let Ok(Ok(Value::Array(positions))) = positions.await else {
                    break;
                };
                let rects = positions.iter().map(rect_from).collect();
                if this
                    .update(cx, |this, cx| this.set_commented_element_rects(rects, cx))
                    .is_err()
                {
                    break;
                }
            }
            this.update(cx, |this, _| this.element_comments.tracking = None)
                .ok();
        }));
    }

    /// A point of the page, in its CSS pixels, in the window.
    pub(crate) fn window_point(&self, page_point: Point<f32>) -> Option<Point<Pixels>> {
        let content = self.content_bounds?;
        let zoom = self.page_zoom();
        Some(content.origin + point(px(page_point.x * zoom), px(page_point.y * zoom)))
    }

    pub(crate) fn render_element_comments(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(content) = self.content_bounds else {
            return Vec::new();
        };
        let mut elements = Vec::new();
        if self.element_comments.draft.is_none() {
            for comment in &self.element_comments.comments {
                let Some(position) = comment.rect.and_then(|rect| self.window_point(rect.origin))
                else {
                    continue;
                };
                if !content.contains(&position) {
                    continue;
                }
                // Centered on the element's corner, so that it doesn't hide what the element
                // starts with.
                let position =
                    (position - point(PIN_SIZE / 2., PIN_SIZE / 2.)).max(&content.origin);
                elements.push(self.render_pin(comment, position, cx));
            }
        }
        if let Some(draft) = &self.element_comments.draft {
            let below = point(
                draft.rect.origin.x,
                draft.rect.origin.y + draft.rect.size.height,
            );
            if let Some(position) = self.window_point(below) {
                let position = position
                    .max(&content.origin)
                    .min(&(content.bottom_right() - point(px(300.), px(80.))).max(&content.origin));
                elements.push(self.render_comment_box(draft, position, cx));
            }
        }
        if self.element_comments.is_active() {
            elements.push(self.render_comments_bar(cx));
        }
        elements
    }

    fn render_pin(
        &self,
        comment: &ElementComment,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let number = comment.number;
        let hovered = self.element_comments.hovered == Some(number);
        let accent = cx.theme().colors().text_accent;
        deferred(
            anchored().position(position).anchor(Anchor::TopLeft).child(
                h_flex()
                    .id(("browser-comment-pin", number))
                    .items_start()
                    .gap_1()
                    .occlude()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let current = &mut this.element_comments.hovered;
                        if *hovered {
                            *current = Some(number);
                        } else if *current == Some(number) {
                            *current = None;
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(PIN_SIZE)
                            .rounded_full()
                            .bg(accent)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                Label::new(number.to_string())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Custom(gpui::white())),
                            ),
                    )
                    .when(hovered, |this| {
                        this.child(
                            h_flex()
                                .max_w(px(280.))
                                .gap_1()
                                .p_1()
                                .pl_2()
                                .rounded_md()
                                .bg(cx.theme().colors().elevated_surface_background)
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .shadow_md()
                                .child(Label::new(comment.text.clone()).size(LabelSize::Small))
                                .child(
                                    IconButton::new(
                                        ("browser-comment-remove", number),
                                        IconName::Close,
                                    )
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text(t!("Remove")))
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.remove_element_comment(number, cx)
                                        },
                                    )),
                                ),
                        )
                    }),
            ),
        )
        .with_priority(1)
        .into_any_element()
    }

    fn render_comment_box(
        &self,
        draft: &Draft,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        deferred(
            anchored().position(position).anchor(Anchor::TopLeft).child(
                v_flex()
                    .id("browser-comment-box")
                    .key_context("BrowserComment")
                    .w(px(300.))
                    .mt_1()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(cx.theme().colors().elevated_surface_background)
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .shadow_md()
                    .occlude()
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                        this.add_drafted_comment(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                        this.cancel_drafted_comment(window, cx)
                    }))
                    .child(
                        div()
                            .px_1()
                            .py_0p5()
                            .rounded_sm()
                            .bg(cx.theme().colors().editor_background)
                            .child(draft.editor.clone()),
                    )
                    .child(
                        Label::new(t!("Enter adds the comment, Escape cancels it."))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            ),
        )
        .with_priority(2)
        .into_any_element()
    }

    fn render_comments_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.element_comments.comments.len();
        let commenting = self.is_commenting();
        div()
            .absolute()
            .bottom_2()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                h_flex()
                    .id("browser-comments-bar")
                    .occlude()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(cx.theme().colors().elevated_surface_background)
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .shadow_md()
                    .child(
                        Label::new(if commenting {
                            t!("Click an element to comment on it, or Tab to one and press Enter.")
                        } else {
                            t!("Comments on this page")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .when(count > 0, |this| {
                        this.child(
                            Button::new(
                                "browser-comments-to-chat",
                                t!("Add to Chat ({count})", count = count),
                            )
                            .style(ButtonStyle::Filled)
                            .label_size(LabelSize::Small)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(crate::AddCommentsToChat), cx)
                            }),
                        )
                    })
                    .child(
                        Button::new(
                            "browser-comments-done",
                            if commenting {
                                t!("Done")
                            } else {
                                t!("Discard")
                            },
                        )
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.is_commenting() {
                                this.stop_commenting(cx);
                            } else {
                                this.clear_element_comments(cx);
                            }
                        })),
                    ),
            )
            .into_any_element()
    }
}
