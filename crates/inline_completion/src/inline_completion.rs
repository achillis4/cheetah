//! Suggestions shown as grey text at the cursor while typing, from a language server that
//! supports `textDocument/inlineCompletion`: GitHub Copilot's unless the settings name another.

mod protocol;
mod server;
mod status;
mod suggestion;

use std::{ops::Range, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use editor::{Addon, Editor, EditorEvent, Inlay, SelectionEffects};
use gpui::{
    App, ClipboardItem, Entity, KeyContext, PromptLevel, Subscription, Task, TaskExt as _, actions,
    prelude::*,
};
use i18n::t;
use language::ToPointUtf16 as _;
use multi_buffer::{MultiBufferOffset, ToOffset as _};
use project::InlayId;
use settings::{RegisterSetting, Settings};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::Workspace;

pub use status::InlineCompletionButton;

use server::Server;
use suggestion::Suggestion;

/// Typing pauses for this long before a suggestion is asked for.
const DEBOUNCE: Duration = Duration::from_millis(100);
/// Larger files aren't sent, as their whole text goes with every change.
const LARGEST_FILE: usize = 1024 * 1024;

actions!(
    inline_completion,
    [
        /// Accepts the suggestion shown at the cursor.
        Accept,
        /// Accepts the next word of the suggestion.
        AcceptWord,
        /// Hides the suggestion.
        Dismiss,
        /// Asks for a suggestion at the cursor.
        Trigger,
        /// Turns suggestions while typing on or off.
        Toggle,
        /// Signs in to GitHub Copilot.
        SignIn,
        /// Signs out of GitHub Copilot.
        SignOut,
    ]
);

#[derive(Debug, Default, Clone, RegisterSetting)]
pub struct InlineCompletionSettings {
    pub enabled: bool,
    /// A language server and its arguments; Copilot's if empty.
    pub command: Vec<String>,
}

impl Settings for InlineCompletionSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.inline_completion.clone().unwrap_or_default();
        Self {
            enabled: content.enabled.unwrap_or(false),
            command: content.command.unwrap_or_default(),
        }
    }
}

struct Shown {
    id: InlayId,
    cursor: usize,
    suggestion: Suggestion,
    command: Option<lsp::Command>,
}

#[derive(Default)]
struct CompletionAddon {
    shown: Option<Shown>,
    next_id: usize,
    request: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Addon for CompletionAddon {
    fn extend_key_context(&self, context: &mut KeyContext, _: &App) {
        if self.shown.is_some() {
            context.add("inline_completion");
        }
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

pub fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, window, cx| {
        if !editor.mode().is_full() {
            return;
        }
        if let Some(window) = window {
            attach(editor, window, cx);
        }
    })
    .detach();

    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &Toggle, _, cx| {
            let enabled = InlineCompletionSettings::get_global(cx).enabled;
            let fs = workspace.app_state().fs.clone();
            settings::update_settings_file(fs, cx, move |content, _| {
                content.inline_completion.get_or_insert_default().enabled = Some(!enabled);
            });
        });
        workspace.register_action(|workspace, _: &SignIn, window, cx| {
            sign_in(workspace, window, cx).detach_and_log_err(cx);
        });
        workspace.register_action(|workspace, _: &SignOut, window, cx| {
            sign_out(workspace, window, cx).detach_and_log_err(cx);
        });
    })
    .detach();

    let mut command = InlineCompletionSettings::get_global(cx).command.clone();
    cx.observe_global::<settings::SettingsStore>(move |cx| {
        let new = &InlineCompletionSettings::get_global(cx).command;
        if *new != command {
            command = new.clone();
            Server::global(cx).update(cx, |server, _| server.stop());
        }
    })
    .detach();
}

fn attach(editor: &mut Editor, window: &mut Window, cx: &mut Context<Editor>) {
    let handle = cx.entity().downgrade();
    let on = |run: fn(&mut Editor, &mut Window, &mut Context<Editor>)| {
        let handle = handle.clone();
        move |window: &mut Window, cx: &mut App| {
            handle
                .update(cx, |editor, cx| run(editor, window, cx))
                .log_err();
        }
    };
    let accept_all = on(|editor, window, cx| accept(editor, false, window, cx));
    let accept_word = on(|editor, window, cx| accept(editor, true, window, cx));
    let hide = on(|editor, _, cx| dismiss(editor, cx));
    let ask = on(|editor, window, cx| request(editor, true, window, cx));
    let subscriptions = vec![
        editor.register_action(move |_: &Accept, window, cx| accept_all(window, cx)),
        editor.register_action(move |_: &AcceptWord, window, cx| accept_word(window, cx)),
        editor.register_action(move |_: &Dismiss, window, cx| hide(window, cx)),
        editor.register_action(move |_: &Trigger, window, cx| ask(window, cx)),
        cx.subscribe_in(
            &cx.entity(),
            window,
            |editor, _, event: &EditorEvent, window, cx| match event {
                EditorEvent::BufferEdited => {
                    dismiss(editor, cx);
                    if InlineCompletionSettings::get_global(cx).enabled && editor.is_focused(window)
                    {
                        request(editor, false, window, cx);
                    }
                }
                EditorEvent::SelectionsChanged { .. } => {
                    let cursor = cursor(editor, cx);
                    let moved = editor
                        .addon::<CompletionAddon>()
                        .and_then(|addon| addon.shown.as_ref())
                        .is_some_and(|shown| cursor != Some(shown.cursor));
                    if moved {
                        dismiss(editor, cx);
                    }
                }
                EditorEvent::Blurred => dismiss(editor, cx),
                _ => {}
            },
        ),
    ];
    editor.register_addon(CompletionAddon {
        _subscriptions: subscriptions,
        ..CompletionAddon::default()
    });
}

/// Where the cursor is, if there is just one and nothing is selected.
fn cursor(editor: &Editor, cx: &App) -> Option<usize> {
    if editor.selections.count() != 1 {
        return None;
    }
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let selection = editor.selections.newest_anchor();
    let head = selection.head().to_offset(&snapshot);
    (head == selection.tail().to_offset(&snapshot)).then_some(head.0)
}

fn dismiss(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(shown) = editor
        .addon_mut::<CompletionAddon>()
        .and_then(|addon| addon.shown.take())
    else {
        return;
    };
    editor.splice_inlays(&[shown.id], Vec::new(), cx);
    cx.notify();
}

/// What the server needs to know of the editor, taken once typing has paused.
struct Question {
    uri: lsp::Uri,
    language_id: String,
    text: Arc<str>,
    cursor: usize,
    position: lsp::Position,
    tab_size: u32,
    insert_spaces: bool,
}

fn question(editor: &Editor, cx: &App) -> Option<Question> {
    let cursor = cursor(editor, cx)?;
    let buffer = editor.buffer().read(cx).as_singleton()?;
    let buffer = buffer.read(cx);
    let file = buffer.file()?;
    // Private files, such as `.env`, are never sent to a suggestion service.
    if file.is_private() || buffer.len() > LARGEST_FILE {
        return None;
    }
    let uri = lsp::Uri::from_file_path(file.as_local()?.abs_path(cx)).ok()?;
    let point = buffer.offset_to_point(cursor).to_point_utf16(buffer);
    let language = buffer.language().map(|language| language.lsp_id());
    let settings = language::language_settings::LanguageSettings::for_buffer(buffer, cx);
    Some(Question {
        uri,
        language_id: language.unwrap_or_else(|| "plaintext".into()),
        text: buffer.text().into(),
        cursor,
        position: lsp::Position::new(point.row, point.column),
        tab_size: settings.tab_size.get(),
        insert_spaces: !settings.hard_tabs,
    })
}

fn request(editor: &mut Editor, asked: bool, window: &mut Window, cx: &mut Context<Editor>) {
    let task = cx.spawn_in(window, async move |editor, cx| {
        let answered = async {
            if !asked {
                cx.background_executor().timer(DEBOUNCE).await;
            }
            let Some(question) = editor.read_with(cx, |editor, cx| question(editor, cx))? else {
                return anyhow::Ok(());
            };
            let server = cx.update(|_, cx| Server::global(cx))?;
            let running = server.update(cx, |server, cx| server.running(cx));
            let language_server = running
                .await
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let version = server.update(cx, |server, _| {
                server.sync(
                    &language_server,
                    question.uri.clone(),
                    question.language_id.clone(),
                    question.text.clone(),
                )
            })?;
            let response = language_server
                .request::<protocol::InlineCompletion>(
                    protocol::Params {
                        text_document: lsp::VersionedTextDocumentIdentifier {
                            uri: question.uri.clone(),
                            version,
                        },
                        position: question.position,
                        context: protocol::Context {
                            trigger_kind: if asked { 1 } else { 2 },
                        },
                        formatting_options: protocol::FormattingOptions {
                            tab_size: question.tab_size,
                            insert_spaces: question.insert_spaces,
                        },
                    },
                    Duration::from_secs(20),
                )
                .await
                .into_response();
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    server.update(cx, |server, cx| {
                        server.error = Some(format!("{error:#}"));
                        cx.notify();
                    });
                    return Err(error);
                }
            };
            server.update(cx, |server, cx| {
                if server.error.take().is_some() {
                    cx.notify();
                }
            });
            let items = response.map(protocol::Response::into_items);
            let Some(item) = items.and_then(|items| items.into_iter().next()) else {
                return Ok(());
            };
            editor.update(cx, |editor, cx| show(editor, &question, item, cx))?;
            Ok(())
        };
        answered.await.log_err();
    });
    if let Some(addon) = editor.addon_mut::<CompletionAddon>() {
        addon.request = Some(task);
    }
}

fn show(editor: &mut Editor, question: &Question, item: protocol::Item, cx: &mut Context<Editor>) {
    // The answer is for the text and cursor as they were asked about.
    if cursor(editor, cx) != Some(question.cursor) || editor.has_visible_completions_menu() {
        return;
    }
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    let buffer = buffer.read(cx);
    if buffer.text().as_str() != &*question.text {
        return;
    }
    let offset = |position: lsp::Position| {
        let point =
            language::Unclipped(language::PointUtf16::new(position.line, position.character));
        let clipped = buffer.clip_point_utf16(point, language::Bias::Left);
        buffer.point_utf16_to_offset(clipped)
    };
    let range: Range<usize> = item
        .range
        .map_or(question.cursor..question.cursor, |range| {
            offset(range.start)..offset(range.end)
        });
    let Some(suggestion) =
        Suggestion::new(&question.text, question.cursor, range, &item.insert_text)
    else {
        return;
    };
    dismiss(editor, cx);
    let position = editor
        .buffer()
        .read(cx)
        .snapshot(cx)
        .anchor_after(MultiBufferOffset(question.cursor));
    let Some(addon) = editor.addon_mut::<CompletionAddon>() else {
        return;
    };
    addon.next_id += 1;
    let inlay = Inlay::inline_completion(addon.next_id, position, suggestion.ghost.as_str());
    addon.shown = Some(Shown {
        id: inlay.id,
        cursor: question.cursor,
        suggestion,
        command: item.command,
    });
    editor.splice_inlays(&[], vec![inlay], cx);
    cx.notify();
}

fn accept(editor: &mut Editor, one_word: bool, window: &mut Window, cx: &mut Context<Editor>) {
    let Some(shown) = editor
        .addon_mut::<CompletionAddon>()
        .and_then(|addon| addon.shown.take())
    else {
        return;
    };
    editor.splice_inlays(&[shown.id], Vec::new(), cx);
    let (replace, insert, command) = if one_word {
        let word = shown.suggestion.next_word().to_string();
        (shown.cursor..shown.cursor, word, None)
    } else {
        (
            shown.suggestion.replace,
            shown.suggestion.insert,
            shown.command,
        )
    };
    let end = MultiBufferOffset(replace.start + insert.len());
    editor.transact(window, cx, |editor, window, cx| {
        editor.edit(
            [(
                MultiBufferOffset(replace.start)..MultiBufferOffset(replace.end),
                insert,
            )],
            cx,
        );
        editor.change_selections(SelectionEffects::default(), window, cx, |selections| {
            selections.select_ranges([end..end])
        });
    });
    // Copilot counts what was accepted through a command of its own.
    if let Some(command) = command {
        let server = Server::global(cx);
        let running = server.update(cx, |server, cx| server.running(cx));
        cx.background_spawn(async move {
            let server = running
                .await
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            execute(&server, command, Duration::from_secs(20)).await
        })
        .detach_and_log_err(cx);
    }
}

async fn execute(
    server: &lsp::LanguageServer,
    command: lsp::Command,
    timeout: Duration,
) -> Result<()> {
    server
        .request::<lsp::request::ExecuteCommand>(
            lsp::ExecuteCommandParams {
                command: command.command,
                arguments: command.arguments.unwrap_or_default(),
                work_done_progress_params: Default::default(),
            },
            timeout,
        )
        .await
        .into_response()?;
    Ok(())
}

fn sign_in(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<()>> {
    let server = Server::global(cx);
    let running = server.update(cx, |server, cx| server.running(cx));
    let handle = workspace.weak_handle();
    cx.spawn_in(window, async move |_, cx| {
        let signed_in = async {
            let server = running
                .await
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let result = server
                .request::<protocol::SignIn>(serde_json::json!({}), Duration::from_secs(60))
                .await
                .into_response()?;
            let (Some(code), Some(command)) = (result.user_code, result.command) else {
                // There is nothing to do when already signed in.
                return Ok(result.status);
            };
            let address = result
                .verification_uri
                .unwrap_or_else(|| "https://github.com/login/device".into());
            let message = t!(
                "Enter the code {code} on GitHub to sign in to Copilot.",
                code = code
            );
            let answer = cx.update(|window, cx| {
                window.prompt(
                    PromptLevel::Info,
                    &message,
                    None,
                    &[
                        t!("Copy Code and Open GitHub").as_str(),
                        t!("Cancel").as_str(),
                    ],
                    cx,
                )
            })?;
            if answer.await? != 0 {
                return Ok(String::new());
            }
            cx.update(|_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(code));
                cx.open_url(&address);
            })?;
            // Answers once the code has been entered.
            execute(&server, command, Duration::from_secs(15 * 60)).await?;
            anyhow::Ok("OK".to_string())
        }
        .await;
        handle.update(cx, |workspace, cx| match signed_in {
            Ok(status) if status.is_empty() => {}
            Ok(_) => notify(workspace, t!("Signed in to GitHub Copilot."), cx),
            Err(error) => workspace.show_error(error, cx),
        })
    })
}

fn sign_out(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<()>> {
    let server = Server::global(cx);
    let running = server.update(cx, |server, cx| server.running(cx));
    let handle = workspace.weak_handle();
    cx.spawn_in(window, async move |_, cx| {
        let signed_out = async {
            let server = running
                .await
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
            server
                .request::<protocol::SignOut>(serde_json::json!({}), Duration::from_secs(60))
                .await
                .into_response()
                .context("signing out")
        }
        .await;
        handle.update(cx, |workspace, cx| match signed_out {
            Ok(_) => notify(workspace, t!("Signed out of GitHub Copilot."), cx),
            Err(error) => workspace.show_error(error, cx),
        })
    })
}

fn notify(workspace: &mut Workspace, message: SharedString, cx: &mut Context<Workspace>) {
    struct SignedInToast;
    workspace.show_toast(
        workspace::Toast::new(
            workspace::notifications::NotificationId::unique::<SignedInToast>(),
            message.to_string(),
        )
        .autohide(),
        cx,
    );
}

fn server_error(cx: &mut App) -> Option<String> {
    Server::global(cx).read(cx).error.clone()
}

fn server_entity(cx: &mut App) -> Entity<Server> {
    Server::global(cx)
}

#[cfg(test)]
mod tests {
    use editor::test::editor_test_context::EditorTestContext;
    use gpui::{TestAppContext, UpdateGlobal as _};
    use lsp::{FakeLanguageServer, LanguageServerBinary, LanguageServerId};
    use settings::SettingsStore;

    use super::*;

    #[gpui::test]
    async fn test_suggesting_and_accepting(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content.inline_completion.get_or_insert_default().enabled = Some(true);
                });
            });
        });
        let (server, fake) = FakeLanguageServer::new(
            LanguageServerId(0),
            LanguageServerBinary {
                path: "fake".into(),
                arguments: Vec::new(),
                env: None,
            },
            "fake".into(),
            Default::default(),
            &mut cx.to_async(),
        );
        fake.set_request_handler::<protocol::InlineCompletion, _, _>(|params, _| async move {
            let line = params.position.line;
            Ok(Some(protocol::Response::Items(vec![protocol::Item {
                insert_text: "    let answer = 42;".into(),
                range: Some(lsp::Range::new(
                    lsp::Position::new(line, 0),
                    params.position,
                )),
                command: None,
            }])))
        });
        cx.update(|cx| {
            Server::global(cx).update(cx, |this, _| this.set(Arc::new(server)));
        });
        let mut cx = EditorTestContext::new(cx).await;
        cx.set_state("fn main() {\n    ˇ\n}\n");

        let wait = |cx: &mut EditorTestContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(DEBOUNCE * 2);
            cx.run_until_parked();
        };
        let shown =
            |cx: &mut EditorTestContext| cx.update_editor(|editor, _, cx| editor.display_text(cx));

        cx.simulate_input("let ");
        wait(&mut cx);
        assert_eq!(shown(&mut cx), "fn main() {\n    let answer = 42;\n}\n");
        cx.assert_editor_state("fn main() {\n    let ˇ\n}\n");

        cx.dispatch_action(AcceptWord);
        wait(&mut cx);
        cx.assert_editor_state("fn main() {\n    let answerˇ\n}\n");
        assert_eq!(shown(&mut cx), "fn main() {\n    let answer = 42;\n}\n");

        cx.dispatch_action(Dismiss);
        wait(&mut cx);
        assert_eq!(shown(&mut cx), "fn main() {\n    let answer\n}\n");

        cx.dispatch_action(Trigger);
        wait(&mut cx);
        cx.dispatch_action(Accept);
        wait(&mut cx);
        cx.assert_editor_state("fn main() {\n    let answer = 42;ˇ\n}\n");
        assert_eq!(shown(&mut cx), "fn main() {\n    let answer = 42;\n}\n");
    }
}
