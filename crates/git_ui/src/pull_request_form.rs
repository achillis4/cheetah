//! The form that creates a pull request, or changes the title and description of one.

use editor::Editor;
use futures::future::LocalBoxFuture;
use gpui::{App, DismissEvent, Entity, EventEmitter, Focusable, Task, prelude::*};
use i18n::t;
use ui::{Checkbox, ToggleState, prelude::*};
use workspace::ModalView;

use crate::pull_request::PullRequestDetails;

/// Sends what the form holds. Its error is shown in the form, which stays open.
pub(crate) type Submit = Box<
    dyn Fn(
        PullRequestDetails,
        &mut Window,
        &mut App,
    ) -> LocalBoxFuture<'static, anyhow::Result<()>>,
>;

pub(crate) struct PullRequestForm {
    heading: SharedString,
    title: Entity<Editor>,
    description: Entity<Editor>,
    /// Only a new pull request has these.
    new: Option<NewFields>,
    submit: Submit,
    sending: Option<Task<()>>,
    error: Option<SharedString>,
}

struct NewFields {
    base: Entity<Editor>,
    reviewers: Entity<Editor>,
    draft: bool,
}

impl PullRequestForm {
    pub(crate) fn new(
        heading: SharedString,
        details: PullRequestDetails,
        is_new: bool,
        submit: Submit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut line = |text: String, placeholder: SharedString, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(&placeholder, window, cx);
                editor.set_text(text, window, cx);
                editor
            })
        };
        let title = line(details.title, t!("Title"), cx);
        let new = is_new.then(|| NewFields {
            base: line(details.base, t!("Base branch"), cx),
            reviewers: line(
                details.reviewers.join(", "),
                t!("Reviewers, separated by commas"),
                cx,
            ),
            draft: details.draft,
        });
        let description = cx.new(|cx| {
            let mut editor = Editor::auto_height(5, 15, window, cx);
            editor.set_placeholder_text(&t!("Description"), window, cx);
            editor.set_text(details.body, window, cx);
            editor
        });
        Self {
            heading,
            title,
            description,
            new,
            submit,
            sending: None,
            error: None,
        }
    }

    fn details(&self, cx: &App) -> PullRequestDetails {
        let text = |editor: &Entity<Editor>| editor.read(cx).text(cx).trim().to_string();
        let mut details = PullRequestDetails {
            title: text(&self.title),
            body: text(&self.description),
            ..Default::default()
        };
        if let Some(new) = &self.new {
            details.base = text(&new.base);
            details.draft = new.draft;
            details.reviewers = text(&new.reviewers)
                .split(',')
                .map(|reviewer| reviewer.trim().trim_start_matches('@').to_string())
                .filter(|reviewer| !reviewer.is_empty())
                .collect();
        }
        details
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending.is_some() {
            return;
        }
        let details = self.details(cx);
        if details.title.is_empty() {
            self.error = Some(t!("A pull request needs a title."));
            cx.notify();
            return;
        }
        self.error = None;
        let sent = (self.submit)(details, window, cx);
        self.sending = Some(cx.spawn(async move |this, cx| {
            let result = sent.await;
            this.update(cx, |this, cx| {
                this.sending = None;
                match result {
                    Ok(()) => cx.emit(DismissEvent),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

impl ModalView for PullRequestForm {}

impl EventEmitter<DismissEvent> for PullRequestForm {}

impl Focusable for PullRequestForm {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.title.focus_handle(cx)
    }
}

impl Render for PullRequestForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().colors().border_variant;
        let field = move |editor: &Entity<Editor>| {
            div()
                .px_2()
                .py_1()
                .border_1()
                .border_color(border)
                .rounded_sm()
                .child(editor.clone())
        };
        v_flex()
            .key_context("PullRequestForm")
            .on_action(
                cx.listener(|this, _: &menu::SecondaryConfirm, window, cx| this.send(window, cx)),
            )
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_3(cx)
            .w(rems(40.))
            .p_3()
            .gap_2()
            .child(Label::new(self.heading.clone()))
            .child(field(&self.title))
            .child(field(&self.description))
            .when_some(self.new.as_ref(), |this, new| {
                this.child(field(&new.base))
                    .child(field(&new.reviewers))
                    .child(
                        Checkbox::new(
                            "pull-request-draft",
                            if new.draft {
                                ToggleState::Selected
                            } else {
                                ToggleState::Unselected
                            },
                        )
                        .label(t!("Draft"))
                        .on_click(cx.listener(|this, state, _, cx| {
                            if let Some(new) = &mut this.new {
                                new.draft = *state == ToggleState::Selected;
                                cx.notify();
                            }
                        })),
                    )
            })
            .children(
                self.error
                    .clone()
                    .map(|error| Label::new(error).color(Color::Error)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new("cancel-pull-request", t!("Cancel"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new(
                            "submit-pull-request",
                            if self.new.is_some() {
                                t!("Create Pull Request")
                            } else {
                                t!("Save")
                            },
                        )
                        .style(ButtonStyle::Filled)
                        .disabled(self.sending.is_some())
                        .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use futures::FutureExt as _;
    use gpui::TestAppContext;

    use super::*;

    #[gpui::test]
    fn test_sending_the_form(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
        let sent = Rc::new(RefCell::new(Vec::new()));
        let submit: Submit = Box::new({
            let sent = sent.clone();
            move |details, _, _| {
                sent.borrow_mut().push(details);
                // GitHub refuses the first one.
                let refused = sent.borrow().len() == 1;
                async move {
                    anyhow::ensure!(!refused, "Validation Failed");
                    Ok(())
                }
                .boxed_local()
            }
        });
        let details = PullRequestDetails {
            base: "main".into(),
            ..Default::default()
        };
        let (form, cx) = cx.add_window_view(|window, cx| {
            PullRequestForm::new("New".into(), details, true, submit, window, cx)
        });
        let send = |cx: &mut gpui::VisualTestContext| {
            form.update_in(cx, |form, window, cx| form.send(window, cx));
            cx.run_until_parked();
        };

        send(cx);
        assert!(sent.borrow().is_empty(), "it has no title yet");

        form.update_in(cx, |form, window, cx| {
            form.title.update(cx, |editor, cx| {
                editor.set_text(" Add it ", window, cx);
            });
            if let Some(new) = &form.new {
                new.reviewers.update(cx, |editor, cx| {
                    editor.set_text("@one, two,", window, cx);
                });
            }
        });
        send(cx);
        assert_eq!(
            form.read_with(cx, |form, _| form.error.clone()),
            Some("Validation Failed".into())
        );
        send(cx);
        assert_eq!(form.read_with(cx, |form, _| form.error.clone()), None);
        assert_eq!(
            sent.borrow().last(),
            Some(&PullRequestDetails {
                title: "Add it".into(),
                base: "main".into(),
                reviewers: vec!["one".into(), "two".into()],
                ..Default::default()
            })
        );
    }
}
