use std::ops::Range;

use gpui::{
    Bounds, DismissEvent, DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, SharedString, Stateful,
    Subscription, Task, WeakEntity, canvas, linear_color_stop, linear_gradient, px, relative,
};
use i18n::t;
use language::{Buffer, range_from_lsp, range_to_lsp};
use lsp::LanguageServerId;
use multi_buffer::Anchor;
use project::{ColorPresentation, DocumentColor, InlayId};
use text::{Bias, ToPointUtf16 as _, TransactionId};
use ui::prelude::*;
use util::ResultExt as _;

use crate::Editor;

const AREA_HEIGHT: Pixels = px(150.);
const SHADES_WIDTH: Pixels = px(200.);
const STRIP_WIDTH: Pixels = px(18.);
const MARKER_SIZE: Pixels = px(10.);

pub(crate) struct ColorPickerPopover {
    pub(crate) picker: Entity<ColorPicker>,
    pub(crate) position: Anchor,
    _dismiss_subscription: Subscription,
}

/// Changes a color in the text, in the notation that the language server writes it in.
pub(crate) struct ColorPicker {
    target: ColorTarget,
    original_color: HsvColor,
    color: HsvColor,
    /// What the server wrote down, which can be behind `color`.
    presentations: Vec<ColorPresentation>,
    presentation_index: usize,
    area_bounds: [Bounds<Pixels>; 3],
    dragged_area: Option<Area>,
    first_transaction: Option<TransactionId>,
    update_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    _focus_out_subscription: Subscription,
}

#[derive(Clone)]
struct ColorTarget {
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    server_id: LanguageServerId,
    range: Range<Anchor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Area {
    Shades,
    Opacity,
    Hue,
}

/// Every part is between 0 and 1.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HsvColor {
    hue: f32,
    saturation: f32,
    value: f32,
    alpha: f32,
}

impl From<lsp::Color> for HsvColor {
    fn from(color: lsp::Color) -> Self {
        let max = color.red.max(color.green).max(color.blue);
        let delta = max - color.red.min(color.green).min(color.blue);
        let hue = if delta == 0. {
            0.
        } else if max == color.red {
            ((color.green - color.blue) / delta).rem_euclid(6.)
        } else if max == color.green {
            (color.blue - color.red) / delta + 2.
        } else {
            (color.red - color.green) / delta + 4.
        };
        Self {
            hue: hue / 6.,
            saturation: if max == 0. { 0. } else { delta / max },
            value: max,
            alpha: color.alpha,
        }
    }
}

impl From<HsvColor> for lsp::Color {
    fn from(color: HsvColor) -> Self {
        let channel = |offset: f32| {
            let position = (offset + color.hue * 6.) % 6.;
            let distance = position.min(4. - position).clamp(0., 1.);
            color.value - color.value * color.saturation * distance
        };
        Self {
            red: channel(5.),
            green: channel(3.),
            blue: channel(1.),
            alpha: color.alpha,
        }
    }
}

impl From<HsvColor> for Hsla {
    fn from(color: HsvColor) -> Self {
        let color = lsp::Color::from(color);
        Rgba {
            r: color.red,
            g: color.green,
            b: color.blue,
            a: color.alpha,
        }
        .into()
    }
}

impl ColorTarget {
    fn request_presentations(
        &self,
        color: lsp::Color,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<ColorPresentation>>> {
        let request = self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer.read(cx).snapshot(cx);
            let (buffer, range) =
                snapshot.anchor_range_to_buffer_anchor_range(self.range.clone())?;
            let range = range.start.to_point_utf16(buffer)..range.end.to_point_utf16(buffer);
            let lsp_store = editor.project.as_ref()?.read(cx).lsp_store();
            Some((range_to_lsp(range), lsp_store))
        });
        let Ok(Some((lsp_range, lsp_store))) = request else {
            return Task::ready(Ok(Vec::new()));
        };
        let lsp_range = match lsp_range {
            Ok(lsp_range) => lsp_range,
            Err(error) => return Task::ready(Err(error)),
        };
        let color = DocumentColor {
            lsp_range,
            color,
            resolved: false,
            color_presentations: Vec::new(),
        };
        let resolved = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.resolve_color_presentation(color, self.buffer.clone(), self.server_id, cx)
        });
        cx.background_spawn(async move { Ok(resolved.await?.color_presentations) })
    }
}

impl Editor {
    /// Returns whether there is a color that can be changed here.
    pub(crate) fn toggle_color_picker(
        &mut self,
        inlay_id: InlayId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.read_only(cx) {
            return false;
        }
        let Some((range, color)) = self
            .colors
            .as_ref()
            .and_then(|colors| colors.color_for_inlay(inlay_id))
        else {
            return false;
        };
        if self
            .color_picker
            .take()
            .is_some_and(|open| open.position == range.start)
        {
            window.focus(&self.focus_handle, cx);
            cx.notify();
            return true;
        }

        let snapshot = self.buffer.read(cx).snapshot(cx);
        let Some(buffer) = snapshot
            .anchor_to_buffer_anchor(range.start)
            .and_then(|(_, buffer)| self.buffer.read(cx).buffer(buffer.remote_id()))
        else {
            return false;
        };
        let server_id = self.project.as_ref().and_then(|project| {
            let lsp_store = project.read(cx).lsp_store();
            let buffer_id = buffer.read(cx).remote_id();
            lsp_store
                .read(cx)
                .server_for_document_color(buffer_id, &color)
        });
        let Some(server_id) = server_id else {
            return false;
        };
        let target = ColorTarget {
            editor: cx.weak_entity(),
            buffer,
            server_id,
            range,
        };
        self.color_picker_task = cx.spawn_in(window, async move |editor, cx| {
            let Ok(presentations) =
                cx.update(|_, cx| target.request_presentations(color.color, cx))
            else {
                return;
            };
            let Some(presentations) = presentations.await.log_err() else {
                return;
            };
            // Servers don't write down colors that only have a name, such as those of Tailwind.
            if presentations.is_empty() {
                return;
            }
            editor
                .update_in(cx, |editor, window, cx| {
                    editor.open_color_picker(target, color.color, presentations, window, cx)
                })
                .ok();
        });
        true
    }

    fn open_color_picker(
        &mut self,
        target: ColorTarget,
        color: lsp::Color,
        presentations: Vec<ColorPresentation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self
            .buffer
            .read(cx)
            .snapshot(cx)
            .text_for_range(target.range.clone())
            .collect::<String>();
        let position = target.range.start;
        let picker = cx.new(|cx| ColorPicker::new(target, &text, color, presentations, window, cx));
        let focus_handle = picker.focus_handle(cx);
        // It is only a part of the editor once it has been drawn.
        cx.on_next_frame(window, {
            let focus_handle = focus_handle.clone();
            move |_, window, cx| {
                cx.on_next_frame(window, move |_, window, cx| window.focus(&focus_handle, cx));
            }
        });
        let _dismiss_subscription = cx.subscribe_in(
            &picker,
            window,
            move |editor, _, _: &DismissEvent, window, cx| {
                editor.color_picker.take();
                if focus_handle.contains_focused(window, cx) {
                    window.focus(&editor.focus_handle, cx);
                }
                cx.notify();
            },
        );
        self.color_picker = Some(ColorPickerPopover {
            picker,
            position,
            _dismiss_subscription,
        });
        cx.notify();
    }
}

impl ColorPicker {
    fn new(
        target: ColorTarget,
        text: &str,
        color: lsp::Color,
        presentations: Vec<ColorPresentation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let _focus_out_subscription =
            cx.on_focus_out(&focus_handle, window, |_, _, _, cx| cx.emit(DismissEvent));
        Self {
            target,
            original_color: color.into(),
            color: color.into(),
            presentation_index: presentation_like(text, &presentations),
            presentations,
            area_bounds: Default::default(),
            dragged_area: None,
            first_transaction: None,
            update_task: None,
            focus_handle,
            _focus_out_subscription,
        }
    }

    fn drag_to(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(area) = self.dragged_area else {
            return;
        };
        let bounds = self.area_bounds[area as usize];
        if bounds.is_empty() {
            return;
        }
        let offset = position - bounds.origin;
        let across = (offset.x / bounds.size.width).clamp(0., 1.);
        let down = (offset.y / bounds.size.height).clamp(0., 1.);
        let mut color = self.color;
        match area {
            Area::Shades => {
                color.saturation = across;
                color.value = 1. - down;
            }
            Area::Opacity => color.alpha = ((1. - down) * 100.).round() / 100.,
            Area::Hue => color.hue = down,
        }
        self.set_color(color, window, cx);
    }

    fn set_color(&mut self, color: HsvColor, window: &mut Window, cx: &mut Context<Self>) {
        if self.color == color {
            return;
        }
        self.color = color;
        cx.notify();
        if self.update_task.is_some() {
            return;
        }
        self.update_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok((color, presentations)) = this.update(cx, |this, cx| {
                    let presentations = this.target.request_presentations(this.color.into(), cx);
                    (this.color, presentations)
                }) else {
                    return;
                };
                let presentations = presentations.await.log_err();
                let is_done = this.update_in(cx, |this, window, cx| {
                    if let Some(presentations) =
                        presentations.filter(|presentations| !presentations.is_empty())
                    {
                        this.presentations = presentations;
                        this.write_color(window, cx);
                    }
                    let is_done = this.color == color;
                    if is_done {
                        this.update_task = None;
                    }
                    is_done
                });
                if is_done.unwrap_or(true) {
                    return;
                }
            }
        }));
    }

    #[cfg(test)]
    pub(crate) fn set_color_for_test(
        &mut self,
        hue: f32,
        saturation: f32,
        value: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let color = HsvColor {
            hue,
            saturation,
            value,
            alpha: 1.,
        };
        self.set_color(color, window, cx);
    }

    pub(crate) fn show_next_presentation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.presentation_index = (self.presentation_index + 1) % self.presentations.len().max(1);
        self.write_color(window, cx);
    }

    fn write_color(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(presentation) = self
            .presentations
            .get(self.presentation_index)
            .or_else(|| self.presentations.first())
        else {
            return;
        };
        let text = match &presentation.text_edit {
            Some(edit) => edit.new_text.clone(),
            None => presentation.label.to_string(),
        };
        let buffer = self.target.buffer.read(cx).snapshot();
        let range = self.target.range.clone();
        let first_transaction = self.first_transaction;
        let transaction = self.target.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer.read(cx).snapshot(cx);
            let mut edits = vec![(range, text)];
            edits.extend(
                presentation
                    .additional_text_edits
                    .iter()
                    .filter_map(|edit| {
                        let range = range_from_lsp(edit.range);
                        let range = buffer.clip_point_utf16(range.start, Bias::Left)
                            ..buffer.clip_point_utf16(range.end, Bias::Right);
                        let range = snapshot.buffer_anchor_range_to_anchor_range(
                            buffer.anchor_range_outside(range),
                        )?;
                        Some((range, edit.new_text.clone()))
                    }),
            );
            let transaction = editor.transact(window, cx, |editor, _, cx| editor.edit(edits, cx));
            if let Some(first_transaction) = first_transaction {
                editor.buffer.update(cx, |buffer, cx| {
                    buffer.group_until_transaction(first_transaction, cx)
                });
            }
            transaction
        });
        if self.first_transaction.is_none() {
            self.first_transaction = transaction.ok().flatten();
        }
    }

    fn label(&self) -> SharedString {
        self.presentations
            .get(self.presentation_index)
            .or_else(|| self.presentations.first())
            .map(|presentation| presentation.label.clone())
            .unwrap_or_default()
    }

    fn render_area(&self, area: Area, cx: &mut Context<Self>) -> Stateful<Div> {
        let picker = cx.entity();
        div()
            .id(match area {
                Area::Shades => "shades",
                Area::Opacity => "opacity",
                Area::Hue => "hue",
            })
            .relative()
            .h(AREA_HEIGHT)
            .w(match area {
                Area::Shades => SHADES_WIDTH,
                Area::Opacity | Area::Hue => STRIP_WIDTH,
            })
            .cursor_crosshair()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    this.dragged_area = Some(area);
                    this.drag_to(event.position, window, cx);
                }),
            )
            .child(
                canvas(
                    move |bounds, _, cx| {
                        picker.update(cx, |this, _| this.area_bounds[area as usize] = bounds)
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
    }

    fn render_shades(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hue = Hsla::from(HsvColor {
            hue: self.color.hue,
            saturation: 1.,
            value: 1.,
            alpha: 1.,
        });
        let white = gpui::white();
        let black = gpui::black();
        let marker = MARKER_SIZE / 2.;
        self.render_area(Area::Shades, cx)
            .bg(hue)
            .child(div().absolute().size_full().bg(linear_gradient(
                90.,
                linear_color_stop(white, 0.),
                linear_color_stop(white.opacity(0.), 1.),
            )))
            .child(div().absolute().size_full().bg(linear_gradient(
                180.,
                linear_color_stop(black.opacity(0.), 0.),
                linear_color_stop(black, 1.),
            )))
            .child(
                div()
                    .absolute()
                    .left(SHADES_WIDTH * self.color.saturation - marker)
                    .top(AREA_HEIGHT * (1. - self.color.value) - marker)
                    .size(MARKER_SIZE)
                    .rounded_full()
                    .border_1()
                    .border_color(white)
                    .shadow_sm(),
            )
    }

    fn render_opacity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let color = Hsla::from(HsvColor {
            alpha: 1.,
            ..self.color
        });
        self.render_area(Area::Opacity, cx)
            .child(div().absolute().size_full().bg(linear_gradient(
                180.,
                linear_color_stop(color, 0.),
                linear_color_stop(color.opacity(0.), 1.),
            )))
            .child(render_strip_marker(1. - self.color.alpha))
    }

    fn render_hue(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let hue = |step: u8| {
            Hsla::from(HsvColor {
                hue: step as f32 / 6.,
                saturation: 1.,
                value: 1.,
                alpha: 1.,
            })
        };
        self.render_area(Area::Hue, cx)
            .child(v_flex().absolute().size_full().children((0..6).map(|step| {
                div().w_full().h(relative(1. / 6.)).bg(linear_gradient(
                    180.,
                    linear_color_stop(hue(step), 0.),
                    linear_color_stop(hue(step + 1), 1.),
                ))
            })))
            .child(render_strip_marker(self.color.hue))
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let color = lsp::Color::from(self.color);
        let brightness = 0.299 * color.red + 0.587 * color.green + 0.114 * color.blue;
        let text_color = if color.alpha < 0.7 {
            cx.theme().colors().text
        } else if brightness > 0.5 {
            gpui::black()
        } else {
            gpui::white()
        };
        h_flex()
            .h_8()
            .w_full()
            .child(
                h_flex()
                    .id("format")
                    .flex_1()
                    .h_full()
                    .justify_center()
                    .overflow_hidden()
                    .bg(Hsla::from(self.color))
                    .text_color(text_color)
                    .text_ui_sm(cx)
                    .cursor_pointer()
                    .tooltip(ui::Tooltip::text(t!(
                        "Click to toggle color options (rgb/hsl/hex)"
                    )))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.show_next_presentation(window, cx);
                    }))
                    .child(self.label()),
            )
            .child(
                div()
                    .id("original")
                    .h_full()
                    .w(STRIP_WIDTH * 2.)
                    .bg(Hsla::from(self.original_color))
                    .cursor_pointer()
                    .tooltip(ui::Tooltip::text(t!("Restore the original color")))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_color(this.original_color, window, cx);
                    })),
            )
    }
}

/// The notation that `text` is written in.
fn presentation_like(text: &str, presentations: &[ColorPresentation]) -> usize {
    let notation = |text: &str| {
        if text.starts_with('#') {
            "#".to_string()
        } else {
            text.split('(').next().unwrap_or_default().to_lowercase()
        }
    };
    presentations
        .iter()
        .position(|presentation| presentation.label.eq_ignore_ascii_case(text))
        .or_else(|| {
            presentations
                .iter()
                .position(|presentation| notation(&presentation.label) == notation(text))
        })
        .unwrap_or(0)
}

fn render_strip_marker(position: f32) -> impl IntoElement {
    div()
        .absolute()
        .left(px(-2.))
        .top(AREA_HEIGHT * position - px(2.))
        .w(STRIP_WIDTH + px(4.))
        .h(px(4.))
        .border_1()
        .border_color(gpui::white())
        .shadow_sm()
}

impl EventEmitter<DismissEvent> for ColorPicker {}

impl Focusable for ColorPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ColorPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let picker = cx.weak_entity();
        v_flex()
            .id("color-picker")
            .key_context("menu")
            .track_focus(&self.focus_handle)
            .occlude()
            .elevation_2(cx)
            .overflow_hidden()
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|_, _: &menu::Confirm, _, cx| cx.emit(DismissEvent)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_header(cx))
            .child(
                h_flex()
                    .p_2()
                    .gap_2()
                    .child(self.render_shades(cx))
                    .child(self.render_opacity(cx))
                    .child(self.render_hue(cx)),
            )
            .when(self.dragged_area.is_some(), |this| {
                // The pointer can leave the area while it is dragged.
                this.child(
                    canvas(
                        |_, _, _| {},
                        move |_, _, window, _| {
                            window.on_mouse_event({
                                let picker = picker.clone();
                                move |event: &MouseMoveEvent, phase, window, cx| {
                                    if phase == DispatchPhase::Capture {
                                        picker
                                            .update(cx, |this, cx| {
                                                this.drag_to(event.position, window, cx)
                                            })
                                            .ok();
                                        cx.stop_propagation();
                                    }
                                }
                            });
                            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                                if phase == DispatchPhase::Capture {
                                    picker
                                        .update(cx, |this, cx| {
                                            this.dragged_area = None;
                                            cx.notify();
                                        })
                                        .ok();
                                }
                            });
                        },
                    )
                    .absolute()
                    .size_0(),
                )
            })
    }
}
