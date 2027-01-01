//! Reopen With: shows the active file in the text editor or in another of the custom editors
//! that can open it.

use std::sync::Arc;

use editor::Editor;
use gpui::{
    AppContext as _, DismissEvent, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Task,
    TaskExt as _, WeakEntity,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use project::ProjectPath;
use ui::{ListItem, ListItemSpacing, prelude::*};
use workspace::{ItemHandle, ModalView, Pane, ProjectItem as _, Workspace};

use crate::custom_editors::{
    CustomEditor, CustomEditorDeclaration, CustomEditorDocument, editors_for,
};

#[derive(Clone)]
pub(crate) enum Choice {
    Text,
    Custom(Arc<CustomEditorDeclaration>),
}

impl Choice {
    fn label(&self) -> SharedString {
        match self {
            Choice::Text => t!("Text Editor"),
            Choice::Custom(editor) => editor.title.clone(),
        }
    }

    fn is(&self, other: &Choice) -> bool {
        match (self, other) {
            (Choice::Text, Choice::Text) => true,
            (Choice::Custom(a), Choice::Custom(b)) => {
                a.extension == b.extension && a.view_type == b.view_type
            }
            _ => false,
        }
    }
}

/// Shows the editors that can open the active tab's file.
pub(crate) fn toggle(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(item) = workspace.active_item(cx) else {
        return;
    };
    let Some(project_path) = item.project_path(cx) else {
        crate::show_error(t!("The active tab doesn't show a file.").to_string(), cx);
        return;
    };
    let current = match item.downcast::<CustomEditor>() {
        Some(editor) => {
            let view_type = editor.read(cx).view_type(cx);
            editors_for(&project_path.path, cx)
                .into_iter()
                .find(|editor| editor.view_type == view_type)
                .map(Choice::Custom)
        }
        None => item.downcast::<Editor>().map(|_| Choice::Text),
    };
    let choices = std::iter::once(Choice::Text)
        .chain(
            editors_for(&project_path.path, cx)
                .into_iter()
                .map(Choice::Custom),
        )
        .collect::<Vec<_>>();
    let workspace_handle = workspace.weak_handle();
    let pane = workspace.active_pane().downgrade();
    let item_id = item.item_id();
    workspace.toggle_modal(window, cx, move |window, cx| {
        let delegate = ReopenWithDelegate {
            modal: cx.entity().downgrade(),
            workspace: workspace_handle,
            pane,
            item_id,
            project_path,
            selected_index: current
                .as_ref()
                .and_then(|current| choices.iter().position(|choice| choice.is(current)))
                .unwrap_or(0),
            current,
            choices,
        };
        let picker = cx.new(|cx| Picker::nonsearchable_uniform_list(delegate, window, cx));
        ReopenWith { picker }
    });
}

/// Shows the file that the tab `replacing` shows in `choice` instead, in the same place.
pub(crate) fn reopen(
    workspace: &mut Workspace,
    pane: Entity<Pane>,
    project_path: ProjectPath,
    choice: Choice,
    replacing: EntityId,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<anyhow::Result<()>> {
    let replaced_is_dirty = pane
        .read(cx)
        .items()
        .find(|item| item.item_id() == replacing)
        .is_some_and(|item| item.is_dirty(cx));
    if replaced_is_dirty && matches!(&choice, Choice::Custom(editor) if editor.binary) {
        return Task::ready(Err(anyhow::anyhow!(
            "save the file first: this editor shows the file on disk"
        )));
    }
    let project = workspace.project().clone();
    let open = match &choice {
        Choice::Text => {
            let open = project.update(cx, |project, cx| project.open_buffer(project_path, cx));
            cx.spawn(async move |_, _| Ok::<_, anyhow::Error>(OpenItem::Text(open.await?)))
        }
        Choice::Custom(editor) => {
            let open = CustomEditorDocument::open(&project, project_path, editor.clone(), cx);
            cx.spawn(async move |_, _| Ok(OpenItem::Custom(open.await?)))
        }
    };
    cx.spawn_in(window, async move |workspace, cx| {
        let open = open.await?;
        workspace.update_in(cx, |workspace, window, cx| {
            // Both tabs show the same file, so the pane would take the new one for the old:
            // remove the old one first. Its unsaved changes stay in the buffer the new one
            // shows.
            let index = pane.update(cx, |pane, cx| {
                let index = pane.items().position(|item| item.item_id() == replacing);
                pane.remove_item(replacing, false, false, window, cx);
                index
            });
            let project = workspace.project().clone();
            let item = pane.update(cx, |pane, cx| -> Box<dyn ItemHandle> {
                match open {
                    OpenItem::Text(buffer) => Box::new(cx.new(|cx| {
                        Editor::for_project_item(project, Some(pane), buffer, window, cx)
                    })),
                    OpenItem::Custom(document) => Box::new(cx.new(|cx| {
                        CustomEditor::for_project_item(project, Some(pane), document, window, cx)
                    })),
                }
            });
            workspace.add_item(pane.clone(), item, index, true, true, window, cx);
        })
    })
}

enum OpenItem {
    Text(Entity<language::Buffer>),
    Custom(Entity<CustomEditorDocument>),
}

pub(crate) struct ReopenWith {
    picker: Entity<Picker<ReopenWithDelegate>>,
}

impl Render for ReopenWith {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(24.)).child(self.picker.clone())
    }
}

impl Focusable for ReopenWith {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ReopenWith {}
impl ModalView for ReopenWith {}

pub(crate) struct ReopenWithDelegate {
    modal: WeakEntity<ReopenWith>,
    workspace: WeakEntity<Workspace>,
    pane: WeakEntity<Pane>,
    item_id: EntityId,
    project_path: ProjectPath,
    current: Option<Choice>,
    choices: Vec<Choice>,
    selected_index: usize,
}

impl PickerDelegate for ReopenWithDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "reopen with"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Reopen with…").as_ref().into()
    }

    fn match_count(&self) -> usize {
        self.choices.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        _: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        Task::ready(())
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let choice = self.choices.get(self.selected_index).cloned();
        let unchanged = match (&choice, &self.current) {
            (Some(choice), Some(current)) => choice.is(current),
            _ => false,
        };
        if let Some(choice) = choice.filter(|_| !unchanged)
            && let Some(pane) = self.pane.upgrade()
        {
            let project_path = self.project_path.clone();
            let item_id = self.item_id;
            self.workspace
                .update(cx, |workspace, cx| {
                    reopen(workspace, pane, project_path, choice, item_id, window, cx)
                        .detach_and_log_err(cx);
                })
                .ok();
        }
        self.dismissed(window, cx);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let choice = self.choices.get(index)?;
        let is_current = self
            .current
            .as_ref()
            .is_some_and(|current| choice.is(current));
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(Label::new(choice.label()))
                .when(is_current, |item| {
                    item.end_slot(Icon::new(IconName::Check).color(Color::Muted))
                }),
        )
    }
}
