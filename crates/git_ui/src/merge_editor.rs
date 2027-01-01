use std::{
    any::{Any, TypeId},
    ops::Range,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use editor::{
    AnchorRangeExt as _, ConflictsOurs, ConflictsTheirs, Editor, EditorEvent, FoldPlaceholder,
    MultiBuffer, RowHighlightOptions, SelectionEffects, ToPoint as _,
    display_map::{
        BlockPlacement, BlockProperties, BlockStyle, Crease, CustomBlockId, DisplayPoint,
        DisplayRow, ToDisplayPoint as _,
    },
    scroll::{Autoscroll, ScrollOffset},
};
use git::repository::RepoPath;
use git_ui_core::file_diff_view::build_buffer_diff;
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Empty, Entity, EventEmitter, FocusHandle,
    Focusable, Pixels, Subscription, Task, WeakEntity, Window,
};
use i18n::t;
use language::{Buffer, Capability, OffsetRangeExt as _, Point, line_diff};
use multi_buffer::MultiBufferRow;
use project::{
    ConflictRegion, ConflictSet, ConflictSetUpdate, Project, ProjectPath,
    git_store::{Repository, RepositoryId},
};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    Item, ItemHandle as _, ItemNavHistory, SaveIntent, Workspace,
    item::{ItemEvent, SaveOptions, WindowTransfer},
    notifications::DetachAndPromptErr as _,
    searchable::SearchableItemHandle,
};
use wu_actions::git::OpenMergeEditor;

use crate::conflict_view::{InMergeEditor, resolve_conflict};

const ALIGN_DEBOUNCE: Duration = Duration::from_millis(100);
const DIVIDER_HEIGHT: Pixels = px(6.);
const MIN_SHARE: f32 = 0.15;

struct DraggedDivider;

/// Rows of one text and the rows of another that took their place
type RowEdits = Vec<(Range<u32>, Range<u32>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Theirs,
    Ours,
    Result,
}

/// How the rows of a side relate to the rows of the result. Unresolved conflicts have both sides in
/// the result, so the side is compared with a text that only has this side of them.
#[derive(Clone, Debug, Default, PartialEq)]
struct Alignment {
    side_to_projection: RowEdits,
    projection_to_result: RowEdits,
}

struct Side {
    editor: Entity<Editor>,
    title: SharedString,
    alignment: Alignment,
    block_ids: Vec<CustomBlockId>,
}

/// Shows both sides of a file with merge conflicts above the result, which is the file itself.
pub(crate) struct MergeEditor {
    project: Entity<Project>,
    repository: Entity<Repository>,
    repository_id: RepositoryId,
    repo_path: RepoPath,
    workspace: WeakEntity<Workspace>,
    theirs: Side,
    ours: Side,
    result: Entity<Editor>,
    buffer: Entity<Buffer>,
    conflict_set: Entity<ConflictSet>,
    folded: Vec<Range<language::Anchor>>,
    /// Where each editor was scrolled to follow another, to tell this from the user scrolling it
    followed_to: [Option<ScrollOffset>; 3],
    sides_share: f32,
    _align: Task<()>,
    _subscriptions: Vec<Subscription>,
}

fn map_row(edits: &[(Range<u32>, Range<u32>)], row: u32) -> u32 {
    let mut shift = 0;
    for (old, new) in edits {
        if row < old.start {
            break;
        }
        if row < old.end {
            return new.start + (row - old.start).min(new.end - new.start);
        }
        shift = i64::from(new.end) - i64::from(old.end);
    }
    u32::try_from(i64::from(row) + shift).unwrap_or_default()
}

fn reversed(edits: &[(Range<u32>, Range<u32>)]) -> RowEdits {
    edits
        .iter()
        .map(|(old, new)| (new.clone(), old.clone()))
        .collect()
}

impl Alignment {
    /// `conflicts` has the whole range of each unresolved conflict and the range of the side in it.
    fn new(side: &str, result: &str, conflicts: &[(Range<usize>, Range<usize>)]) -> Self {
        let mut projection = String::with_capacity(result.len());
        let mut projection_to_result = RowEdits::new();
        let mut copied_to = 0;
        let mut projection_row = 0;
        let mut result_row = 0;
        let rows = |text: &str| text.bytes().filter(|byte| *byte == b'\n').count() as u32;
        for (whole, kept) in conflicts {
            let before = result.get(copied_to..whole.start).unwrap_or_default();
            let kept = result.get(kept.clone()).unwrap_or_default();
            let whole_rows = rows(result.get(whole.clone()).unwrap_or_default());
            projection.push_str(before);
            projection.push_str(kept);
            projection_row += rows(before);
            result_row += rows(before);
            projection_to_result.push((
                projection_row..projection_row + rows(kept),
                result_row..result_row + whole_rows,
            ));
            projection_row += rows(kept);
            result_row += whole_rows;
            copied_to = whole.end;
        }
        projection.push_str(result.get(copied_to..).unwrap_or_default());
        Self {
            side_to_projection: line_diff(side, &projection),
            projection_to_result,
        }
    }

    fn side_to_result(&self, row: u32) -> u32 {
        map_row(
            &self.projection_to_result,
            map_row(&self.side_to_projection, row),
        )
    }

    fn result_to_side(&self, row: u32) -> u32 {
        map_row(
            &reversed(&self.side_to_projection),
            map_row(&reversed(&self.projection_to_result), row),
        )
    }

    /// The rows of the side that are in each unresolved conflict
    fn conflicts_in_side(&self) -> Vec<Range<u32>> {
        let projection_to_side = reversed(&self.side_to_projection);
        self.projection_to_result
            .iter()
            .map(|(rows, _)| {
                let start = map_row(&projection_to_side, rows.start);
                start..map_row(&projection_to_side, rows.end).max(start)
            })
            .collect()
    }
}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &OpenMergeEditor, window, cx| {
        let Some(project_path) = workspace
            .active_item(cx)
            .and_then(|item| item.project_path(cx))
        else {
            return;
        };
        let Some((repository, repo_path)) = workspace
            .project()
            .read(cx)
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&project_path, cx)
        else {
            return;
        };
        MergeEditor::open(repository, repo_path, cx.weak_entity(), window, cx);
    });
}

impl MergeEditor {
    pub(crate) fn open(
        repository: Entity<Repository>,
        repo_path: RepoPath,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        window
            .spawn(cx, async move |cx| {
                Self::load_and_open(repository, repo_path, workspace, cx).await
            })
            .detach_and_prompt_err(
                &t!("Failed to open the merge editor"),
                window,
                cx,
                |error, _, _| Some(error.to_string()),
            );
    }

    async fn load_and_open(
        repository: Entity<Repository>,
        repo_path: RepoPath,
        workspace: WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let existing = workspace.update_in(cx, |workspace, window, cx| {
            let repository_id = repository.read(cx).id;
            let existing = workspace.items_of_type::<Self>(cx).find(|item| {
                let item = item.read(cx);
                item.repository_id == repository_id && item.repo_path == repo_path
            });
            if let Some(existing) = &existing {
                workspace.activate_item(existing, true, true, window, cx);
            }
            existing.is_some()
        })?;
        if existing {
            return Ok(());
        }

        let (is_conflicted, project_path, sides) = repository.update(cx, |repository, cx| {
            (
                repository
                    .status_for_path(&repo_path)
                    .is_some_and(|entry| entry.status.is_conflicted()),
                repository.repo_path_to_project_path(&repo_path, cx),
                repository.load_conflict_sides(repo_path.clone(), cx),
            )
        });
        anyhow::ensure!(is_conflicted, t!("This file has no merge conflicts."));
        let project_path = project_path.context("the file is not in the project")?;
        let sides = sides.await?;
        let (Some(ours), Some(theirs)) = (sides.ours, sides.theirs) else {
            anyhow::bail!(t!(
                "One side deleted this file, so there are no lines to merge. Keep or delete the file, then stage it."
            ));
        };
        let base = sides.base.unwrap_or_default();

        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await?;
        let conflict_set = project
            .read_with(cx, |project, _| project.git_store().clone())
            .update(cx, |git_store, cx| {
                git_store.open_conflict_set(buffer.clone(), cx)
            })
            .await;
        let language = buffer.read_with(cx, |buffer, _| buffer.language().cloned());
        let base_buffer = cx.new(|cx| Buffer::local(base, cx));
        let mut multibuffers = Vec::new();
        for text in [theirs, ours] {
            let side = cx.new(|cx| {
                let mut side = Buffer::local(text, cx);
                side.set_language(language.clone(), cx);
                side.set_capability(Capability::ReadOnly, cx);
                side
            });
            let diff = build_buffer_diff(&base_buffer, &side, cx).await?;
            multibuffers.push(cx.new(|cx| {
                let mut multibuffer = MultiBuffer::singleton(side, cx);
                multibuffer.add_diff(diff, cx);
                multibuffer
            }));
        }
        let [theirs, ours] = <[_; 2]>::try_from(multibuffers)
            .map_err(|_| anyhow::anyhow!("both sides should be loaded"))?;

        workspace.update_in(cx, |workspace, window, cx| {
            let workspace_handle = cx.weak_entity();
            let view = cx.new(|cx| {
                Self::new(
                    project,
                    repository,
                    repo_path,
                    workspace_handle,
                    [theirs, ours],
                    buffer,
                    conflict_set,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        project: Entity<Project>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        workspace: WeakEntity<Workspace>,
        [theirs, ours]: [Entity<MultiBuffer>; 2],
        buffer: Entity<Buffer>,
        conflict_set: Entity<ConflictSet>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let result = cx.new(|cx| {
            let mut editor = Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx);
            editor.register_addon(InMergeEditor);
            editor.set_should_serialize(false, cx);
            editor
        });
        let first_conflict = conflict_set.read(cx).snapshot().conflicts.first().cloned();
        let mut side = |multibuffer: Entity<MultiBuffer>, title: SharedString| Side {
            editor: cx.new(|cx| {
                let mut editor =
                    Editor::for_multibuffer(multibuffer, Some(project.clone()), window, cx);
                editor.set_read_only(true);
                editor.set_should_serialize(false, cx);
                editor.disable_diagnostics(cx);
                editor
            }),
            title,
            alignment: Alignment::default(),
            block_ids: Vec::new(),
        };
        let theirs = side(
            theirs,
            match &first_conflict {
                Some(conflict) => {
                    t!("Incoming: {branch}", branch = conflict.theirs_branch_name)
                }
                None => t!("Incoming"),
            },
        );
        let ours = side(
            ours,
            match &first_conflict {
                Some(conflict) => {
                    t!("Current: {branch}", branch = conflict.ours_branch_name)
                }
                None => t!("Current"),
            },
        );

        let mut subscriptions = vec![
            cx.subscribe_in(
                &conflict_set,
                window,
                |this, _, _: &ConflictSetUpdate, window, cx| this.conflicts_changed(window, cx),
            ),
            cx.observe(&repository, |_, _, cx| cx.notify()),
            cx.subscribe_in(&buffer, window, |this, _, event, window, cx| {
                if matches!(event, language::BufferEvent::Edited { .. }) {
                    this.align(Some(ALIGN_DEBOUNCE), window, cx);
                }
            }),
            cx.subscribe(&result, |_, _, event: &EditorEvent, cx| {
                cx.emit(event.clone());
            }),
        ];
        for (pane, editor) in [
            (Pane::Theirs, &theirs.editor),
            (Pane::Ours, &ours.editor),
            (Pane::Result, &result),
        ] {
            subscriptions.push(cx.subscribe_in(
                editor,
                window,
                move |this, _, event: &EditorEvent, window, cx| {
                    if matches!(event, EditorEvent::ScrollPositionChanged { .. }) {
                        this.scrolled(pane, window, cx);
                    }
                },
            ));
        }

        let mut this = Self {
            project,
            repository_id: repository.read(cx).id,
            repository,
            repo_path,
            workspace,
            theirs,
            ours,
            result,
            buffer,
            conflict_set,
            folded: Vec::new(),
            followed_to: [None; 3],
            sides_share: 0.5,
            _align: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.conflicts_changed(window, cx);
        this.result.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let start = first_conflict
                .and_then(|conflict| snapshot.buffer_anchor_range_to_anchor_range(conflict.range))
                .map(|range| range.start.to_point(&snapshot));
            if let Some(start) = start {
                move_cursor(editor, start, window, cx);
            }
        });
        this
    }

    fn conflicts(&self, cx: &App) -> Arc<[ConflictRegion]> {
        self.conflict_set.read(cx).snapshot().conflicts
    }

    fn editor(&self, pane: Pane) -> &Entity<Editor> {
        match pane {
            Pane::Theirs => &self.theirs.editor,
            Pane::Ours => &self.ours.editor,
            Pane::Result => &self.result,
        }
    }

    fn conflicts_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.fold_conflicts(window, cx);
        self.align(None, window, cx);
        cx.notify();
    }

    /// The sides are above, so the result only shows where something still has to be chosen.
    fn fold_conflicts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let conflicts = self.conflicts(cx);
        let ranges = conflicts
            .iter()
            .map(|conflict| conflict.range.clone())
            .collect::<Vec<_>>();
        let added = ranges
            .iter()
            .filter(|range| !self.folded.contains(range))
            .cloned()
            .collect::<Vec<_>>();
        let resolved = std::mem::take(&mut self.folded)
            .into_iter()
            .filter(|range| !ranges.contains(range))
            .collect::<Vec<_>>();
        self.folded = ranges;
        self.result.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let resolved = resolved
                .into_iter()
                .filter_map(|range| snapshot.buffer_anchor_range_to_anchor_range(range))
                .collect::<Vec<_>>();
            editor.unfold_ranges(&resolved, false, false, cx);
            let result = cx.weak_entity();
            let creases = added
                .into_iter()
                .filter_map(|range| {
                    let range = snapshot
                        .buffer_anchor_range_to_anchor_range(range)?
                        .to_point(&snapshot);
                    let end = if range.end.column == 0 && range.end.row > range.start.row {
                        let row = range.end.row - 1;
                        Point::new(row, snapshot.line_len(MultiBufferRow(row)))
                    } else {
                        range.end
                    };
                    Some(Crease::simple(
                        range.start..end,
                        conflict_placeholder(result.clone()),
                    ))
                })
                .collect();
            editor.fold_creases(creases, false, window, cx);
        });
    }

    fn align(&mut self, delay: Option<Duration>, window: &mut Window, cx: &mut Context<Self>) {
        self._align = cx.spawn_in(window, async move |this, cx| {
            let aligned: Result<()> = async {
                if let Some(delay) = delay {
                    cx.background_executor().timer(delay).await;
                }
                let (conflicts, alignments) =
                    this.read_with(cx, |this, cx| this.compute_alignments(cx))?;
                let [theirs, ours] = alignments.await;
                this.update_in(cx, |this, window, cx| {
                    this.theirs.alignment = theirs;
                    this.ours.alignment = ours;
                    this.mark_conflicts_in_sides(&conflicts, cx);
                    this.scrolled(Pane::Result, window, cx);
                })
            }
            .await;
            aligned.log_err();
        });
    }

    fn compute_alignments(&self, cx: &App) -> (Arc<[ConflictRegion]>, Task<[Alignment; 2]>) {
        let conflicts = self.conflicts(cx);
        let result = self.buffer.read(cx).text_snapshot();
        let text = |side: &Side| side.editor.read(cx).buffer().read(cx).snapshot(cx).text();
        let theirs = text(&self.theirs);
        let ours = text(&self.ours);
        let alignments = cx.background_spawn({
            let conflicts = conflicts.clone();
            async move {
                let result_text = result.text();
                let ranges = |side: fn(&ConflictRegion) -> &Range<language::Anchor>| {
                    conflicts
                        .iter()
                        .map(|conflict| {
                            (
                                conflict.range.to_offset(&result),
                                side(conflict).to_offset(&result),
                            )
                        })
                        .collect::<Vec<_>>()
                };
                [
                    Alignment::new(&theirs, &result_text, &ranges(|conflict| &conflict.theirs)),
                    Alignment::new(&ours, &result_text, &ranges(|conflict| &conflict.ours)),
                ]
            }
        });
        (conflicts, alignments)
    }

    fn mark_conflicts_in_sides(&mut self, conflicts: &[ConflictRegion], cx: &mut Context<Self>) {
        let result = self.result.downgrade();
        for (side, is_ours) in [(&mut self.theirs, false), (&mut self.ours, true)] {
            let rows = side.alignment.conflicts_in_side();
            let old_blocks = std::mem::take(&mut side.block_ids);
            side.block_ids = side.editor.update(cx, |editor, cx| {
                editor.remove_blocks(old_blocks.into_iter().collect(), None, cx);
                editor.clear_row_highlights::<ConflictsOurs>();
                editor.clear_row_highlights::<ConflictsTheirs>();
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let mut blocks = Vec::new();
                for (conflict, rows) in conflicts.iter().zip(rows) {
                    let start = Point::new(rows.start, 0).min(snapshot.max_point());
                    let end = Point::new(rows.end, 0).min(snapshot.max_point());
                    let range = snapshot.anchor_before(start)..snapshot.anchor_before(end);
                    let options = RowHighlightOptions {
                        include_gutter: false,
                        ..Default::default()
                    };
                    if rows.is_empty() {
                        // This side deleted the lines, so there is nothing to color.
                    } else if is_ours {
                        editor.highlight_rows::<ConflictsOurs>(
                            range.clone(),
                            |cx| cx.theme().colors().version_control_conflict_marker_ours,
                            options,
                            cx,
                        );
                    } else {
                        editor.highlight_rows::<ConflictsTheirs>(
                            range.clone(),
                            |cx| cx.theme().colors().version_control_conflict_marker_theirs,
                            options,
                            cx,
                        );
                    }
                    blocks.push(BlockProperties {
                        placement: BlockPlacement::Above(range.start),
                        height: Some(1),
                        style: BlockStyle::Sticky,
                        render: Arc::new({
                            let conflict = conflict.clone();
                            let result = result.clone();
                            move |cx| {
                                h_flex()
                                    .id(cx.block_id)
                                    .h(cx.line_height)
                                    .ml(cx.margins.gutter.width)
                                    .child(accept_button(
                                        conflict.clone(),
                                        is_ours,
                                        rows.is_empty(),
                                        result.clone(),
                                    ))
                                    .into_any()
                            }
                        }),
                        priority: 0,
                    });
                }
                editor.insert_blocks(blocks, None, cx)
            });
        }
        cx.notify();
    }

    fn scrolled(&mut self, source: Pane, window: &mut Window, cx: &mut Context<Self>) {
        let position = self
            .editor(source)
            .update(cx, |editor, cx| editor.scroll_position(cx).y);
        if self.followed_to[source as usize] == Some(position) {
            return;
        }
        self.followed_to[source as usize] = Some(position);
        let row = self.editor(source).update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            DisplayPoint::new(DisplayRow(position as u32), 0)
                .to_point(&snapshot)
                .row
        });
        let result_row = match source {
            Pane::Theirs => self.theirs.alignment.side_to_result(row),
            Pane::Ours => self.ours.alignment.side_to_result(row),
            Pane::Result => row,
        };
        for (target, row) in [
            (
                Pane::Theirs,
                self.theirs.alignment.result_to_side(result_row),
            ),
            (Pane::Ours, self.ours.alignment.result_to_side(result_row)),
            (Pane::Result, result_row),
        ] {
            if target == source {
                continue;
            }
            let position = self.editor(target).update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let point = Point::new(row, 0).min(snapshot.buffer_snapshot().max_point());
                let display_row = point.to_display_point(&snapshot).row();
                let mut position_in_target = editor.scroll_position(cx);
                position_in_target.y = display_row.0 as ScrollOffset + position.fract();
                editor.set_scroll_position(position_in_target, window, cx);
                editor.scroll_position(cx).y
            });
            self.followed_to[target as usize] = Some(position);
        }
    }

    fn go_to_conflict(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let conflicts = self.conflicts(cx);
        self.result.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let cursor = editor.selections.newest_anchor().head().to_point(&snapshot);
            let starts = conflicts
                .iter()
                .filter_map(|conflict| {
                    let range =
                        snapshot.buffer_anchor_range_to_anchor_range(conflict.range.clone())?;
                    Some(range.start.to_point(&snapshot))
                })
                .collect::<Vec<_>>();
            let target = if forward {
                starts
                    .iter()
                    .find(|start| **start > cursor)
                    .or_else(|| starts.first())
            } else {
                starts
                    .iter()
                    .rev()
                    .find(|start| **start < cursor)
                    .or_else(|| starts.last())
            };
            if let Some(target) = target {
                move_cursor(editor, *target, window, cx);
            }
        });
    }

    fn complete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.conflicts(cx).is_empty() {
            return;
        }
        let save = self.result.update(cx, |editor, cx| {
            editor.save(SaveOptions::default(), self.project.clone(), window, cx)
        });
        let repository = self.repository.clone();
        let repo_path = self.repo_path.clone();
        let workspace = self.workspace.clone();
        let item_id = cx.entity_id();
        cx.spawn_in(window, async move |_, cx| {
            save.await?;
            repository
                .update(cx, |repository, cx| {
                    repository.stage_entries(vec![repo_path], cx)
                })
                .await?;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    let pane = workspace
                        .panes()
                        .iter()
                        .find(|pane| pane.read(cx).items().any(|item| item.item_id() == item_id))
                        .cloned()?;
                    Some(pane.update(cx, |pane, cx| {
                        pane.close_item_by_id(item_id, SaveIntent::Close, window, cx)
                    }))
                })?
                .context("the merge editor is not in a pane")?
                .await
        })
        .detach_and_prompt_err(
            &t!("Failed to complete the merge"),
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let remaining = self.conflicts(cx).len();
        let path = SharedString::from(self.repo_path.as_unix_str().to_string());
        h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new(path).size(LabelSize::Small).truncate())
            .child(
                Label::new(match remaining {
                    0 => t!("No conflicts left"),
                    1 => t!("1 conflict left"),
                    _ => t!("{count} conflicts left", count = remaining),
                })
                .size(LabelSize::Small)
                .color(if remaining == 0 {
                    Color::Success
                } else {
                    Color::Warning
                }),
            )
            .child(div().flex_1())
            .child(
                IconButton::new("previous-conflict", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .disabled(remaining == 0)
                    .tooltip(Tooltip::text(t!("Previous Conflict")))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.go_to_conflict(false, window, cx)),
                    ),
            )
            .child(
                IconButton::new("next-conflict", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .disabled(remaining == 0)
                    .tooltip(Tooltip::text(t!("Next Conflict")))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.go_to_conflict(true, window, cx)),
                    ),
            )
            .child(
                Button::new("complete-merge", t!("Complete Merge"))
                    .style(ButtonStyle::Filled)
                    .label_size(LabelSize::Small)
                    .disabled(remaining > 0)
                    .tooltip(Tooltip::text(t!("Save the result and stage the file")))
                    .on_click(cx.listener(|this, _, window, cx| this.complete(window, cx))),
            )
    }

    fn render_side(&self, side: &Side, cx: &App) -> impl IntoElement {
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(render_title(side.title.clone(), cx))
            .child(div().flex_1().min_h_0().child(side.editor.clone()))
    }

    fn render_divider(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("merge-editor-divider")
            .flex_none()
            .w_full()
            .h(DIVIDER_HEIGHT)
            .bg(cx.theme().colors().border)
            .cursor_row_resize()
            .on_drag(DraggedDivider, |_, _, _, cx| cx.new(|_| Empty))
    }
}

fn move_cursor(editor: &mut Editor, target: Point, window: &mut Window, cx: &mut Context<Editor>) {
    editor.change_selections(
        SelectionEffects::scroll(Autoscroll::center()),
        window,
        cx,
        |selections| selections.select_ranges([target..target]),
    );
}

fn render_title(title: SharedString, cx: &App) -> impl IntoElement {
    h_flex()
        .flex_none()
        .w_full()
        .px_2()
        .py_0p5()
        .bg(cx.theme().colors().tab_bar_background)
        .child(
            Label::new(title)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate(),
        )
}

fn accept_button(
    conflict: ConflictRegion,
    is_ours: bool,
    is_deletion: bool,
    result: WeakEntity<Editor>,
) -> impl IntoElement {
    let label = match (is_ours, is_deletion) {
        (true, false) => t!("Accept Current"),
        (true, true) => t!("Accept Current (deleted)"),
        (false, false) => t!("Accept Incoming"),
        (false, true) => t!("Accept Incoming (deleted)"),
    };
    Button::new("accept", label)
        .label_size(LabelSize::Small)
        .on_click(move |_, window, cx| {
            let kept = if is_ours {
                conflict.ours.clone()
            } else {
                conflict.theirs.clone()
            };
            resolve_conflict(result.clone(), conflict.clone(), vec![kept], window, cx).detach();
        })
}

fn conflict_placeholder(result: WeakEntity<Editor>) -> FoldPlaceholder {
    FoldPlaceholder {
        constrain_width: false,
        merge_adjacent: false,
        type_tag: Some(TypeId::of::<MergeEditor>()),
        render: Arc::new(move |fold_id, range, cx| {
            let result = result.clone();
            FoldPlaceholder::fold_element(fold_id, cx)
                .px_1()
                .child(t!("Unresolved conflict. Click to edit it by hand."))
                .on_click(move |_, _, cx| {
                    result
                        .update(cx, |editor, cx| {
                            editor.unfold_ranges(std::slice::from_ref(&range), true, false, cx)
                        })
                        .log_err();
                    cx.stop_propagation();
                })
                .into_any_element()
        }),
        ..Default::default()
    }
}

impl EventEmitter<EditorEvent> for MergeEditor {}

impl Focusable for MergeEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.result.focus_handle(cx)
    }
}

impl Render for MergeEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(cx))
            .child(
                v_flex()
                    .id("merge-editor-panes")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .on_drag_move(cx.listener(
                        |this, event: &gpui::DragMoveEvent<DraggedDivider>, _, cx| {
                            let offset = event.event.position.y - event.bounds.top();
                            this.sides_share = (offset / event.bounds.size.height)
                                .clamp(MIN_SHARE, 1. - MIN_SHARE);
                            cx.notify();
                        },
                    ))
                    .child(
                        h_flex()
                            .flex_none()
                            .w_full()
                            .h(relative(self.sides_share))
                            .child(self.render_side(&self.theirs, cx))
                            .child(
                                div()
                                    .flex_none()
                                    .w_px()
                                    .h_full()
                                    .bg(cx.theme().colors().border),
                            )
                            .child(self.render_side(&self.ours, cx)),
                    )
                    .child(self.render_divider(cx))
                    .child(render_title(t!("Result"), cx))
                    .child(div().flex_1().min_h_0().child(self.result.clone())),
            )
    }
}

impl Item for MergeEditor {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitBranch).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let name = self.repo_path.file_name().unwrap_or_default();
        t!("Merging: {file}", file = name)
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.repo_path.as_unix_str().to_string().into())
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.result
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        _: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.result.clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.result.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.result.for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.result.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.result.update(cx, |editor, _| {
            editor.set_nav_history(Some(nav_history));
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.result
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn window_transfer(&self, _: &App) -> WindowTransfer {
        WindowTransfer::Copy
    }

    fn open_in_window(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let sides = [&self.theirs, &self.ours].map(|side| side.editor.read(cx).buffer().clone());
        Task::ready(Some(cx.new(|cx| {
            Self::new(
                self.project.clone(),
                self.repository.clone(),
                self.repo_path.clone(),
                workspace.downgrade(),
                sides,
                self.buffer.clone(),
                self.conflict_set.clone(),
                window,
                cx,
            )
        })))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.result.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.buffer.read(cx).is_dirty()
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.buffer.read(cx).has_conflict()
    }

    fn can_save(&self, cx: &App) -> bool {
        self.result.read(cx).can_save(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.result
            .update(cx, |editor, cx| editor.save(options, project, window, cx))
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.result
            .update(cx, |editor, cx| editor.reload(project, window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use git::status::{UnmergedStatus, UnmergedStatusCode};
    use gpui::TestAppContext;
    use project::project_settings::ProjectSettings;
    use serde_json::json;
    use settings::{Settings as _, SettingsStore};
    use std::path::Path;
    use util::{path, rel_path::rel_path};
    use workspace::MultiWorkspace;

    const BASE: &str = "start\nbase\nmiddle\nbase 2\nend\n";
    const OURS: &str = "start\nshared\nours\nmiddle\nend\nour end\n";
    const THEIRS: &str = "their start\nstart\nshared\ntheirs\nmiddle\ntheirs 2\nend\n";
    const RESULT: &str = "their start\nstart\n<<<<<<< HEAD\nshared\nours\n=======\nshared\ntheirs\n>>>>>>> feature\nmiddle\n<<<<<<< HEAD\n=======\ntheirs 2\n>>>>>>> feature\nend\nour end\n";

    #[test]
    fn test_alignment() {
        let find = |text: &str| {
            let start = RESULT.find(text).expect("in the result");
            start..start + text.len()
        };
        let first = find("<<<<<<< HEAD\nshared\nours\n=======\nshared\ntheirs\n>>>>>>> feature\n");
        let second = find("<<<<<<< HEAD\n=======\ntheirs 2\n>>>>>>> feature\n");
        let deleted = second.start + "<<<<<<< HEAD\n".len();
        let ours = Alignment::new(
            OURS,
            RESULT,
            &[
                (first.clone(), find("shared\nours\n")),
                (second.clone(), deleted..deleted),
            ],
        );
        assert_eq!(ours.conflicts_in_side(), [1..3, 4..4]);
        assert_eq!(
            [0, 1, 3, 4, 5].map(|row| ours.side_to_result(row)),
            [1, 2, 9, 14, 15]
        );
        assert_eq!(
            [1, 2, 9, 10, 14].map(|row| ours.result_to_side(row)),
            [0, 1, 3, 4, 4]
        );

        let theirs = Alignment::new(
            THEIRS,
            RESULT,
            &[
                (first, find("shared\ntheirs\n")),
                (second, find("theirs 2\n")),
            ],
        );
        assert_eq!(theirs.conflicts_in_side(), [2..4, 5..6]);
        assert_eq!(theirs.side_to_result(6), 14);
        assert_eq!(theirs.result_to_side(9), 4);
    }

    #[gpui::test]
    async fn test_choosing_sides_and_completing(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            ProjectSettings::register(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "file.txt": RESULT, "other.txt": "" }),
        )
        .await;
        let dot_git = Path::new(path!("/project/.git"));
        let repo_path = RepoPath::new("file.txt").expect("valid path");
        fs.set_unmerged_paths_for_repo(
            dot_git,
            &[(
                repo_path.clone(),
                UnmergedStatus {
                    first_head: UnmergedStatusCode::Updated,
                    second_head: UnmergedStatusCode::Updated,
                },
            )],
        );
        fs.set_conflict_sides_for_repo(
            dot_git,
            [(
                repo_path,
                [BASE, OURS, THEIRS].map(|text| Some(text.to_string())),
            )],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let worktree_id = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().expect("a worktree");
            worktree.read(cx).id()
        });
        let open = |name: &'static str, cx: &mut gpui::VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path(name)), None, true, window, cx)
            })
        };

        open("other.txt", cx).await.expect("opens");
        cx.dispatch_action(OpenMergeEditor);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt(), "this file has no conflicts");
        cx.simulate_prompt_answer("OK");

        open("file.txt", cx).await.expect("opens");
        cx.dispatch_action(OpenMergeEditor);
        cx.run_until_parked();
        let view = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<MergeEditor>(cx)
                .expect("the merge editor is open")
        });
        let state = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            view.update(cx, |view, cx| {
                let shown = view.result.update(cx, |editor, cx| editor.display_text(cx));
                (view.conflicts(cx).len(), shown.matches("⋯").count())
            })
        };
        assert_eq!(state(cx), (2, 2), "both conflicts are folded");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.theirs.editor.read(cx).text(cx), THEIRS);
            assert_eq!(view.theirs.title, "Incoming: feature");
            assert_eq!(view.ours.editor.read(cx).text(cx), OURS);
            assert_eq!(view.ours.title, "Current: HEAD");
            assert_eq!(view.ours.alignment.conflicts_in_side(), [1..3, 4..4]);
            assert_eq!(view.ours.block_ids.len(), 2);
        });

        let accept = |index: usize, is_ours: bool, cx: &mut gpui::VisualTestContext| {
            let (result, conflict) = view.read_with(cx, |view, cx| {
                (view.result.downgrade(), view.conflicts(cx)[index].clone())
            });
            let kept = if is_ours {
                conflict.ours.clone()
            } else {
                conflict.theirs.clone()
            };
            cx.update(|window, cx| {
                resolve_conflict(result, conflict, vec![kept], window, cx).detach()
            });
        };
        accept(0, true, cx);
        assert_eq!(state(cx), (1, 1));
        view.update_in(cx, |view, window, cx| view.complete(window, cx));
        assert_eq!(state(cx), (1, 1), "a conflict is left, so nothing happens");
        accept(0, false, cx);
        assert_eq!(state(cx), (0, 0));

        view.update_in(cx, |view, window, cx| {
            view.result.update(cx, |editor, cx| {
                editor.undo(&editor::actions::Undo, window, cx)
            })
        });
        assert_eq!(state(cx).0, 1, "undoing brings the conflict back");
        accept(0, false, cx);
        cx.run_until_parked();

        view.update_in(cx, |view, window, cx| view.complete(window, cx));
        cx.run_until_parked();
        assert_eq!(
            fs.load(Path::new(path!("/project/file.txt")))
                .await
                .expect("the file exists"),
            "their start\nstart\nshared\nours\nmiddle\ntheirs 2\nend\nour end\n"
        );
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<MergeEditor>(cx).is_none());
        });
    }
}
