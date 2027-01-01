//! Lists what a rename changes before it is applied, so that parts of it can be left out.

use std::{ops::Range, sync::Arc};

use anyhow::{Result, bail};
use collections::HashMap;
use file_icons::FileIcons;
use gpui::{
    AnyElement, Entity, EventEmitter, FocusHandle, Focusable, SharedString, Task,
    UniformListScrollHandle, WeakEntity, uniform_list,
};
use i18n::t;
use language::{Buffer, Point};
use project::{Project, ProjectTransaction, RenameEdit, RenamePreview as ProjectRenamePreview};
use text::{Anchor, OffsetRangeExt as _};
use ui::{Checkbox, KeyBinding, ListItem, ToggleState, WithScrollbar as _, prelude::*};
use workspace::{
    Item, Workspace,
    item::{ItemEvent, TabContentParams},
    notifications::NotifyTaskExt as _,
};

use crate::Editor;

/// More text in front of a change is cut off, so that the change can be seen.
const MAX_PREFIX_LENGTH: usize = 80;

pub(crate) struct RenamePreview {
    rename: Rename,
    changes_files: bool,
    files: Vec<PreviewFile>,
    edits: Vec<PreviewEdit>,
    rows: Vec<Row>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
}

/// The rename itself, and where it was started.
pub(crate) struct Rename {
    pub(crate) project: Entity<Project>,
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) editor: WeakEntity<Editor>,
    pub(crate) buffer: Entity<Buffer>,
    pub(crate) position: Anchor,
    pub(crate) old_name: Arc<str>,
    pub(crate) new_name: String,
}

struct PreviewFile {
    buffer: Entity<Buffer>,
    path: SharedString,
    edits: Range<usize>,
}

struct PreviewEdit {
    edit: RenameEdit,
    is_selected: bool,
    line_number: u32,
    old_text: String,
    line_before: SharedString,
    line_after: SharedString,
}

#[derive(Clone, Copy)]
enum Row {
    File(usize),
    Edit(usize),
}

pub(crate) struct Close;

impl Rename {
    fn title(&self) -> String {
        t!(
            "Rename: {old_name} → {new_name}",
            old_name = self.old_name,
            new_name = self.new_name
        )
        .to_string()
    }
}

impl RenamePreview {
    pub(crate) fn new(
        rename: Rename,
        preview: ProjectRenamePreview,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut edits_by_buffer = HashMap::<_, Vec<_>>::default();
        for edit in preview.edits {
            edits_by_buffer
                .entry(edit.location.buffer.clone())
                .or_default()
                .push(edit);
        }
        let mut edits_by_path = edits_by_buffer
            .into_iter()
            .map(|(buffer, edits)| {
                let path = buffer.read(cx).file().map_or_else(
                    || t!("untitled").to_string(),
                    |file| file.full_path(cx).to_string_lossy().into_owned(),
                );
                (path, buffer, edits)
            })
            .collect::<Vec<_>>();
        edits_by_path.sort_by(|(left, ..), (right, ..)| left.cmp(right));

        let mut files = Vec::new();
        let mut edits = Vec::new();
        let mut rows = Vec::new();
        for (path, buffer, mut buffer_edits) in edits_by_path {
            let snapshot = buffer.read(cx).snapshot();
            buffer_edits.sort_by(|left, right| {
                left.location
                    .range
                    .start
                    .cmp(&right.location.range.start, &snapshot)
            });
            rows.push(Row::File(files.len()));
            let first_edit = edits.len();
            for edit in buffer_edits {
                rows.push(Row::Edit(edits.len()));
                edits.push(PreviewEdit::new(edit, &snapshot));
            }
            files.push(PreviewFile {
                buffer,
                path: path.into(),
                edits: first_edit..edits.len(),
            });
        }

        Self {
            rename,
            changes_files: preview.changes_files,
            files,
            edits,
            rows,
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn lines_for_test(&self) -> Vec<String> {
        self.edits
            .iter()
            .map(|edit| format!("{}{}{}", edit.line_before, edit.old_text, edit.line_after))
            .collect()
    }

    fn selected_count(&self) -> usize {
        self.edits.iter().filter(|edit| edit.is_selected).count()
    }

    pub(crate) fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let transaction = if self.changes_files && self.selected_count() == self.edits.len() {
            let rename = &self.rename;
            rename.project.update(cx, |project, cx| {
                project.perform_rename(
                    rename.buffer.clone(),
                    rename.position,
                    rename.new_name.clone(),
                    cx,
                )
            })
        } else {
            Task::ready(self.apply_selected_edits(cx))
        };
        let editor = self.rename.editor.clone();
        let workspace = self.rename.workspace.clone();
        let title = self.rename.title();
        cx.spawn_in(window, {
            let workspace = workspace.clone();
            async move |this, cx| {
                let transaction = transaction.await?;
                this.update(cx, |_, cx| cx.emit(Close))?;
                Editor::open_project_transaction(&editor, workspace, transaction, title, cx).await
            }
        })
        .detach_and_notify_err(workspace, window, cx);
    }

    fn apply_selected_edits(&self, cx: &mut App) -> Result<ProjectTransaction> {
        for file in &self.files {
            let snapshot = file.buffer.read(cx).snapshot();
            let is_changed = self.edits[file.edits.clone()].iter().any(|edit| {
                edit.is_selected
                    && snapshot
                        .text_for_range(edit.edit.location.range.clone())
                        .collect::<String>()
                        != edit.old_text
            });
            if is_changed {
                bail!(t!(
                    "{path} has changed since. Rename again to see what it changes now.",
                    path = file.path
                ));
            }
        }

        let mut transactions = ProjectTransaction::default();
        for file in &self.files {
            let edits = self.edits[file.edits.clone()]
                .iter()
                .filter(|edit| edit.is_selected)
                .map(|edit| (edit.edit.location.range.clone(), edit.edit.new_text.clone()))
                .collect::<Vec<_>>();
            let transaction = file.buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.start_transaction();
                buffer.edit(edits, None, cx);
                let transaction_id = buffer.end_transaction(cx)?;
                buffer.finalize_last_transaction();
                buffer.get_transaction(transaction_id).cloned()
            });
            if let Some(transaction) = transaction {
                transactions.0.insert(file.buffer.clone(), transaction);
            }
        }
        Ok(transactions)
    }

    pub(crate) fn select(
        &mut self,
        edits: Range<usize>,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) {
        for edit in &mut self.edits[edits] {
            edit.is_selected = is_selected;
        }
        cx.notify();
    }

    fn open_edit(&self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.edits.get(index) else {
            return;
        };
        let location = &edit.edit.location;
        let buffer = location.buffer.clone();
        let range = location.range.to_point(&buffer.read(cx).snapshot());
        let workspace = self.rename.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let editor = workspace.open_project_item::<Editor>(
                        None, buffer, true, true, true, true, window, cx,
                    );
                    editor.update(cx, |editor, cx| {
                        editor.go_to_singleton_buffer_range(range, window, cx)
                    });
                })
                .ok();
        });
    }

    fn render_file(&self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let file = self.files.get(index)?;
        let edits = file.edits.clone();
        let selected = self.edits[edits.clone()]
            .iter()
            .filter(|edit| edit.is_selected)
            .count();
        let state = if selected == 0 {
            ToggleState::Unselected
        } else if selected == edits.len() {
            ToggleState::Selected
        } else {
            ToggleState::Indeterminate
        };
        let icon = FileIcons::get_icon(std::path::Path::new(file.path.as_ref()), cx).map(|icon| {
            Icon::from_path(icon)
                .color(Color::Muted)
                .size(IconSize::Small)
        });
        Some(
            ListItem::new(("file", index))
                .start_slot(
                    Checkbox::new(("file-checkbox", index), state).on_click(cx.listener(
                        move |this, state: &ToggleState, _, cx| {
                            this.select(edits.clone(), state.selected(), cx);
                        },
                    )),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .children(icon)
                        .child(Label::new(file.path.clone()).single_line()),
                )
                .into_any_element(),
        )
    }

    fn render_edit(&self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let edit = self.edits.get(index)?;
        let colors = cx.theme().colors();
        let first_line =
            |text: &str| SharedString::from(text.lines().next().unwrap_or_default().to_string());
        Some(
            ListItem::new(("edit", index))
                .indent_level(1)
                .indent_step_size(px(20.))
                .start_slot(
                    Checkbox::new(("edit-checkbox", index), edit.is_selected.into()).on_click(
                        cx.listener(move |this, state: &ToggleState, _, cx| {
                            this.select(index..index + 1, state.selected(), cx);
                        }),
                    ),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.open_edit(index, window, cx)))
                .child(
                    h_flex()
                        .font_buffer(cx)
                        .text_buffer(cx)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(
                            div()
                                .min_w_12()
                                .text_color(colors.text_muted)
                                .child(edit.line_number.to_string()),
                        )
                        .child(edit.line_before.clone())
                        .child(
                            div()
                                .line_through()
                                .bg(colors.version_control_deleted.opacity(0.25))
                                .child(first_line(&edit.old_text)),
                        )
                        .child(
                            div()
                                .bg(colors.version_control_added.opacity(0.25))
                                .child(first_line(&edit.edit.new_text)),
                        )
                        .child(edit.line_after.clone()),
                )
                .into_any_element(),
        )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.selected_count();
        h_flex()
            .w_full()
            .p_2()
            .gap_2()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                v_flex()
                    .child(Label::new(t!(
                        "{selected} of {total} changes selected",
                        selected = selected,
                        total = self.edits.len()
                    )))
                    .when(self.changes_files, |this| {
                        this.child(
                            Label::new(t!(
                                "Files are renamed too, but only if every change is selected"
                            ))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("discard", t!("Discard"))
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Cancel,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Close))),
                    )
                    .child(
                        Button::new("apply", t!("Apply"))
                            .style(ButtonStyle::Filled)
                            .disabled(selected == 0)
                            .key_binding(KeyBinding::for_action_in(
                                &menu::Confirm,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    ),
            )
    }
}

impl PreviewEdit {
    fn new(edit: RenameEdit, snapshot: &language::BufferSnapshot) -> Self {
        let range = edit.location.range.to_point(snapshot);
        let line_end = Point::new(range.end.row, snapshot.line_len(range.end.row));
        let line_before = snapshot
            .text_for_range(Point::new(range.start.row, 0)..range.start)
            .collect::<String>();
        let line_before = line_before.trim_start();
        let line_before = match line_before.char_indices().rev().nth(MAX_PREFIX_LENGTH) {
            Some((start, _)) => format!("…{}", &line_before[start..]),
            None => line_before.to_string(),
        };
        Self {
            is_selected: true,
            line_number: range.start.row + 1,
            old_text: snapshot.text_for_range(range.clone()).collect(),
            line_before: line_before.into(),
            line_after: snapshot
                .text_for_range(range.end..line_end)
                .collect::<String>()
                .into(),
            edit,
        }
    }
}

impl EventEmitter<Close> for RenamePreview {}

impl Focusable for RenamePreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for RenamePreview {
    type Event = Close;

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.rename.title().into()
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .color(params.text_color())
            .into_any_element()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff))
    }

    fn to_item_events(_: &Close, emit: &mut dyn FnMut(ItemEvent)) {
        emit(ItemEvent::CloseItem);
    }
}

impl Render for RenamePreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("rename-preview")
            .key_context("RenamePreview menu")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(Close)))
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                if this.selected_count() > 0 {
                    this.apply(window, cx);
                }
            }))
            .child(self.render_header(cx))
            .child(
                uniform_list(
                    "rename-changes",
                    self.rows.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        let rows = this.rows.get(range).unwrap_or_default().to_vec();
                        rows.into_iter()
                            .filter_map(|row| match row {
                                Row::File(index) => this.render_file(index, cx),
                                Row::Edit(index) => this.render_edit(index, cx),
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1()
                .p_1()
                .track_scroll(&self.scroll_handle),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}
