use editor::Editor;
use gpui::{Context, Entity, FocusHandle, Focusable as _, Window};
use i18n::t;
use ui::{TintColor, prelude::*};
use util::truncate_and_trailoff;

use crate::BrowserView;

const MAX_MESSAGE_LENGTH: usize = 2000;

/// A question from a page, which waits for the answer.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptDialog {
    pub kind: ScriptDialogKind,
    /// The page or frame that asks.
    pub url: String,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScriptDialogKind {
    Alert,
    Confirm,
    Prompt {
        default_text: String,
    },
    /// The page has changes that would be lost.
    LeavePage {
        reloading: bool,
    },
    /// Not a question: the user tried to upload a folder, and the engine can't.
    FolderUploadUnsupported,
}

pub(crate) struct OpenDialog {
    dialog: ScriptDialog,
    input: Option<Entity<Editor>>,
    focus_handle: FocusHandle,
}

impl OpenDialog {
    fn title(&self) -> SharedString {
        match self.dialog.kind {
            ScriptDialogKind::LeavePage { reloading: true } => t!("Reload this page?"),
            ScriptDialogKind::LeavePage { reloading: false } => t!("Leave this page?"),
            ScriptDialogKind::FolderUploadUnsupported => t!("Folders can't be uploaded here"),
            _ => match site_name(&self.dialog.url) {
                Some(site) => t!("{site} says", site = site),
                None => t!("This page says"),
            },
        }
    }

    fn message(&self) -> SharedString {
        match self.dialog.kind {
            ScriptDialogKind::LeavePage { .. } => t!("Changes you made may not be saved."),
            ScriptDialogKind::FolderUploadUnsupported => {
                t!("Cheetah's browser can upload files, but not a whole folder.")
            }
            _ => truncate_and_trailoff(&self.dialog.message, MAX_MESSAGE_LENGTH).into(),
        }
    }

    fn accept_label(&self) -> SharedString {
        match self.dialog.kind {
            ScriptDialogKind::LeavePage { reloading: true } => t!("Reload"),
            ScriptDialogKind::LeavePage { reloading: false } => t!("Leave"),
            _ => t!("OK"),
        }
    }

    fn refuse_label(&self) -> Option<SharedString> {
        match self.dialog.kind {
            ScriptDialogKind::Alert | ScriptDialogKind::FolderUploadUnsupported => None,
            ScriptDialogKind::LeavePage { .. } => Some(t!("Stay")),
            _ => Some(t!("Cancel")),
        }
    }
}

/// The host and port of a page on the web.
pub(crate) fn site_name(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let host = url.host_str().filter(|host| !host.is_empty())?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

impl BrowserView {
    pub(crate) fn show_script_dialog(
        &mut self,
        dialog: ScriptDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The page would wait for a question nobody can see.
        if !self.shown {
            if let Some(engine) = self.engine.as_mut() {
                engine.answer_dialog(false, None);
            }
            return;
        }
        let input = if let ScriptDialogKind::Prompt { default_text } = &dialog.kind {
            Some(cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_text(default_text.as_str(), window, cx);
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor
            }))
        } else {
            None
        };
        let open_dialog = OpenDialog {
            dialog,
            input,
            focus_handle: cx.focus_handle(),
        };
        if self.focus_handle.contains_focused(window, cx) {
            let focus_handle = open_dialog.input.as_ref().map_or_else(
                || open_dialog.focus_handle.clone(),
                |input| input.focus_handle(cx),
            );
            window.focus(&focus_handle, cx);
        }
        self.script_dialog = Some(open_dialog);
        cx.notify();
    }

    pub(crate) fn answer_script_dialog(
        &mut self,
        accept: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(open_dialog) = self.close_script_dialog(window, cx) else {
            return;
        };
        let text = open_dialog
            .input
            .filter(|_| accept)
            .map(|input| input.read(cx).text(cx));
        if let Some(engine) = self.engine.as_mut() {
            engine.answer_dialog(accept, text);
        }
        // The address bar already shows where the user wanted to go.
        if !accept && matches!(open_dialog.dialog.kind, ScriptDialogKind::LeavePage { .. }) {
            self.show_url(open_dialog.dialog.url, window, cx);
        }
    }

    /// Takes the dialog off the screen without an answer, for when the page no longer waits.
    pub(crate) fn close_script_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<OpenDialog> {
        let open_dialog = self.script_dialog.take()?;
        if open_dialog.focus_handle.contains_focused(window, cx) {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
        Some(open_dialog)
    }

    pub(crate) fn render_script_dialog(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let open_dialog = self.script_dialog.as_ref()?;
        Some(
            div()
                .absolute()
                .inset_0()
                .occlude()
                .p_4()
                .flex()
                .justify_center()
                .items_start()
                .bg(gpui::black().opacity(0.3))
                .child(
                    v_flex()
                        .elevation_3(cx)
                        .track_focus(&open_dialog.focus_handle)
                        .key_context("BrowserDialog")
                        .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                            this.answer_script_dialog(true, window, cx)
                        }))
                        .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                            this.answer_script_dialog(false, window, cx)
                        }))
                        .w(rems(28.))
                        .max_w_full()
                        .max_h_full()
                        .p_3()
                        .gap_2()
                        .child(Label::new(open_dialog.title()))
                        .child(
                            div()
                                .id("browser-dialog-message")
                                .min_h_0()
                                .max_h(rems(20.))
                                .overflow_y_scroll()
                                .child(Label::new(open_dialog.message()).color(Color::Muted)),
                        )
                        .when_some(open_dialog.input.clone(), |this, input| {
                            this.child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().colors().border)
                                    .bg(cx.theme().colors().editor_background)
                                    .child(input),
                            )
                        })
                        .child(
                            h_flex()
                                .flex_none()
                                .justify_end()
                                .gap_1()
                                .when_some(open_dialog.refuse_label(), |this, label| {
                                    this.child(
                                        Button::new("browser-dialog-refuse", label).on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.answer_script_dialog(false, window, cx)
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    Button::new(
                                        "browser-dialog-accept",
                                        open_dialog.accept_label(),
                                    )
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.answer_script_dialog(true, window, cx)
                                        },
                                    )),
                                ),
                        ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dialogs_name_the_site() {
        let name = |url| site_name(url);
        assert_eq!(name("https://a.example/x?y").as_deref(), Some("a.example"));
        assert_eq!(name("http://[::1]:80/").as_deref(), Some("[::1]"));
        assert_eq!(
            name("http://localhost:3000/").as_deref(),
            Some("localhost:3000")
        );
        assert_eq!(name("file:///home/page.html"), None);
        assert_eq!(name("about:blank"), None);
    }
}
