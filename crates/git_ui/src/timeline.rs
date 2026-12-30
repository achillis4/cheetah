use crate::{
    commit_view::CommitView,
    git_panel::GitStatusEntry,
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
use project::{
    Project, ProjectPath,
    git_store::{CommitDataState, GitGraphEvent, GitStoreEvent, Repository, RepositoryEvent},
};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use ui::{ListItem, ListItemSpacing, ScrollAxes, Scrollbars, Tooltip, WithScrollbar, prelude::*};
use util::ResultExt as _;
use workspace::{SERIALIZATION_THROTTLE_TIME, Workspace};

const TIMELINE_KEY: &str = "Timeline";
const DEFAULT_HEIGHT: Pixels = px(200.);
const MIN_HEIGHT: Pixels = px(80.);
const MAX_HEIGHT: Pixels = px(800.);
const RESIZE_HANDLE_HEIGHT: Pixels = px(6.);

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

/// A section below the file tree that lists the commits which changed the open file.
pub struct Timeline {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    project_path: Option<ProjectPath>,
    file: Option<(Entity<Repository>, RepoPath)>,
    history: History,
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
        if file == self.file {
            return;
        }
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
            .and_then(|(_, path)| path.file_name())
            .map(|name| SharedString::from(name.to_string()));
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
        let row_count = self.commits().len() + usize::from(self.uncommitted_entry(cx).is_some());
        if self.file.is_none() || row_count == 0 {
            let message = if self.file.is_none() {
                t!("Open a file in a Git repository to see its history")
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
                    row_count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .filter_map(|row| this.render_row(row, cx))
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

    fn render_row(&self, row: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let uncommitted = self.uncommitted_entry(cx);
        let commit_index = match &uncommitted {
            Some(_) => row.checked_sub(1),
            None => Some(row),
        };
        let Some(commit_index) = commit_index else {
            return uncommitted.map(|entry| {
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
                    .into_any_element()
            });
        };

        let sha = *self.commits().get(commit_index)?;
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
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .justify_between()
                        .child(Label::new(subject).size(LabelSize::Small).truncate())
                        .children(time.map(|time| {
                            Label::new(time)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .flex_none()
                        })),
                )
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
