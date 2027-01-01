use editor::Editor;
use extension_host::ExtensionStore;
use gpui::{AppContext as _, DismissEvent, Entity, EventEmitter, Focusable, WeakEntity};
use i18n::t;
use ui::{Label, LabelSize, prelude::*};
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

/// Asks for the URL of an extension archive, such as a GitHub release's asset, and installs it.
pub struct InstallFromUrlModal {
    editor: Entity<Editor>,
    workspace: WeakEntity<Workspace>,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for InstallFromUrlModal {}
impl ModalView for InstallFromUrlModal {}

impl Focusable for InstallFromUrlModal {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl InstallFromUrlModal {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(
                "https://github.com/…/releases/download/…/extension.tar.gz",
                window,
                cx,
            );
            editor
        });
        Self {
            editor,
            workspace,
            error: None,
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.editor.read(cx).text(cx).trim().to_string();
        if text.is_empty() {
            cx.emit(DismissEvent);
            return;
        }
        let url = match url::Url::parse(&text) {
            Ok(url) if matches!(url.scheme(), "https" | "http") => url,
            Ok(_) => {
                self.error = Some(t!("Give an http or https address."));
                cx.notify();
                return;
            }
            Err(error) => {
                self.error = Some(t!("Invalid URL: {error}", error = error));
                cx.notify();
                return;
            }
        };
        let install = ExtensionStore::global(cx)
            .update(cx, |store, cx| store.install_extension_from_url(url, cx));
        let workspace = self.workspace.clone();
        cx.spawn(async move |_, cx| {
            let message = match install.await {
                Ok(id) => t!("Installed the extension {id}.", id = id).to_string(),
                Err(error) => {
                    log::error!("Failed to install an extension from a URL: {error:#}");
                    t!(
                        "Failed to install the extension: {error}",
                        error = format!("{error:#}")
                    )
                    .to_string()
                }
            };
            workspace
                .update(cx, |workspace, cx| {
                    struct InstallFromUrl;
                    workspace.show_toast(
                        Toast::new(NotificationId::unique::<InstallFromUrl>(), message),
                        cx,
                    );
                })
                .ok();
        })
        .detach();
        cx.emit(DismissEvent);
    }
}

impl Render for InstallFromUrlModal {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("InstallFromUrlModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .elevation_3(cx)
            .w_96()
            .overflow_hidden()
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.editor.clone()),
            )
            .child(
                h_flex()
                    .bg(cx.theme().colors().editor_background)
                    .w_full()
                    .p_2()
                    .child(match self.error.clone() {
                        Some(error) => Label::new(error).size(LabelSize::Small).color(Color::Error),
                        None => Label::new(t!(
                            "Paste the address of an extension archive, such as a GitHub release's."
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    }),
            )
    }
}
