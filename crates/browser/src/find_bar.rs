use editor::{Editor, EditorEvent};
use gpui::{Context, Entity, Focusable as _, Subscription, Window};
use i18n::t;
use ui::{Tooltip, prelude::*};

use crate::{BrowserView, Find, FindNext, FindPrevious};

pub(crate) struct FindBar {
    editor: Entity<Editor>,
    /// The selected match, counted from 1, and how many there are.
    matches: Option<(usize, usize)>,
    _subscription: Subscription,
}

impl BrowserView {
    pub(crate) fn open_find_bar(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        // Developer tools have their own search for these keys.
        if self.is_dev_tools {
            cx.propagate();
            return;
        }
        // Without the engine's own search, the pane's search bar finds with the find script.
        // macOS reaches it through the Find menu item; other platforms have no menu bar.
        if !self.engine.as_ref().is_some_and(|engine| engine.can_find()) {
            window.dispatch_action(Box::new(wu_actions::buffer_search::Deploy::find()), cx);
            return;
        }
        let find_bar = self.find_bar.get_or_insert_with(|| {
            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(&t!("Find in page"), window, cx);
                editor
            });
            let subscription = cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    this.find(false, true, cx);
                }
            });
            FindBar {
                editor,
                matches: None,
                _subscription: subscription,
            }
        });
        let editor = find_bar.editor.clone();
        editor.update(cx, |editor, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx)
        });
        window.focus(&editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Looks for the text in the find bar, from the start of the page or from the selected match.
    pub(crate) fn find(&mut self, from_match: bool, forward: bool, cx: &mut Context<Self>) {
        let (Some(find_bar), Some(engine)) = (self.find_bar.as_mut(), self.engine.as_mut()) else {
            return;
        };
        let text = find_bar.editor.read(cx).text(cx);
        if text.is_empty() {
            find_bar.matches = None;
            engine.stop_finding();
        } else {
            engine.find(&text, from_match, forward);
        }
        cx.notify();
    }

    pub(crate) fn find_next(&mut self, _: &FindNext, _: &mut Window, cx: &mut Context<Self>) {
        self.find(true, true, cx);
    }

    pub(crate) fn find_previous(
        &mut self,
        _: &FindPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.find(true, false, cx);
    }

    pub(crate) fn show_matches(&mut self, selected: usize, count: usize) {
        if let Some(find_bar) = self.find_bar.as_mut() {
            find_bar.matches = Some((selected, count));
        }
    }

    fn close_find_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_bar = None;
        if let Some(engine) = self.engine.as_mut() {
            engine.stop_finding();
        }
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn render_find_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let find_bar = self.find_bar.as_ref()?;
        let has_matches = find_bar.matches.is_some_and(|(_, count)| count > 0);
        let status = find_bar.matches.map(|(selected, count)| {
            if count == 0 {
                Label::new(t!("No results")).color(Color::Error)
            } else {
                Label::new(t!(
                    "{selected} of {count}",
                    selected = selected,
                    count = count
                ))
                .color(Color::Muted)
            }
        });
        Some(
            h_flex()
                .key_context("BrowserFindBar")
                .flex_none()
                .w_full()
                .gap_1()
                .px_1()
                .pb_1()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                    this.find_next(&FindNext, window, cx)
                }))
                .on_action(
                    cx.listener(|this, _: &menu::Cancel, window, cx| {
                        this.close_find_bar(window, cx)
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .bg(cx.theme().colors().editor_background)
                        .child(find_bar.editor.clone()),
                )
                .children(status.map(|status| div().flex_none().px_1().child(status)))
                .child(
                    IconButton::new("browser-find-previous", IconName::ChevronUp)
                        .disabled(!has_matches)
                        .tooltip(Tooltip::for_action_title(
                            t!("Previous Match"),
                            &FindPrevious,
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.find_previous(&FindPrevious, window, cx)
                        })),
                )
                .child(
                    IconButton::new("browser-find-next", IconName::ChevronDown)
                        .disabled(!has_matches)
                        .tooltip(Tooltip::for_action_title(t!("Next Match"), &FindNext))
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.find_next(&FindNext, window, cx)
                            }),
                        ),
                )
                .child(
                    IconButton::new("browser-find-close", IconName::Close)
                        .tooltip(Tooltip::text(t!("Close")))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_find_bar(window, cx)),
                        ),
                ),
        )
    }
}
