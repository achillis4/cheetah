use crate::{
    commit_view::CommitView,
    git_panel::GitStatusEntry,
    saved_versions,
    solo_diff_view::{SoloDiffBase, SoloDiffView},
};
use db::kvp::KeyValueStore;
use git::{
    Oid,
    repository::{LogOrder, LogSource, RepoPath},
};
use gpui::{
    ClickEvent, Context, Empty, Entity, Pixels, Subscription, Task, UniformListScrollHandle,
    WeakEntity, Window, uniform_list,
};
use i18n::t;
use local_history::{HistoryChanged, LocalHistory, Version, VersionKind};
use project::{
    Project, ProjectPath,
    git_store::{CommitDataState, GitGraphEvent, GitStoreEvent, Repository, RepositoryEvent},
};
use serde::{Deserialize, Serialize};
use std::{ops::Range, path::PathBuf, rc::Rc};
use ui::{
    ContextMenu, ListItem, ListItemSpacing, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*, right_click_menu,
};
use util::ResultExt as _;
use workspace::{SERIALIZATION_THROTTLE_TIME, Workspace};

const TIMELINE_KEY: &str = "Timeline";
const DEFAULT_HEIGHT: Pixels = px(200.);
const MIN_HEIGHT: Pixels = px(80.);
const MAX_HEIGHT: Pixels = px(800.);
const RESIZE_HANDLE_HEIGHT: Pixels = px(6.);
/// How many commits to ask for the dates of at once, to place the saved versions between them.
const DATES_PER_PASS: usize = 50;

struct DraggedTimelineEdge;

#[derive(Serialize, Deserialize)]
struct SerializedTimeline {
    collapsed: bool,
    height: f32,
}

enum History {
    Loading,
    Loaded(Vec<Oid>),
    Failed,
}

enum Row {
    Uncommitted(GitStatusEntry),
    /// A saved version, and the one before it
    Version(Version, Option<Version>),
    Commit(usize, Oid),
}

/// A section below the file tree that lists the commits which changed the open file, and the
/// versions of it that were saved.
pub struct Timeline {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    project_path: Option<ProjectPath>,
    file: Option<(Entity<Repository>, RepoPath)>,
    history: History,
    /// The place of the file on this computer, if it has one
    local_path: Option<PathBuf>,
    versions: Vec<Version>,
    _load_versions: Task<()>,
    /// The history is only read while the section is drawn, as it can take a while.
    needs_reload: bool,
    collapsed: bool,
    height: Pixels,
    scroll_handle: UniformListScrollHandle,
    pending_serialization: Task<()>,
    repository_observation: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl Timeline {
    pub fn new(workspace: &Workspace, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let git_store = project.read(cx).git_store().clone();
        let mut subscriptions = vec![cx.subscribe(&git_store, Self::handle_git_store_event)];
        if let Some(workspace) = workspace.weak_handle().upgrade() {
            subscriptions.push(cx.subscribe_in(
                &workspace,
                window,
                |this, workspace, event, _, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        let path = workspace
                            .read(cx)
                            .active_item(cx)
                            .and_then(|item| item.project_path(cx));
                        // Keep the last file while something else is open, such as a commit.
                        if let Some(path) = path {
                            this.project_path = Some(path);
                            this.update_file(cx);
                        }
                    }
                },
            ));
        }
        if let Some(local_history) = LocalHistory::try_global(cx) {
            subscriptions.push(cx.subscribe(
                &local_history,
                |this, _, HistoryChanged(path), cx| {
                    if this.local_path.as_ref() == Some(path) {
                        this.needs_reload = true;
                        cx.notify();
                    }
                },
            ));
        }
        let serialized = KeyValueStore::global(cx)
            .read_kvp(TIMELINE_KEY)
            .log_err()
            .flatten()
            .and_then(|value| serde_json::from_str::<SerializedTimeline>(&value).log_err());
        let mut this = Self {
            workspace: workspace.weak_handle(),
            project,
            project_path: workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx)),
            file: None,
            history: History::Loading,
            local_path: None,
            versions: Vec::new(),
            _load_versions: Task::ready(()),
            needs_reload: false,
            collapsed: serialized.as_ref().is_none_or(|state| state.collapsed),
            height: serialized.map_or(DEFAULT_HEIGHT, |state| {
                px(state.height).clamp(MIN_HEIGHT, MAX_HEIGHT)
            }),
            scroll_handle: UniformListScrollHandle::new(),
            pending_serialization: Task::ready(()),
            repository_observation: None,
            _subscriptions: subscriptions,
        };
        this.update_file(cx);
        this
    }

    fn update_file(&mut self, cx: &mut Context<Self>) {
        let git_store = self.project.read(cx).git_store().read(cx);
        let file = self
            .project_path
            .as_ref()
            .and_then(|path| git_store.repository_and_path_for_project_path(path, cx));
        let local_path = self
            .project_path
            .as_ref()
            .and_then(|path| saved_versions::local_path(&self.project, path, cx));
        if file == self.file && local_path == self.local_path {
            return;
        }
        self.local_path = local_path;
        self.versions.clear();
        // The details of a commit arrive after its row is first drawn.
        self.repository_observation = file
            .as_ref()
            .map(|(repository, _)| cx.observe(repository, |_, _, cx| cx.notify()));
        self.file = file;
        self.history = History::Loading;
        self.needs_reload = true;
        self.scroll_handle
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        cx.notify();
    }

    fn handle_git_store_event(
        &mut self,
        _: Entity<project::git_store::GitStore>,
        event: &GitStoreEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            GitStoreEvent::RepositoryAdded | GitStoreEvent::RepositoryRemoved(_)
        ) {
            self.update_file(cx);
            return;
        }
        let Some((repository, path)) = &self.file else {
            return;
        };
        let repository_id = repository.read(cx).id;
        match event {
            GitStoreEvent::RepositoryUpdated(id, event, _) if *id == repository_id => match event {
                RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged => {
                    self.needs_reload = true;
                    cx.notify();
                }
                RepositoryEvent::GraphEvent((LogSource::Path(changed), _), event)
                    if changed == path =>
                {
                    if matches!(event, GitGraphEvent::LoadingError) {
                        self.history = History::Failed;
                    } else {
                        self.needs_reload = true;
                    }
                    cx.notify();
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.needs_reload = false;
        self.load_versions(cx);
        let Some((repository, path)) = self.file.clone() else {
            return;
        };
        self.history = repository.update(cx, |repository, cx| {
            let response = repository.graph_data(
                LogSource::Path(path),
                LogOrder::default(),
                0..usize::MAX,
                cx,
            );
            if response.error.is_some() {
                History::Failed
            } else if response.is_loading && response.commits.is_empty() {
                History::Loading
            } else {
                History::Loaded(response.commits.iter().map(|commit| commit.sha).collect())
            }
        });
    }

    fn load_versions(&mut self, cx: &mut Context<Self>) {
        let Some((local_history, path)) = LocalHistory::try_global(cx).zip(self.local_path.clone())
        else {
            return;
        };
        let versions = local_history.read(cx).versions(path, cx);
        self._load_versions = cx.spawn(async move |this, cx| {
            if let Some(versions) = versions.await.log_err() {
                this.update(cx, |this, cx| {
                    this.versions = versions;
                    cx.notify();
                })
                .log_err();
            }
        });
    }

    fn rows(&self, cx: &mut Context<Self>) -> Vec<Row> {
        let mut rows = Vec::with_capacity(self.commits().len() + self.versions.len() + 1);
        rows.extend(self.uncommitted_entry(cx).map(Row::Uncommitted));
        let mut versions = self
            .versions
            .iter()
            .enumerate()
            .map(|(index, version)| (version, self.versions.get(index + 1)))
            .peekable();
        let mut missing_dates = 0;
        for (index, sha) in self.commits().iter().enumerate() {
            if versions.peek().is_some() && missing_dates < DATES_PER_PASS {
                match self.commit_time(*sha, cx) {
                    Some(time) => {
                        while let Some((version, previous)) =
                            versions.next_if(|(version, _)| version.saved_at / 1000 >= time)
                        {
                            rows.push(Row::Version(version.clone(), previous.cloned()));
                        }
                    }
                    None => missing_dates += 1,
                }
            }
            rows.push(Row::Commit(index, *sha));
        }
        rows.extend(
            versions.map(|(version, previous)| Row::Version(version.clone(), previous.cloned())),
        );
        rows
    }

    fn commit_time(&self, sha: Oid, cx: &mut Context<Self>) -> Option<i64> {
        let (repository, _) = self.file.as_ref()?;
        repository.update(cx, |repository, cx| {
            match repository.fetch_commit_data(sha, false, cx) {
                CommitDataState::Loaded(commit) => Some(commit.commit_timestamp),
                CommitDataState::Loading(_) => None,
            }
        })
    }

    fn set_collapsed(&mut self, collapsed: bool, cx: &mut Context<Self>) {
        self.collapsed = collapsed;
        self.serialize(cx);
        cx.notify();
    }

    fn set_height(&mut self, height: Pixels, cx: &mut Context<Self>) {
        self.height = height.clamp(MIN_HEIGHT, MAX_HEIGHT);
        self.serialize(cx);
        cx.notify();
    }

    fn serialize(&mut self, cx: &mut Context<Self>) {
        let store = KeyValueStore::global(cx);
        let state = SerializedTimeline {
            collapsed: self.collapsed,
            height: self.height.into(),
        };
        self.pending_serialization = cx.background_spawn({
            let timer = cx.background_executor().timer(SERIALIZATION_THROTTLE_TIME);
            async move {
                timer.await;
                if let Some(value) = serde_json::to_string(&state).log_err() {
                    store
                        .write_kvp(TIMELINE_KEY.to_string(), value)
                        .await
                        .log_err();
                }
            }
        });
    }

    fn uncommitted_entry(&self, cx: &App) -> Option<GitStatusEntry> {
        let (repository, path) = self.file.as_ref()?;
        let entry = repository.read(cx).status_for_path(path)?;
        Some(GitStatusEntry {
            repo_path: entry.repo_path.clone(),
            status: entry.status,
            staging: entry.status.staging(),
            diff_stat: entry.diff_stat,
        })
    }

    fn commits(&self) -> &[Oid] {
        match &self.history {
            History::Loaded(commits) => commits,
            History::Loading | History::Failed => &[],
        }
    }

    fn open_uncommitted_changes(
        &mut self,
        entry: GitStatusEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((repository, _)) = &self.file {
            SoloDiffView::open_or_focus(
                entry,
                SoloDiffBase::Head,
                repository.clone(),
                self.workspace.clone(),
                window,
                cx,
            )
            .detach_and_log_err(cx);
        }
    }

    fn open_commit(&mut self, sha: Oid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((repository, path)) = &self.file {
            CommitView::open(
                sha.to_string(),
                repository.downgrade(),
                self.workspace.clone(),
                None,
                Some(path.clone()),
                window,
                cx,
            );
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let file_name = self
            .file
            .as_ref()
            .and_then(|(_, path)| Some(path.file_name()?.to_string()))
            .or_else(|| {
                let name = self.local_path.as_ref()?.file_name()?;
                Some(name.to_string_lossy().into_owned())
            })
            .map(SharedString::from);
        h_flex()
            .id("timeline-header")
            .debug_selector(|| "timeline-header".into())
            .flex_none()
            .w_full()
            .h_7()
            .px_2()
            .gap_1()
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .on_click(cx.listener(|this, _, _, cx| this.set_collapsed(!this.collapsed, cx)))
            .child(
                Icon::new(if self.collapsed {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .size(IconSize::XSmall)
                .color(Color::Muted),
            )
            .child(
                Label::new(t!("Timeline"))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .children(
                file_name
                    .filter(|_| !self.collapsed)
                    .map(|name| Label::new(name).size(LabelSize::Small).truncate()),
            )
    }

    fn render_body(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let rows = Rc::new(self.rows(cx));
        if rows.is_empty() {
            let message = if self.file.is_none() {
                if self.local_path.is_none() {
                    t!("Open a file to see its history")
                } else {
                    t!("No saved versions yet")
                }
            } else {
                match self.history {
                    History::Loading => t!("Loading Commit History…"),
                    History::Failed => t!("Failed to load commit history"),
                    History::Loaded(_) => t!("No commits yet"),
                }
            };
            return div()
                .px_4()
                .py_1()
                .child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(
                uniform_list(
                    "timeline-entries",
                    rows.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|row| this.render_row(rows.get(row)?, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.scroll_handle)
                .size_full(),
            )
            .custom_scrollbars(
                Scrollbars::new(ScrollAxes::Vertical).tracked_scroll_handle(&self.scroll_handle),
                window,
                cx,
            )
            .into_any_element()
    }

    fn render_row(&self, row: &Row, cx: &mut Context<Self>) -> Option<AnyElement> {
        match row {
            Row::Uncommitted(entry) => {
                let entry = entry.clone();
                Some(
                    ListItem::new("timeline-uncommitted")
                        .spacing(ListItemSpacing::Dense)
                        .start_slot(
                            Icon::new(IconName::Pencil)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(t!("Uncommitted Changes")).size(LabelSize::Small))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_uncommitted_changes(entry.clone(), window, cx)
                        }))
                        .into_any_element(),
                )
            }
            Row::Version(version, previous) => {
                self.render_version(version.clone(), previous.clone())
            }
            Row::Commit(index, sha) => self.render_commit(*index, *sha, cx),
        }
    }

    fn render_version(&self, version: Version, previous: Option<Version>) -> Option<AnyElement> {
        let file = saved_versions::File {
            project_path: self.project_path.clone()?,
            path: self.local_path.clone()?,
            workspace: self.workspace.clone(),
        };
        let title = match version.kind {
            VersionKind::Saved => t!("File Saved"),
            VersionKind::BeforeEditing => t!("Before Editing"),
        };
        let time = relative_time(version.saved_at / 1000);
        let item = ListItem::new(("timeline-version", version.id.as_u128() as usize))
            .spacing(ListItemSpacing::Dense)
            .start_slot(
                Icon::new(IconName::Clock)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(render_title_and_time(title, time))
            .tooltip({
                let time = saved_versions::absolute_time(&version);
                move |_, cx| Tooltip::simple(time.clone(), cx)
            })
            .on_click({
                let file = file.clone();
                let version = version.clone();
                move |_, window, cx| file.compare_with_current(version.clone(), window, cx)
            });
        Some(
            right_click_menu(("timeline-version-menu", version.id.as_u128() as usize))
                .trigger(move |_, _, _| item)
                .menu(move |window, cx| {
                    let file = file.clone();
                    let version = version.clone();
                    let previous = previous.clone();
                    ContextMenu::build(window, cx, move |menu, _, _| {
                        menu.entry(t!("Compare with File"), None, {
                            let file = file.clone();
                            let version = version.clone();
                            move |window, cx| file.compare_with_current(version.clone(), window, cx)
                        })
                        .when_some(previous, |menu, previous| {
                            let file = file.clone();
                            let version = version.clone();
                            menu.entry(t!("Compare with Previous"), None, move |window, cx| {
                                file.compare_with_previous(
                                    previous.clone(),
                                    version.clone(),
                                    window,
                                    cx,
                                )
                            })
                        })
                        .separator()
                        .entry(t!("Restore Contents"), None, {
                            let file = file.clone();
                            let version = version.clone();
                            move |window, cx| file.restore(version.clone(), window, cx)
                        })
                        .separator()
                        .entry(t!("Delete Version"), None, {
                            let file = file.clone();
                            move |window, cx| file.delete(version.clone(), window, cx)
                        })
                        .entry(
                            t!("Delete All Versions of This File"),
                            None,
                            move |window, cx| file.delete_all(window, cx),
                        )
                    })
                })
                .into_any_element(),
        )
    }

    fn render_commit(
        &self,
        commit_index: usize,
        sha: Oid,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (repository, _) = self.file.as_ref()?;
        let commit = repository.update(cx, |repository, cx| {
            match repository.fetch_commit_data(sha, false, cx) {
                CommitDataState::Loaded(commit) => Some(commit.clone()),
                CommitDataState::Loading(_) => None,
            }
        });
        let subject = commit.as_ref().map_or_else(
            || sha.display_short().into(),
            |commit| commit.subject.clone(),
        );
        let time = commit
            .as_ref()
            .and_then(|commit| relative_time(commit.commit_timestamp));
        Some(
            ListItem::new(("timeline-commit", commit_index))
                .spacing(ListItemSpacing::Dense)
                .start_slot(
                    Icon::new(IconName::GitCommit)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(render_title_and_time(subject, time))
                .when_some(commit, |this, commit| {
                    this.tooltip(move |_, cx| {
                        Tooltip::with_meta(
                            commit.message.trim_end().to_string(),
                            None,
                            format!("{} • {}", commit.author_name, commit.sha.display_short()),
                            cx,
                        )
                    })
                })
                .on_click(cx.listener(move |this, _, window, cx| this.open_commit(sha, window, cx)))
                .into_any_element(),
        )
    }

    fn render_resize_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("timeline-resize-handle")
            .debug_selector(|| "timeline-resize-handle".into())
            .absolute()
            .top(-RESIZE_HANDLE_HEIGHT / 2.)
            .left_0()
            .w_full()
            .h(RESIZE_HANDLE_HEIGHT)
            .cursor_row_resize()
            .block_mouse_except_scroll()
            .on_drag(DraggedTimelineEdge, |_, _, _, cx| cx.new(|_| Empty))
            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                if event.click_count() >= 2 {
                    this.set_height(DEFAULT_HEIGHT, cx);
                }
                cx.stop_propagation();
            }))
    }
}

fn render_title_and_time(title: SharedString, time: Option<String>) -> impl IntoElement {
    h_flex()
        .w_full()
        .min_w_0()
        .gap_2()
        .justify_between()
        .child(Label::new(title).size(LabelSize::Small).truncate())
        .children(time.map(|time| {
            Label::new(time)
                .size(LabelSize::XSmall)
                .color(Color::Muted)
                .flex_none()
        }))
}

fn relative_time(timestamp: i64) -> Option<String> {
    let timestamp = time::OffsetDateTime::from_unix_timestamp(timestamp).ok()?;
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    Some(time_format::format_localized_timestamp(
        timestamp,
        time::OffsetDateTime::now_utc(),
        local_offset,
        time_format::TimestampFormat::Relative,
    ))
}

impl Render for Timeline {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.collapsed && self.needs_reload {
            self.reload(cx);
        }
        v_flex()
            .id("timeline")
            .debug_selector(|| "timeline".into())
            .relative()
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(self.render_header(cx))
            .when(!self.collapsed, |this| {
                // Shrinks with the Outline section when both don't fit, so the
                // file tree above keeps its share.
                this.h(self.height)
                    .max_h(relative(0.8))
                    .flex_shrink_1()
                    .min_h(MIN_HEIGHT)
                    .child(self.render_body(window, cx))
                    .child(self.render_resize_handle(cx))
                    .on_drag_move(cx.listener(
                        |this, event: &gpui::DragMoveEvent<DraggedTimelineEdge>, _, cx| {
                            this.set_height(event.bounds.bottom() - event.event.position.y, cx);
                        },
                    ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_graph::GitGraph;
    use editor::Editor;
    use fs::FakeFs;
    use git::repository::InitialGraphCommitData;
    use gpui::{TestAppContext, VisualTestContext};
    use language::Point;
    use project::project_settings::ProjectSettings;
    use serde_json::json;
    use settings::{Settings as _, SettingsStore};
    use smallvec::smallvec;
    use std::{path::Path, str::FromStr as _, sync::Arc};
    use util::{path, rel_path::rel_path};
    use workspace::MultiWorkspace;

    fn sha(digit: &str) -> Oid {
        Oid::from_str(&digit.repeat(40)).expect("valid object id")
    }

    async fn open_file(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<Editor>, &mut VisualTestContext) {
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
            json!({ ".git": {}, "file.txt": "new\none\ntwo\nthree\n" }),
        )
        .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_and_index_for_repo(dot_git, &[("file.txt", "one\ntwo\nthree\n".to_string())]);
        fs.set_graph_commits(
            dot_git,
            vec![
                Arc::new(InitialGraphCommitData {
                    sha: sha("2"),
                    parents: smallvec![sha("1")],
                    ref_names: Vec::new(),
                }),
                Arc::new(InitialGraphCommitData {
                    sha: sha("1"),
                    parents: smallvec![],
                    ref_names: Vec::new(),
                }),
            ],
        );
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let worktree_id = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("project has a worktree")
                .read(cx)
                .id()
        });
        let editor = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path("file.txt")), None, true, window, cx)
            })
            .await
            .expect("file opens")
            .downcast::<Editor>()
            .expect("file opens in an editor");
        cx.run_until_parked();
        (workspace, editor, cx)
    }

    #[gpui::test]
    async fn test_timeline_lists_commits_of_the_open_file(cx: &mut TestAppContext) {
        let (workspace, _editor, cx) = open_file(cx).await;
        let timeline = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| Timeline::new(workspace, window, cx))
        });
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(300.), px(600.)),
                |_, _| div().size_full().child(timeline.clone()),
            );
        };

        draw(cx);
        cx.run_until_parked();
        timeline.read_with(cx, |timeline, _| {
            assert!(timeline.file.is_some());
            assert!(timeline.collapsed);
            assert!(
                timeline.commits().is_empty(),
                "nothing is loaded while collapsed"
            );
        });

        timeline.update(cx, |timeline, cx| timeline.set_collapsed(false, cx));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        timeline.read_with(cx, |timeline, cx| {
            assert_eq!(timeline.commits(), [sha("2"), sha("1")]);
            assert!(timeline.uncommitted_entry(cx).is_some());
        });

        timeline.update_in(cx, |timeline, window, cx| {
            let entry = timeline
                .uncommitted_entry(cx)
                .expect("file has uncommitted changes");
            timeline.open_uncommitted_changes(entry, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<SoloDiffView>(cx).is_some());
        });

        timeline.update(cx, |timeline, cx| {
            timeline.set_height(px(5.), cx);
            assert_eq!(timeline.height, MIN_HEIGHT);
        });
    }

    #[gpui::test]
    async fn test_saved_versions_are_listed_compared_and_restored(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });
        let _directory = cx.update(local_history::init_test);
        let (workspace, editor, cx) = open_file(cx).await;
        let project = workspace.read_with(cx, |workspace, _| workspace.project().clone());
        let fs = project.read_with(cx, |project, _| project.fs().clone());
        fs.as_fake().set_commit_data(
            Path::new(path!("/project/.git")),
            [("1", 1_000_000_000), ("2", 1_000_000_100)].map(|(digit, commit_timestamp)| {
                let commit = git::repository::CommitData {
                    sha: sha(digit),
                    parents: smallvec![],
                    author_name: "Author".into(),
                    author_email: "author@example.com".into(),
                    commit_timestamp,
                    subject: "Subject".into(),
                    message: "Subject".into(),
                };
                (commit, false)
            }),
        );
        let timeline = workspace.update_in(cx, |workspace, window, cx| {
            cx.new(|cx| Timeline::new(workspace, window, cx))
        });
        timeline.update(cx, |timeline, cx| timeline.set_collapsed(false, cx));
        let original = "new\none\ntwo\nthree\n";
        editor.update_in(cx, |editor, window, cx| {
            editor.set_text("changed\n", window, cx)
        });
        let buffer = editor.read_with(cx, |editor, cx| {
            editor.buffer().read(cx).as_singleton().expect("one buffer")
        });
        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .expect("saves");

        for _ in 0..3 {
            cx.run_until_parked();
            cx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(300.), px(600.)),
                |_, _| div().size_full().child(timeline.clone()),
            );
        }
        let versions = timeline.update(cx, |timeline, cx| {
            let rows = timeline.rows(cx);
            // The original was written long before the commits, going by its time on disk.
            assert!(
                matches!(
                    rows.as_slice(),
                    [
                        Row::Uncommitted(_),
                        Row::Version(_, Some(_)),
                        Row::Commit(0, _),
                        Row::Commit(1, _),
                        Row::Version(_, None),
                    ]
                ),
                "{} rows",
                rows.len()
            );
            timeline.versions.clone()
        });
        let [saved, before_editing] = versions.as_slice() else {
            panic!("expected two versions");
        };
        assert_eq!(before_editing.kind, VersionKind::BeforeEditing);

        let file = timeline.read_with(cx, |timeline, _| saved_versions::File {
            project_path: timeline.project_path.clone().expect("a file is open"),
            path: timeline.local_path.clone().expect("the file is local"),
            workspace: timeline.workspace.clone(),
        });
        let active_title = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).expect("an item is open");
                item.tab_content_text(0, cx).to_string()
            })
        };
        cx.update(|window, cx| file.compare_with_current(before_editing.clone(), window, cx));
        let title = active_title(cx);
        assert!(title.starts_with("file.txt ("), "{title}");
        assert!(title.ends_with(" ↔ file.txt"), "{title}");
        cx.update(|window, cx| {
            file.compare_with_previous(before_editing.clone(), saved.clone(), window, cx)
        });
        let title = active_title(cx);
        assert_eq!(title.matches("file.txt (").count(), 2, "{title}");

        cx.update(|window, cx| file.restore(before_editing.clone(), window, cx));
        assert_eq!(active_title(cx), "file.txt");
        let path = Path::new(path!("/project/file.txt"));
        assert_eq!(fs.load(path).await.expect("the file exists"), original);
        editor.update_in(cx, |editor, window, cx| {
            editor.undo(&editor::actions::Undo, window, cx);
            assert_eq!(editor.text(cx), "changed\n");
        });

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.close_all_items_and_panes(&Default::default(), window, cx);
                workspace.project().update(cx, |project, cx| {
                    project.reload_buffers([buffer].into_iter().collect(), false, cx)
                })
            })
            .await
            .expect("reloads");
        fs.remove_file(path, Default::default())
            .await
            .expect("removes");
        cx.run_until_parked();
        cx.dispatch_action(wu_actions::git::RestoreDeletedFile);
        cx.run_until_parked();
        assert_eq!(fs.load(path).await.expect("the file is back"), original);
    }

    #[gpui::test]
    async fn test_line_history_finds_the_lines_in_head(cx: &mut TestAppContext) {
        let (workspace, editor, cx) = open_file(cx).await;
        let select_and_open = |range: std::ops::Range<Point>, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.activate_item(&editor, true, true, window, cx);
            });
            editor.update_in(cx, |editor, window, cx| {
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([range])
                });
            });
            cx.run_until_parked();
            cx.dispatch_action(git::LineHistory);
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item_as::<GitGraph>(cx)
                    .map(|graph| graph.read(cx).log_source_for_test().clone())
            })
        };
        let lines = |start, end| {
            Some(LogSource::Lines {
                path: RepoPath::new("file.txt").expect("valid path"),
                start,
                end,
            })
        };

        // The first line was added since the last commit, so the others were one line higher.
        assert_eq!(
            select_and_open(Point::new(1, 0)..Point::new(3, 0), cx),
            lines(1, 2)
        );
        assert_eq!(
            select_and_open(Point::new(3, 2)..Point::new(3, 2), cx),
            lines(3, 3)
        );
        assert_eq!(
            select_and_open(Point::new(0, 0)..Point::new(0, 3), cx),
            None
        );
        assert!(cx.has_pending_prompt());
    }
}
