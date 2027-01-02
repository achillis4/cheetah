//! What the extension API's window, editor and workspace functions do.

use std::{
    path::{Component, Path},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use editor::{Editor, MultiBuffer};
use extension::{ExtensionCapability, MessageLevel, UiRequest, UiResponse};
use extension_host::ExtensionSettings;
use futures::channel::oneshot;
use gpui::{
    App, DismissEvent, Entity, EventEmitter, Focusable, PromptLevel, Subscription, Task,
    WeakEntity, prelude::*,
};
use i18n::t;
use language::{Bias, Buffer, Capability, Point};
use picker::{Picker, PickerDelegate};
use settings::Settings as _;
use ui::{ListItem, ListItemSpacing, Tooltip, prelude::*};
use util::rel_path::RelPath;
use workspace::{
    HideStatusItem, ItemHandle, ModalView, StatusItemView, Toast, Workspace,
    notifications::NotificationId,
};

use crate::{ExtensionUi, RunCommand, active_workspace};

/// A status bar item an extension set.
pub(crate) struct ExtensionStatusItem {
    text: SharedString,
    tooltip: Option<SharedString>,
    command: Option<String>,
}

/// Shows the status bar items of all extensions, in the order of extension and item id.
pub(crate) struct ExtensionStatusItems {
    _items: Subscription,
}

impl ExtensionStatusItems {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        Self {
            _items: cx.observe_global::<ExtensionUi>(|_, cx| cx.notify()),
        }
    }
}

impl Render for ExtensionStatusItems {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = cx.global::<ExtensionUi>().status_items.iter().enumerate();
        h_flex()
            .gap_1()
            .children(items.map(|(index, ((extension, _), item))| {
                let command = item.command.clone().map(|command| RunCommand {
                    extension: extension.to_string(),
                    command,
                    args: None,
                });
                Button::new(("extension-status-item", index), item.text.clone())
                    .label_size(LabelSize::Small)
                    .when_some(item.tooltip.clone(), |button, tooltip| {
                        button.tooltip(Tooltip::text(tooltip))
                    })
                    .when_some(command, |button, command| {
                        button.on_click(move |_, window, cx| {
                            window.dispatch_action(Box::new(command.clone()), cx)
                        })
                    })
            }))
    }
}

impl StatusItemView for ExtensionStatusItems {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // The items are there only while an extension that sets them is installed.
        None
    }
}

/// The most text an output channel keeps.
const OUTPUT_LIMIT: usize = 1024 * 1024;

fn output_channel(extension_id: &Arc<str>, channel: String, cx: &mut App) -> Entity<Buffer> {
    let key = (extension_id.clone(), channel);
    if let Some(buffer) = cx.global::<ExtensionUi>().outputs.get(&key) {
        return buffer.clone();
    }
    let buffer = cx.new(|cx| {
        let mut buffer = Buffer::local("", cx);
        buffer.set_capability(Capability::ReadOnly, cx);
        buffer
    });
    cx.global_mut::<ExtensionUi>()
        .outputs
        .insert(key, buffer.clone());
    buffer
}

fn append_output(buffer: &Entity<Buffer>, text: &str, cx: &mut App) {
    buffer.update(cx, |buffer, cx| {
        let end = buffer.len();
        buffer.edit([(end..end, text)], None, cx);
        if buffer.len() > OUTPUT_LIMIT {
            // Whole lines go, and enough of them that this doesn't run on every append.
            let snapshot = buffer.text_snapshot();
            let cut = snapshot.clip_offset(buffer.len() - OUTPUT_LIMIT / 2, Bias::Right);
            let row = snapshot.offset_to_point(cut).row + 1;
            let cut = snapshot.point_to_offset(snapshot.clip_point(Point::new(row, 0), Bias::Left));
            buffer.edit([(0..cut, "")], None, cx);
        }
    });
}

fn show_output(
    extension_id: &str,
    channel: &str,
    buffer: Entity<Buffer>,
    cx: &mut App,
) -> Result<()> {
    let title = format!("{extension_id}: {channel}");
    in_workspace(cx, |workspace, window, cx| {
        let open = workspace.items_of_type::<Editor>(cx).find(|editor| {
            editor.read(cx).buffer().read(cx).as_singleton().as_ref() == Some(&buffer)
        });
        match open {
            Some(editor) => {
                workspace.activate_item(&editor, true, true, window, cx);
            }
            None => {
                let project = workspace.project().clone();
                let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title));
                let editor = cx.new(|cx| {
                    let mut editor = Editor::for_multibuffer(buffer, Some(project), window, cx);
                    editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
                    editor
                });
                workspace.add_item_to_center(Box::new(editor), window, cx);
            }
        }
    })
}

/// Where an extension's secret is kept. The extension's id can't hold a `/`, so no key of one
/// extension names a secret of another.
fn secret_address(extension_id: &str, key: &str) -> String {
    format!("cheetah-extension://{extension_id}/{key}")
}

/// Fails unless the extension's manifest asks for `capability` and the user granted it.
fn require(extension_id: &str, capability: ExtensionCapability, cx: &App) -> Result<()> {
    let name = match capability {
        ExtensionCapability::EditorAccess => "editor:access",
        _ => "project:read",
    };
    let manifest = &cx
        .global::<ExtensionUi>()
        .extensions
        .get(extension_id)
        .context("the extension isn't loaded")?
        .manifest;
    anyhow::ensure!(
        manifest.has_granted(
            &capability,
            &ExtensionSettings::get_global(cx).granted_capabilities
        ),
        "the capability {name} is not in the manifest and in the \
         granted_extension_capabilities setting"
    );
    Ok(())
}

fn respond(result: Result<UiResponse>) -> Task<Result<UiResponse>> {
    Task::ready(result)
}

pub(crate) fn handle(
    extension_id: Arc<str>,
    request: UiRequest,
    cx: &mut App,
) -> Task<Result<UiResponse>> {
    let access = match &request {
        UiRequest::ActivePath
        | UiRequest::EditorText
        | UiRequest::Selections
        | UiRequest::Insert { .. }
        | UiRequest::OpenFile { .. } => Some(ExtensionCapability::EditorAccess),
        UiRequest::ProjectFolders | UiRequest::ReadProjectFile { .. } => {
            Some(ExtensionCapability::ProjectRead)
        }
        _ => None,
    };
    if let Some(capability) = access
        && let Err(error) = require(&extension_id, capability, cx)
    {
        return respond(Err(error));
    }

    match request {
        UiRequest::SetStatusItem {
            id,
            text,
            tooltip,
            command,
        } => {
            cx.global_mut::<ExtensionUi>().status_items.insert(
                (extension_id, id),
                ExtensionStatusItem {
                    text: text.into(),
                    tooltip: tooltip.map(Into::into),
                    command,
                },
            );
            respond(Ok(UiResponse::Done))
        }
        UiRequest::RemoveStatusItem { id } => {
            cx.global_mut::<ExtensionUi>()
                .status_items
                .remove(&(extension_id, id));
            respond(Ok(UiResponse::Done))
        }
        UiRequest::QuickPick { items, placeholder } => {
            let (answer, choice) = oneshot::channel();
            if let Err(error) = in_workspace(cx, |workspace, window, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    QuickPick::new(items, placeholder.into(), answer, window, cx)
                });
            }) {
                return respond(Err(error));
            }
            cx.spawn(async move |_| Ok(UiResponse::Choice(choice.await.ok())))
        }
        UiRequest::InputBox { prompt, value } => {
            let (answer, text) = oneshot::channel();
            if let Err(error) = in_workspace(cx, |workspace, window, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    InputBox::new(prompt.into(), value, answer, window, cx)
                });
            }) {
                return respond(Err(error));
            }
            cx.spawn(async move |_| Ok(UiResponse::Text(text.await.ok())))
        }
        UiRequest::Message {
            level,
            message,
            actions,
        } => show_message(extension_id, level, message, actions, cx),
        UiRequest::ActivePath => respond(in_workspace(cx, |workspace, _, cx| {
            let path = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .map(|path| path.path.as_unix_str().to_owned());
            UiResponse::Text(path)
        })),
        UiRequest::EditorText => respond(in_editor(cx, |editor, _, cx| {
            UiResponse::Text(Some(editor.text(cx)))
        })),
        UiRequest::Selections => respond(in_editor(cx, |editor, _, cx| {
            let snapshot = editor.display_snapshot(cx);
            let buffer = snapshot.buffer_snapshot();
            let selections = editor
                .selections
                .all::<editor::MultiBufferOffset>(&snapshot)
                .iter()
                .map(|selection| {
                    buffer
                        .text_for_range(selection.start..selection.end)
                        .collect()
                })
                .collect();
            UiResponse::Texts(selections)
        })),
        UiRequest::Insert { text } => respond(
            in_editor(cx, |editor, window, cx| {
                anyhow::ensure!(!editor.read_only(cx), "the editor can't be changed");
                editor.insert(&text, window, cx);
                Ok(UiResponse::Done)
            })
            .and_then(|result| result),
        ),
        UiRequest::OpenFile { path, line, column } => open_file(path, line, column, cx),
        UiRequest::AppendOutput { channel, text } => {
            let buffer = output_channel(&extension_id, channel, cx);
            append_output(&buffer, &text, cx);
            respond(Ok(UiResponse::Done))
        }
        UiRequest::ClearOutput { channel } => {
            let buffer = output_channel(&extension_id, channel, cx);
            buffer.update(cx, |buffer, cx| {
                let end = buffer.len();
                buffer.edit([(0..end, "")], None, cx);
            });
            respond(Ok(UiResponse::Done))
        }
        UiRequest::ShowOutput { channel } => {
            let buffer = output_channel(&extension_id, channel.clone(), cx);
            respond(show_output(&extension_id, &channel, buffer, cx).map(|_| UiResponse::Done))
        }
        UiRequest::GetSecret { key } => {
            let read = cx.read_credentials(&secret_address(&extension_id, &key));
            cx.spawn(async move |_| {
                let secret = read.await?.map(|(_, value)| String::from_utf8(value));
                Ok(UiResponse::Text(secret.transpose()?))
            })
        }
        UiRequest::SetSecret { key, value } => {
            let address = secret_address(&extension_id, &key);
            let write = cx.write_credentials(&address, &key, value.as_bytes());
            cx.spawn(async move |_| write.await.map(|_| UiResponse::Done))
        }
        UiRequest::DeleteSecret { key } => {
            let delete = cx.delete_credentials(&secret_address(&extension_id, &key));
            cx.spawn(async move |_| delete.await.map(|_| UiResponse::Done))
        }
        UiRequest::ProjectFolders => respond(in_workspace(cx, |workspace, _, cx| {
            let folders = workspace
                .project()
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_string_lossy().into_owned())
                .collect();
            UiResponse::Texts(folders)
        })),
        UiRequest::ReadProjectFile { path } => read_project_file(path, cx),
    }
}

fn in_workspace<T>(
    cx: &mut App,
    update: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) -> T,
) -> Result<T> {
    let (window, workspace) = active_workspace(cx).context("there is no window")?;
    window.update(cx, |_, window, cx| {
        workspace.update(cx, |workspace, cx| update(workspace, window, cx))
    })
}

fn in_editor<T>(
    cx: &mut App,
    update: impl FnOnce(&mut Editor, &mut Window, &mut Context<Editor>) -> T,
) -> Result<T> {
    in_workspace(cx, |workspace, window, cx| {
        let editor = workspace
            .active_item_as::<Editor>(cx)
            .context("no text editor has the focus")?;
        Ok(editor.update(cx, |editor, cx| update(editor, window, cx)))
    })?
}

/// A path an extension gave, which has to stay inside the project's first folder.
fn project_relative(path: &str) -> Result<&RelPath> {
    anyhow::ensure!(
        Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir)),
        "{path:?} is not a path inside the project"
    );
    RelPath::from_unix_str(path).with_context(|| format!("{path:?} is not a valid path"))
}

fn open_file(path: String, line: u32, column: u32, cx: &mut App) -> Task<Result<UiResponse>> {
    let opened = in_workspace(cx, |workspace, window, cx| {
        let worktree = workspace
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .context("no folder is open")?;
        let path = project_relative(&path)?.into_arc();
        let project_path = (worktree.read(cx).id(), path);
        let item = workspace.open_path(project_path, None, true, window, cx);
        anyhow::Ok((item, window.window_handle()))
    })
    .and_then(|result| result);
    let (item, window) = match opened {
        Ok(opened) => opened,
        Err(error) => return respond(Err(error)),
    };
    cx.spawn(async move |cx| {
        let item = item.await?;
        window.update(cx, |_, window, cx| {
            if let Some(editor) = item.downcast::<Editor>() {
                editor.update(cx, |editor, cx| {
                    let point =
                        language::Point::new(line.saturating_sub(1), column.saturating_sub(1));
                    editor.go_to_singleton_buffer_point(point, window, cx);
                });
            }
        })?;
        Ok(UiResponse::Done)
    })
}

fn read_project_file(path: String, cx: &mut App) -> Task<Result<UiResponse>> {
    let found = in_workspace(cx, |workspace, _, cx| {
        let project = workspace.project().read(cx);
        let worktree = project
            .visible_worktrees(cx)
            .next()
            .context("no folder is open")?;
        let root = worktree.read(cx).abs_path();
        let file = root.join(project_relative(&path)?.as_std_path());
        anyhow::Ok((project.fs().clone(), root, file))
    })
    .and_then(|result| result);
    let (fs, root, file) = match found {
        Ok(found) => found,
        Err(error) => return respond(Err(error)),
    };
    cx.background_spawn(async move {
        // A link inside the project may lead out of it.
        let root = fs.canonicalize(&root).await?;
        let file = fs.canonicalize(&file).await?;
        anyhow::ensure!(
            file.starts_with(&root),
            "{path:?} leads outside the project"
        );
        Ok(UiResponse::Text(Some(fs.load(&file).await?)))
    })
}

fn show_message(
    extension_id: Arc<str>,
    level: MessageLevel,
    message: String,
    actions: Vec<String>,
    cx: &mut App,
) -> Task<Result<UiResponse>> {
    let name = match cx.global::<ExtensionUi>().extensions.get(&extension_id) {
        Some(extension) => extension.manifest.name.clone(),
        None => return respond(Err(anyhow::anyhow!("the extension isn't loaded"))),
    };
    let message = format!("{name}: {message}");
    if actions.is_empty() {
        struct ExtensionMessage;
        return respond(in_workspace(cx, |workspace, _, cx| {
            let id =
                NotificationId::composite::<ExtensionMessage>(SharedString::from(message.clone()));
            let toast = Toast::new(id, message.clone());
            // Errors stay until they are dismissed.
            let toast = match level {
                MessageLevel::Error => toast,
                MessageLevel::Information | MessageLevel::Warning => toast.autohide(),
            };
            workspace.show_toast(toast, cx);
            UiResponse::Choice(None)
        }));
    }
    let prompt_level = match level {
        MessageLevel::Information => PromptLevel::Info,
        MessageLevel::Warning => PromptLevel::Warning,
        MessageLevel::Error => PromptLevel::Critical,
    };
    let count = actions.len();
    let mut answers = actions;
    answers.push(t!("Cancel").to_string());
    let prompted = in_workspace(cx, |_, window, cx| {
        let answers = answers.iter().map(String::as_str).collect::<Vec<_>>();
        window.prompt(prompt_level, &message, None, &answers, cx)
    });
    match prompted {
        Ok(answer) => cx.spawn(async move |_| {
            let chosen = answer
                .await
                .ok()
                .filter(|chosen| *chosen < count)
                .and_then(|chosen| u32::try_from(chosen).ok());
            Ok(UiResponse::Choice(chosen))
        }),
        Err(error) => respond(Err(error)),
    }
}

/// `show-quick-pick`. Dropping `answer` without sending tells the extension it was dismissed.
pub(crate) struct QuickPick {
    picker: Entity<Picker<QuickPickDelegate>>,
}

impl QuickPick {
    fn new(
        items: Vec<String>,
        placeholder: Arc<str>,
        answer: oneshot::Sender<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let delegate = QuickPickDelegate {
            quick_pick: cx.entity().downgrade(),
            matches: (0..items.len()).collect(),
            items,
            placeholder,
            answer: Some(answer),
            selected_index: 0,
        };
        Self {
            picker: cx.new(|cx| Picker::uniform_list(delegate, window, cx)),
        }
    }
}

impl ModalView for QuickPick {}

impl EventEmitter<DismissEvent> for QuickPick {}

impl Focusable for QuickPick {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for QuickPick {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

struct QuickPickDelegate {
    quick_pick: WeakEntity<QuickPick>,
    items: Vec<String>,
    /// The indices of the items that contain what was typed.
    matches: Vec<usize>,
    placeholder: Arc<str>,
    answer: Option<oneshot::Sender<u32>>,
    selected_index: usize,
}

impl PickerDelegate for QuickPickDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "extension quick pick"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        self.placeholder.clone()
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
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.to_lowercase().contains(&query))
            .map(|(index, _)| index)
            .collect();
        self.selected_index = 0;
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let chosen = self
            .matches
            .get(self.selected_index)
            .and_then(|index| u32::try_from(*index).ok());
        if let Some(chosen) = chosen
            && let Some(answer) = self.answer.take()
        {
            // The extension may have gone while the list was open.
            answer.send(chosen).ok();
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.answer.take();
        self.quick_pick
            .update(cx, |_, cx| cx.emit(DismissEvent))
            .ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let item = self.items.get(*self.matches.get(index)?)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(item.clone())),
        )
    }
}

/// `show-input-box`.
pub(crate) struct InputBox {
    prompt: SharedString,
    editor: Entity<Editor>,
    answer: Option<oneshot::Sender<String>>,
}

impl InputBox {
    fn new(
        prompt: SharedString,
        value: String,
        answer: oneshot::Sender<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(value, window, cx);
            editor
        });
        Self {
            prompt,
            editor,
            answer: Some(answer),
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(answer) = self.answer.take() {
            answer.send(self.editor.read(cx).text(cx)).ok();
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.answer.take();
        cx.emit(DismissEvent);
    }
}

impl ModalView for InputBox {}

impl EventEmitter<DismissEvent> for InputBox {}

impl Focusable for InputBox {
    fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for InputBox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("ExtensionInputBox")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .elevation_3(cx)
            .w(rems(34.))
            .p_2()
            .gap_2()
            .child(Label::new(self.prompt.clone()).color(Color::Muted))
            .child(self.editor.clone())
    }
}
