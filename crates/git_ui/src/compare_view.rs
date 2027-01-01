//! The differences between two branches or commits.

use std::{
    any::{Any, TypeId},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use editor::{
    Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer, SplittableEditor,
};
use git::Oid;
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, Global, IntoElement, ParentElement, Render, SharedString, Styled, Task, WeakEntity,
    Window,
};
use i18n::t;
use language::Capability;
use project::{
    Project,
    git_store::{CommitDiff, Repository},
};
use settings::Settings as _;
use ui::{Checkbox, ToggleState, Tooltip, prelude::*};
use util::truncate_and_trailoff;
use workspace::{
    Item, ItemNavHistory, Workspace,
    item::{ItemEvent, TabTooltipContent, WindowTransfer},
    notifications::DetachAndPromptErr as _,
    searchable::SearchableItemHandle,
};
use wu_actions::git::CompareBranches;

use crate::{commit_view::show_files, picker_prompt};

/// The commit that the next one can be compared with
struct SelectedForCompare {
    repository: EntityId,
    commit: Oid,
}

impl Global for SelectedForCompare {}

pub(crate) struct CompareView {
    base: SharedString,
    head: SharedString,
    /// Leaves out what only the base changed since the two were split.
    from_merge_base: bool,
    project: Entity<Project>,
    repository: Entity<Repository>,
    editor: Entity<SplittableEditor>,
    file_count: usize,
    is_loading: bool,
    error: Option<SharedString>,
    _load: Task<()>,
}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &CompareBranches, window, cx| {
        let Some(repository) = workspace.project().read(cx).active_repository(cx) else {
            return;
        };
        choose_and_compare(None, repository, cx.weak_entity(), window, cx);
    });
}

pub(crate) fn select_for_compare(commit: Oid, repository: &Entity<Repository>, cx: &mut App) {
    cx.set_global(SelectedForCompare {
        repository: repository.entity_id(),
        commit,
    });
}

/// The commit that `commit` can be compared with
pub(crate) fn selected_for_compare(commit: Oid, repository: EntityId, cx: &App) -> Option<Oid> {
    let selected = cx.try_global::<SelectedForCompare>()?;
    (selected.repository == repository && selected.commit != commit).then_some(selected.commit)
}

/// Compares `base` with a branch that the user chooses, or two of them if there is no base.
pub(crate) fn choose_and_compare(
    base: Option<Oid>,
    repository: Entity<Repository>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let branches = repository
                .update(cx, |repository, _| repository.branches())
                .await??;
            let mut names = branches
                .branches
                .iter()
                .map(|branch| SharedString::from(branch.name().to_string()))
                .collect::<Vec<_>>();
            let from_merge_base = base.is_none();
            let base = match base {
                Some(base) => base.display_short().into(),
                None => {
                    anyhow::ensure!(
                        names.len() > 1,
                        "{}",
                        t!("This repository has no other branch to compare with.")
                    );
                    let choice = cx.update(|window, cx| {
                        picker_prompt::prompt(
                            &t!("Select the branch to start from…"),
                            names.clone(),
                            workspace.clone(),
                            window,
                            cx,
                        )
                    })?;
                    let Some(index) = choice.await.filter(|index| *index < names.len()) else {
                        return Ok(());
                    };
                    names.remove(index)
                }
            };
            let choice = cx.update(|window, cx| {
                picker_prompt::prompt(
                    &t!("Select the branch to compare with {base}…", base = base),
                    names.clone(),
                    workspace.clone(),
                    window,
                    cx,
                )
            })?;
            let Some(head) = choice.await.and_then(|index| names.get(index).cloned()) else {
                return Ok(());
            };
            workspace.update_in(cx, |workspace, window, cx| {
                open(
                    base,
                    head,
                    from_merge_base,
                    repository,
                    workspace,
                    window,
                    cx,
                );
            })
        })
        .detach_and_prompt_err(&t!("Failed to compare"), window, cx, |error, _, _| {
            Some(error.to_string())
        });
}

pub(crate) fn open(
    base: SharedString,
    head: SharedString,
    from_merge_base: bool,
    repository: Entity<Repository>,
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace.items_of_type::<CompareView>(cx).find(|view| {
        let view = view.read(cx);
        view.base == base && view.head == head && view.repository == repository
    });
    if let Some(existing) = existing {
        workspace.activate_item(&existing, true, true, window, cx);
        existing.update(cx, |view, cx| view.load(window, cx));
        return;
    }
    let project = workspace.project().clone();
    let workspace_entity = cx.entity();
    let view = cx.new(|cx| {
        let mut view = CompareView::new(
            base,
            head,
            from_merge_base,
            project,
            repository,
            workspace_entity,
            window,
            cx,
        );
        view.load(window, cx);
        view
    });
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

impl CompareView {
    fn new(
        base: SharedString,
        head: SharedString,
        from_merge_base: bool,
        project: Entity<Project>,
        repository: Entity<Repository>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer,
                project.clone(),
                workspace,
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_show_bookmarks(false, cx);
                editor.set_show_breakpoints(false, cx);
            });
            editor
        });
        cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            cx.emit(event.clone())
        })
        .detach();
        Self {
            base,
            head,
            from_merge_base,
            project,
            repository,
            editor,
            file_count: 0,
            is_loading: true,
            error: None,
            _load: Task::ready(()),
        }
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_loading = true;
        self.error = None;
        let changes = self.repository.read(cx).load_changes_between(
            self.base.to_string(),
            self.head.to_string(),
            self.from_merge_base,
            cx,
        );
        self._load = cx.spawn_in(window, async move |this, cx| {
            let loaded: Result<()> =
                async { Self::show_changes(&this, changes.await?, cx).await }.await;
            this.update(cx, |this, cx| {
                this.is_loading = false;
                if let Err(error) = loaded {
                    log::error!("Failed to compare: {error:?}");
                    this.error = Some(error.to_string().into());
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    async fn show_changes(
        this: &WeakEntity<Self>,
        changes: CommitDiff,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let (editor, project, repository) = this.update(cx, |this, cx| {
            this.file_count = changes.files.len();
            let multibuffer = this.editor.read(cx).rhs_editor().read(cx).buffer().clone();
            let snapshot = multibuffer.read(cx).snapshot(cx);
            let shown_paths = snapshot
                .excerpts()
                .filter_map(|excerpt| snapshot.path_for_buffer(excerpt.context.start.buffer_id))
                .cloned()
                .collect::<HashSet<_>>();
            this.editor.update(cx, |editor, cx| {
                for path in shown_paths {
                    editor.remove_excerpts_for_path(path, cx);
                }
            });
            cx.notify();
            (
                this.editor.clone(),
                this.project.clone(),
                this.repository.clone(),
            )
        })?;
        show_files(
            &editor,
            changes.files,
            None,
            &repository,
            &project,
            &HashMap::default(),
            |_, _| Ok(()),
            cx,
        )
        .await
        .context("showing the changes")?;
        Ok(())
    }

    fn swap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.base, &mut self.head);
        cx.emit(EditorEvent::TitleChanged);
        self.load(window, cx);
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let status = if self.is_loading {
            Some(t!("Loading the changes…"))
        } else if self.error.is_some() {
            None
        } else if self.file_count == 0 {
            Some(t!("No differences"))
        } else {
            Some(t!("{count} changed files", count = self.file_count))
        };
        h_flex()
            .flex_none()
            .w_full()
            .p_2()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(Label::new(format!("{} → {}", self.base, self.head)).truncate())
                    .children(status.map(|status| {
                        Label::new(status)
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    })),
            )
            .child(
                Checkbox::new("from-merge-base", self.from_merge_base.into())
                    .label(t!("Only changes since they split"))
                    .tooltip(Tooltip::text(t!(
                        "Leave out what changed only on {base}",
                        base = self.base
                    )))
                    .on_click(cx.listener(|this, state: &ToggleState, window, cx| {
                        this.from_merge_base = *state == ToggleState::Selected;
                        this.load(window, cx);
                    })),
            )
            .child(
                Button::new("swap", t!("Swap Sides"))
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| this.swap(window, cx))),
            )
            .child(
                IconButton::new("refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(self.is_loading)
                    .tooltip(Tooltip::text(t!("Refresh")))
                    .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
            )
    }
}

impl EventEmitter<EditorEvent> for CompareView {}

impl Focusable for CompareView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for CompareView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.editor.read(cx).rhs_editor().read(cx).is_empty(cx);
        v_flex()
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(cx))
            .children(
                self.error
                    .clone()
                    .map(|error| div().p_2().child(Label::new(error).color(Color::Error))),
            )
            .when(!is_empty, |this| {
                this.child(div().flex_1().min_h_0().child(self.editor.clone()))
            })
    }
}

impl Item for CompareView {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        format!(
            "{} → {}",
            truncate_and_trailoff(&self.base, 20),
            truncate_and_trailoff(&self.head, 20)
        )
        .into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        Some(TabTooltipContent::Text(
            format!("{} → {}", self.base, self.head).into(),
        ))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<SplittableEditor>() {
            Some(self.editor.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.read(cx).rhs_editor().clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            });
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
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
        Task::ready(Some(cx.new(|cx| {
            let mut view = Self::new(
                self.base.clone(),
                self.head.clone(),
                self.from_merge_base,
                self.project.clone(),
                self.repository.clone(),
                workspace,
                window,
                cx,
            );
            view.load(window, cx);
            view
        })))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_compare(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {}, "a.txt": "new\n" }))
            .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_for_repo(dot_git, &[("a.txt", "new\n".into())], "feature");
        fs.set_merge_base_content_for_repo(dot_git, &[("a.txt", "old\n".into())]);
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |workspace, _| workspace.workspace().clone())
            .expect("a workspace");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("a repository");

        workspace.update_in(cx, |workspace, window, cx| {
            open(
                "main".into(),
                "feature".into(),
                true,
                repository.clone(),
                workspace,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<CompareView>(cx)
            })
            .expect("the comparison should be open");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.error, None);
            assert!(!view.is_loading);
            assert_eq!(view.file_count, 1);
            assert_eq!(view.tab_content_text(0, cx), "main → feature");
            let text = view.editor.read(cx).rhs_editor().read(cx).text(cx);
            assert!(text.contains("new"), "the new version is shown: {text:?}");
        });

        // Nothing is different any more, so nothing of the old comparison may stay.
        fs.set_merge_base_content_for_repo(dot_git, &[("a.txt", "new\n".into())]);
        view.update_in(cx, |view, window, cx| view.load(window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.file_count, 0);
            assert!(view.editor.read(cx).rhs_editor().read(cx).is_empty(cx));
        });

        view.update_in(cx, |view, window, cx| view.swap(window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.tab_content_text(0, cx), "feature → main");
        });
    }

    #[gpui::test]
    fn test_selected_for_compare(cx: &mut TestAppContext) {
        let first = Oid::from_bytes(&[1; 20]).expect("an ID");
        let second = Oid::from_bytes(&[2; 20]).expect("an ID");
        let repository = cx.update(|cx| cx.new(|_| ()).entity_id());
        let other_repository = cx.update(|cx| cx.new(|_| ()).entity_id());
        cx.update(|cx| {
            assert_eq!(selected_for_compare(first, repository, cx), None);
            cx.set_global(SelectedForCompare {
                repository,
                commit: first,
            });
            assert_eq!(selected_for_compare(second, repository, cx), Some(first));
            assert_eq!(selected_for_compare(first, repository, cx), None);
            assert_eq!(selected_for_compare(second, other_repository, cx), None);
        });
    }
}
