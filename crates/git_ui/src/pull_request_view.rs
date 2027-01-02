//! The changes and the review comments of a GitHub pull request.

use std::{
    any::{Any, TypeId},
    ops::Range,
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context as _, Result};
use buffer_diff::BufferDiffSnapshot;
use collections::{HashMap, HashSet};
use db::kvp::KeyValueStore;
use editor::{
    Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer, SplittableEditor,
    display_map::{
        BlockContext, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId, RenderBlock,
    },
    hover_markdown_style,
};
use git::{
    GitHostingProviderRegistry, parse_git_remote_url,
    repository::{RepoPath, UpstreamTracking},
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Context, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, ParentElement, PromptLevel, Render, ScrollHandle,
    SharedString, Styled, Task, WeakEntity, Window,
};
use i18n::t;
use language::{Capability, OffsetRangeExt as _, Point};
use markdown::{Markdown, MarkdownElement};
use multi_buffer::{MultiBufferRow, MultiBufferSnapshot, ToPoint as _};
use project::{Project, git_store::Repository};
use remote::Interactive;
use settings::Settings as _;
use ui::{
    Chip, ContextMenu, ContextMenuEntry, Disclosure, PopoverMenu, Tooltip, WithScrollbar,
    prelude::*,
};
use util::{ResultExt as _, truncate_and_trailoff};
use workspace::{
    Item, ItemNavHistory, Workspace,
    item::{ItemEvent, TabTooltipContent, WindowTransfer},
    notifications::DetachAndPromptErr as _,
    searchable::SearchableItemHandle,
};
use wu_actions::git::{AddReviewComment, ReviewPullRequest};

use crate::{
    commit_view::show_files,
    git_panel::GitPanel,
    picker_prompt,
    pull_request::{
        Check, CheckState, DiffSide, DraftComment, GitHubRepository, Machine, MergeMethod,
        PullRequest, PullRequestDetails, ReviewDecision, ReviewThread, Verdict,
    },
    pull_request_form::{PullRequestForm, Submit},
};

/// GitHub only accepts comments this close to a change.
const COMMENTABLE_CONTEXT: u32 = 3;
const DESCRIPTION_MAX_LINES: f32 = 14.;

pub(crate) struct PullRequestView {
    github: GitHubRepository,
    pull_request: PullRequest,
    project: Entity<Project>,
    repository: Entity<Repository>,
    editor: Entity<SplittableEditor>,
    description: Entity<Markdown>,
    description_expanded: bool,
    description_scroll_handle: ScrollHandle,
    threads: Vec<Thread>,
    /// Threads about lines that the changes no longer have
    unplaced_threads: usize,
    drafts: Vec<Draft>,
    composer: Option<Composer>,
    review: Option<Entity<Editor>>,
    blocks: Vec<(Entity<Editor>, CustomBlockId)>,
    /// `None` until they are loaded
    checks: Option<Vec<Check>>,
    is_loading: bool,
    is_sending: bool,
    is_checking_out: bool,
    is_merged: bool,
    workspace: WeakEntity<Workspace>,
    error: Option<SharedString>,
    _load: Task<()>,
    _load_checks: Task<()>,
}

struct Thread {
    thread: ReviewThread,
    comments: Vec<Entity<Markdown>>,
    is_expanded: bool,
}

struct Draft {
    comment: DraftComment,
    markdown: Entity<Markdown>,
}

/// The comment that is being written
struct Composer {
    target: ComposerTarget,
    editor: Entity<Editor>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ComposerTarget {
    Line(CommentLine),
    Draft(usize),
    Reply { thread_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommentLine {
    path: String,
    /// Counted from 1
    line: u32,
    side: DiffSide,
    /// The first line, if the comment is about several
    start: Option<(u32, DiffSide)>,
}

#[derive(Clone, Copy)]
enum BlockContent {
    Thread(usize),
    Draft(usize),
    Composer,
}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &ReviewPullRequest, window, cx| {
        let project = workspace.project().clone();
        let workspace = cx.weak_entity();
        cx.spawn_in(window, async move |_, cx| {
            choose_and_open(project, workspace, cx).await
        })
        .detach_and_prompt_err(
            &t!("Failed to open the pull request"),
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
    });
}

async fn choose_and_open(
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let repository = project
        .read_with(cx, |project, cx| project.active_repository(cx))
        .with_context(|| t!("No active repository"))?;
    let github = cx.update(|_, cx| github_for(&project, repository.read(cx), cx))??;
    let github = github.with_context(|| t!("This repository has no remote on GitHub."))?;
    let pull_requests = github.open_pull_requests().await?;
    anyhow::ensure!(
        !pull_requests.is_empty(),
        "{}",
        t!(
            "{repository} has no open pull requests.",
            repository = format!("{}/{}", github.owner, github.name)
        )
    );
    let options = pull_requests
        .iter()
        .map(|pull_request| {
            let author = author_name(pull_request.author.as_ref().map(|author| &author.login));
            SharedString::from(format!(
                "#{} {} ({author})",
                pull_request.number, pull_request.title
            ))
        })
        .collect();
    let choice = cx.update(|window, cx| {
        picker_prompt::prompt(
            &t!("Select a pull request to review…"),
            options,
            workspace.clone(),
            window,
            cx,
        )
    })?;
    let Some(pull_request) = choice
        .await
        .and_then(|index| pull_requests.into_iter().nth(index))
    else {
        return Ok(());
    };
    open(github, pull_request, project, repository, &workspace, cx)
}

fn open(
    github: GitHubRepository,
    pull_request: PullRequest,
    project: Entity<Project>,
    repository: Entity<Repository>,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    workspace.update_in(cx, |workspace, window, cx| {
        let existing = workspace
            .items_of_type::<PullRequestView>(cx)
            .find(|view| view.read(cx).pull_request.url == pull_request.url);
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
            existing.update(cx, |view, cx| {
                view.pull_request = pull_request;
                view.load(window, cx);
            });
            return;
        }
        let workspace_entity = cx.entity();
        let view = cx.new(|cx| {
            let mut view = PullRequestView::new(
                github,
                pull_request,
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
    })
}

/// The repository on GitHub, with `gh` and `git` run where the project's files are.
fn github_for(
    project: &Entity<Project>,
    repository: &Repository,
    cx: &App,
) -> Result<Option<GitHubRepository>> {
    let project = project.read(cx);
    let machine = if project.is_local() {
        Machine::default()
    } else {
        let connection = project
            .remote_client()
            .and_then(|client| client.read(cx).remote_connection())
            .with_context(|| t!("Pull requests need a connection to the project's machine."))?;
        Machine(Some(Arc::new(move |program, arguments, env, folder| {
            connection.build_command(
                Some(program.to_string()),
                arguments,
                env,
                Some(folder.to_string_lossy().into_owned()),
                None,
                Interactive::No,
            )
        })))
    };
    Ok(github_repository(repository, cx).map(|github| GitHubRepository { machine, ..github }))
}

/// Opens the form for a pull request of the current branch. Repositories that aren't on GitHub,
/// or without `gh`, get their hosting service's page instead.
pub(crate) fn create(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let project = workspace.project().clone();
    let panel = workspace.panel::<GitPanel>(cx);
    let handle = cx.weak_entity();
    cx.spawn_in(window, async move |_, cx| {
        let prepared = prepare_to_create(&project, cx).await;
        match prepared {
            Ok(prepared) => show_create_form(prepared, project, handle, cx),
            Err(error) => {
                log::info!("Opening the hosting service's page instead: {error:#}");
                if let Some(panel) = panel {
                    panel.update_in(cx, |panel, window, cx| {
                        panel.create_pull_request(window, cx)
                    })?;
                }
                Ok(())
            }
        }
    })
    .detach_and_prompt_err(
        &t!("Failed to create the pull request"),
        window,
        cx,
        |error, _, _| Some(error.to_string()),
    );
}

struct Prepared {
    github: GitHubRepository,
    repository: Entity<Repository>,
    head: String,
    details: PullRequestDetails,
}

async fn prepare_to_create(
    project: &Entity<Project>,
    cx: &mut AsyncWindowContext,
) -> Result<Prepared> {
    let repository = project
        .read_with(cx, |project, cx| project.active_repository(cx))
        .with_context(|| t!("No active repository"))?;
    let (github, head, title) = cx.update(|_, cx| {
        let github = github_for(project, repository.read(cx), cx)?
            .with_context(|| t!("This repository has no remote on GitHub."))?;
        let snapshot = repository.read(cx);
        let branch = snapshot
            .branch
            .as_ref()
            .with_context(|| t!("No active branch"))?;
        let upstream = branch
            .upstream
            .as_ref()
            .filter(|upstream| matches!(upstream.tracking, UpstreamTracking::Tracked(_)))
            .with_context(|| t!("Push the branch first."))?;
        let mut head = upstream
            .branch_name()
            .with_context(|| t!("Push the branch first."))?
            .to_string();
        // A branch in a fork is named with the fork's owner.
        let head_remote = match upstream.remote_name() {
            Some("upstream") => snapshot.remote_upstream_url.as_deref(),
            _ => snapshot.remote_origin_url.as_deref(),
        };
        if let Some((_, remote)) = head_remote
            .and_then(|url| parse_git_remote_url(GitHostingProviderRegistry::global(cx), url))
            && remote.owner.as_ref() != github.owner
        {
            head = format!("{}:{head}", remote.owner);
        }
        let title = branch
            .most_recent_commit
            .as_ref()
            .map(|commit| commit.subject.to_string())
            .unwrap_or_default();
        anyhow::Ok((github, head, title))
    })??;
    let base = github.default_branch().await?;
    Ok(Prepared {
        github,
        repository,
        head,
        details: PullRequestDetails {
            title,
            base,
            ..Default::default()
        },
    })
}

fn show_create_form(
    prepared: Prepared,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let Prepared {
        github,
        repository,
        head,
        details,
    } = prepared;
    let heading = t!(
        "New pull request from {branch} in {repository}",
        branch = head,
        repository = format!("{}/{}", github.owner, github.name)
    );
    let handle = workspace.clone();
    workspace.update_in(cx, |workspace, window, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            let submit: Submit = Box::new(move |details, window, cx| {
                let github = github.clone();
                let head = head.clone();
                let project = project.clone();
                let repository = repository.clone();
                let workspace = handle.clone();
                let task = window.spawn(cx, async move |cx| {
                    let number = github.create_pull_request(&head, &details).await?;
                    // The pull request exists now, so what follows must not be retried by
                    // sending the form again.
                    if !details.reviewers.is_empty()
                        && let Err(error) =
                            github.request_reviewers(number, &details.reviewers).await
                    {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.show_error(
                                    anyhow::anyhow!(
                                        "{}",
                                        t!(
                                            "The reviewers weren't added: {error}",
                                            error = format!("{error:#}")
                                        )
                                    ),
                                    cx,
                                )
                            })
                            .log_err();
                    }
                    let created = github
                        .open_pull_requests()
                        .await
                        .log_err()
                        .and_then(|all| all.into_iter().find(|one| one.number == number));
                    if let Some(created) = created {
                        open(github, created, project, repository, &workspace, cx).log_err();
                    }
                    Ok(())
                });
                Box::pin(task)
            });
            PullRequestForm::new(heading, details, true, submit, window, cx)
        });
    })
}

fn github_repository(repository: &Repository, cx: &App) -> Option<GitHubRepository> {
    [
        &repository.remote_upstream_url,
        &repository.remote_origin_url,
    ]
    .into_iter()
    .flatten()
    .find_map(|url| {
        let (provider, remote) = parse_git_remote_url(GitHostingProviderRegistry::global(cx), url)?;
        if !provider.name().starts_with("GitHub") {
            return None;
        }
        Some(GitHubRepository {
            owner: remote.owner.to_string(),
            name: remote.repo.to_string(),
            host: provider.base_url().host_str()?.to_string(),
            remote_url: url.clone(),
            directory: repository.work_directory_abs_path.to_path_buf(),
            tool: PathBuf::from("gh"),
            machine: Machine::default(),
        })
    })
}

fn author_name(login: Option<&String>) -> SharedString {
    match login {
        Some(login) => login.clone().into(),
        None => t!("deleted account"),
    }
}

/// Where a comment about a row of the new or the old version belongs: old rows that are still there
/// are the same line as the new one. `None` if it is too far from the changes.
///
/// `hunks` has the rows before and after each change.
fn comment_position(
    hunks: &[(Range<u32>, Range<u32>)],
    row: u32,
    is_old_version: bool,
) -> Option<(DiffSide, u32)> {
    let mut new_row = row;
    if is_old_version {
        for (old, new) in hunks {
            if old.contains(&row) {
                return Some((DiffSide::Left, row));
            }
            if row >= old.end {
                new_row = new.end + (row - old.end);
            }
        }
    }
    hunks
        .iter()
        .any(|(_, new)| {
            new_row + COMMENTABLE_CONTEXT >= new.start && new_row < new.end + COMMENTABLE_CONTEXT
        })
        .then_some((DiffSide::Right, new_row))
}

fn hunk_rows(
    diff: &BufferDiffSnapshot,
    buffer: &language::BufferSnapshot,
) -> Vec<(Range<u32>, Range<u32>)> {
    let last_row = |range: &Range<Point>| {
        if range.end.column > 0 {
            range.end.row + 1
        } else {
            range.end.row
        }
    };
    diff.hunks(buffer)
        .map(|hunk| {
            let old = hunk.diff_base_byte_range.to_point(diff.base_text());
            let new = hunk.buffer_range.to_point(buffer);
            (old.start.row..last_row(&old), new.start.row..last_row(&new))
        })
        .collect()
}

/// The files that a diff shows, by the IDs of the buffers with their new and their old versions
fn files_by_buffer(
    snapshot: &MultiBufferSnapshot,
) -> HashMap<language::BufferId, (language::BufferId, bool)> {
    let mut files = HashMap::default();
    let buffer_ids = snapshot
        .excerpts()
        .map(|excerpt| excerpt.context.start.buffer_id)
        .collect::<HashSet<_>>();
    for buffer_id in buffer_ids {
        files.insert(buffer_id, (buffer_id, false));
        if let Some(diff) = snapshot.diff_for_buffer_id(buffer_id) {
            files.insert(diff.base_text().remote_id(), (buffer_id, true));
        }
    }
    files
}

impl PullRequestView {
    fn new(
        github: GitHubRepository,
        pull_request: PullRequest,
        project: Entity<Project>,
        repository: Entity<Repository>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak_workspace = workspace.downgrade();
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
                editor.set_custom_context_menu(|editor, _, window, cx| {
                    let focus_handle = editor.focus_handle(cx);
                    Some(ContextMenu::build(window, cx, |menu, _, _| {
                        menu.context(focus_handle)
                            .action(t!("Add Comment"), Box::new(AddReviewComment))
                            .separator()
                            .action(t!("Copy"), Box::new(editor::actions::Copy))
                    }))
                });
            });
            editor
        });
        // Dividing or joining the two versions moves the comments on deleted lines.
        cx.observe_in(&editor, window, {
            let mut was_split = editor.read(cx).is_split();
            move |this, editor, _, cx| {
                let is_split = editor.read(cx).is_split();
                if is_split != was_split {
                    was_split = is_split;
                    this.place_comments(cx);
                }
            }
        })
        .detach();
        cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            cx.emit(event.clone())
        })
        .detach();
        let drafts = KeyValueStore::global(cx)
            .read_kvp(&drafts_key(&pull_request))
            .log_err()
            .flatten()
            .and_then(|drafts| serde_json::from_str::<Vec<DraftComment>>(&drafts).log_err())
            .unwrap_or_default();
        let mut this = Self {
            description: Self::markdown(&pull_request.body, &project, cx),
            github,
            pull_request,
            project,
            repository,
            editor,
            description_expanded: false,
            description_scroll_handle: ScrollHandle::new(),
            threads: Vec::new(),
            unplaced_threads: 0,
            drafts: Vec::new(),
            composer: None,
            review: None,
            blocks: Vec::new(),
            checks: None,
            is_loading: true,
            is_sending: false,
            is_checking_out: false,
            is_merged: false,
            workspace: weak_workspace,
            error: None,
            _load: Task::ready(()),
            _load_checks: Task::ready(()),
        };
        this.drafts = drafts
            .into_iter()
            .map(|comment| Draft {
                markdown: Self::markdown(&comment.body, &this.project, cx),
                comment,
            })
            .collect();
        this
    }

    fn markdown(text: &str, project: &Entity<Project>, cx: &mut Context<Self>) -> Entity<Markdown> {
        let languages = project.read(cx).languages().clone();
        cx.new(|cx| Markdown::new(text.to_string().into(), Some(languages), None, cx))
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_loading = true;
        self.error = None;
        self.description = Self::markdown(&self.pull_request.body, &self.project, cx);
        self._load_checks = cx.spawn({
            let github = self.github.clone();
            let number = self.pull_request.number;
            async move |this, cx| {
                // The changes can be reviewed without the checks.
                let checks = github.checks(number).await.log_err();
                this.update(cx, |this, cx| {
                    this.checks = checks;
                    cx.notify();
                })
                .ok();
            }
        });
        let github = self.github.clone();
        let pull_request = self.pull_request.clone();
        let repository = self.repository.clone();
        self._load = cx.spawn_in(window, async move |this, cx| {
            let loaded: Result<()> = async {
                let (_, threads) = futures::try_join!(
                    github.fetch_commits(&pull_request),
                    github.threads(pull_request.number)
                )?;
                let changes = repository
                    .read_with(cx, |repository, cx| {
                        repository.load_changes_between(
                            pull_request.base_ref_oid.clone(),
                            pull_request.head_ref_oid.clone(),
                            true,
                            cx,
                        )
                    })
                    .await?;
                this.update(cx, |this, cx| this.set_threads(threads, cx))?;
                Self::show_changes(this.clone(), changes, cx).await
            }
            .await;
            this.update(cx, |this, cx| {
                this.is_loading = false;
                if let Err(error) = loaded {
                    log::error!("Failed to load the pull request: {error:?}");
                    this.error = Some(error.to_string().into());
                }
                cx.notify();
            })
            .log_err();
        });
        cx.notify();
    }

    async fn show_changes(
        this: WeakEntity<Self>,
        changes: project::git_store::CommitDiff,
        cx: &mut AsyncWindowContext,
    ) -> Result<()> {
        let (editor, project, repository, commented_rows) = this.update(cx, |this, cx| {
            let new_paths = changes
                .files
                .iter()
                .map(|file| file.path.as_unix_str().to_string())
                .collect::<HashSet<_>>();
            let multibuffer = this.editor.read(cx).rhs_editor().read(cx).buffer().clone();
            let snapshot = multibuffer.read(cx).snapshot(cx);
            let removed_paths = snapshot
                .excerpts()
                .filter_map(|excerpt| snapshot.path_for_buffer(excerpt.context.start.buffer_id))
                .filter(|path| !new_paths.contains(path.path.as_unix_str()))
                .cloned()
                .collect::<HashSet<_>>();
            this.editor.update(cx, |editor, cx| {
                for path in removed_paths {
                    editor.remove_excerpts_for_path(path, cx);
                }
            });
            (
                this.editor.clone(),
                this.project.clone(),
                this.repository.clone(),
                this.commented_rows(),
            )
        })?;
        show_files(
            &editor,
            changes.files,
            None,
            &repository,
            &project,
            &commented_rows,
            |_, _| Ok(()),
            cx,
        )
        .await?;
        this.update(cx, |this, cx| this.place_comments(cx))
    }

    /// The rows that have to be shown because they have comments
    fn commented_rows(&self) -> HashMap<RepoPath, Vec<u32>> {
        let mut rows = HashMap::<RepoPath, Vec<u32>>::default();
        let threads = self.threads.iter().filter_map(|thread| {
            let thread = &thread.thread;
            Some((&thread.path, thread.line?, thread.diff_side))
        });
        let drafts = self.drafts.iter().map(|draft| {
            let comment = &draft.comment;
            (&comment.path, comment.line, comment.side)
        });
        for (path, line, side) in threads.chain(drafts) {
            if side == DiffSide::Right
                && let Some(path) = RepoPath::new(path).log_err()
            {
                rows.entry(path).or_default().push(line.saturating_sub(1));
            }
        }
        rows
    }

    fn set_threads(&mut self, threads: Vec<ReviewThread>, cx: &mut Context<Self>) {
        let expanded = self
            .threads
            .iter()
            .map(|thread| (thread.thread.id.clone(), thread.is_expanded))
            .collect::<HashMap<_, _>>();
        self.threads = threads
            .into_iter()
            .map(|thread| Thread {
                comments: thread
                    .comments()
                    .iter()
                    .map(|comment| Self::markdown(&comment.body, &self.project, cx))
                    .collect(),
                is_expanded: expanded
                    .get(&thread.id)
                    .copied()
                    .unwrap_or(!thread.is_resolved && !thread.is_outdated),
                thread,
            })
            .collect();
        self.place_comments(cx);
    }

    fn place_comments(&mut self, cx: &mut Context<Self>) {
        for (editor, block_id) in self.blocks.drain(..) {
            editor.update(cx, |editor, cx| {
                editor.remove_blocks(HashSet::from_iter([block_id]), None, cx)
            });
        }
        self.unplaced_threads = 0;

        let editors = {
            let editor = self.editor.read(cx);
            std::iter::once(editor.rhs_editor().clone())
                .chain(editor.lhs_editor().cloned())
                .collect::<Vec<_>>()
        };
        let rhs_snapshot = match editors.first() {
            Some(editor) => editor.read(cx).buffer().read(cx).snapshot(cx),
            None => return,
        };
        let files = files_by_buffer(&rhs_snapshot);
        let mut positions = HashMap::default();
        let mut first_rows = HashMap::default();
        let mut snapshots = Vec::new();
        for (editor_index, editor) in editors.iter().enumerate() {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            for (row, info) in snapshot.row_infos(MultiBufferRow(0)).enumerate() {
                let Some((buffer_id, is_old)) =
                    info.buffer_id.and_then(|buffer_id| files.get(&buffer_id))
                else {
                    continue;
                };
                let (Some(buffer_row), Some(path)) =
                    (info.buffer_row, rhs_snapshot.path_for_buffer(*buffer_id))
                else {
                    continue;
                };
                let path = path.path.as_unix_str().to_string();
                let position = (editor_index, row as u32);
                if editor_index == 0 {
                    first_rows.entry(path.clone()).or_insert(position);
                }
                let side = if *is_old {
                    DiffSide::Left
                } else {
                    DiffSide::Right
                };
                positions
                    .entry((path, side, buffer_row + 1))
                    .or_insert(position);
            }
            snapshots.push(snapshot);
        }
        let find = |path: &String, line: u32, side: DiffSide| {
            positions.get(&(path.clone(), side, line)).copied()
        };

        let mut contents = Vec::new();
        for (index, thread) in self.threads.iter().enumerate() {
            let thread = &thread.thread;
            let position = thread
                .line
                .and_then(|line| find(&thread.path, line, thread.diff_side))
                .or_else(|| first_rows.get(&thread.path).copied());
            match position {
                Some(position) => contents.push((position, BlockContent::Thread(index))),
                None => self.unplaced_threads += 1,
            }
        }
        for (index, draft) in self.drafts.iter().enumerate() {
            let comment = &draft.comment;
            let position = find(&comment.path, comment.line, comment.side)
                .or_else(|| first_rows.get(&comment.path).copied());
            contents.extend(position.map(|position| (position, BlockContent::Draft(index))));
        }
        if let Some(Composer {
            target: ComposerTarget::Line(line),
            ..
        }) = &self.composer
        {
            let position = find(&line.path, line.line, line.side);
            contents.extend(position.map(|position| (position, BlockContent::Composer)));
        }

        for (editor_index, (editor, snapshot)) in editors.iter().zip(&snapshots).enumerate() {
            let blocks = contents
                .iter()
                .filter(|((index, _), _)| *index == editor_index)
                .enumerate()
                .map(|(priority, ((_, row), content))| {
                    let row = MultiBufferRow(*row);
                    let end = Point::new(row.0, snapshot.line_len(row));
                    BlockProperties {
                        placement: BlockPlacement::Below(snapshot.anchor_before(end)),
                        height: Some(1),
                        style: BlockStyle::Sticky,
                        render: self.render_block(*content, cx),
                        priority,
                    }
                })
                .collect::<Vec<_>>();
            let block_ids = editor.update(cx, |editor, cx| editor.insert_blocks(blocks, None, cx));
            self.blocks
                .extend(block_ids.into_iter().map(|id| (editor.clone(), id)));
        }
        cx.notify();
    }

    fn render_block(&self, content: BlockContent, cx: &Context<Self>) -> RenderBlock {
        let view = cx.weak_entity();
        Arc::new(move |cx: &mut BlockContext| {
            let left = cx.margins.gutter.full_width();
            let right = cx.margins.right;
            let window = &mut *cx.window;
            let content = view
                .update(cx.app, |view, cx| match content {
                    BlockContent::Thread(index) => view.render_thread(index, window, cx),
                    BlockContent::Draft(index) => view.render_draft(index, window, cx),
                    BlockContent::Composer => view
                        .composer
                        .as_ref()
                        .map(|composer| view.render_composer(composer, cx)),
                })
                .log_err()
                .flatten();
            div()
                .id(cx.block_id)
                .block_mouse_except_scroll()
                .cursor_default()
                .w_full()
                .pl(left)
                .pr(right)
                .py_0p5()
                .font_ui(cx.app)
                .text_ui(cx.app)
                .children(content.map(|content| {
                    v_flex()
                        .w_full()
                        .max_w(rems(52.))
                        .px_2()
                        .py_1()
                        .gap_2()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.app.theme().colors().border)
                        .bg(cx.app.theme().colors().elevated_surface_background)
                        .child(content)
                }))
                .into_any_element()
        })
    }

    fn render_comment(
        author: SharedString,
        body: &Entity<Markdown>,
        window: &Window,
        cx: &App,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .gap_0p5()
            .child(
                Label::new(author)
                    .size(LabelSize::Small)
                    .weight(gpui::FontWeight::BOLD),
            )
            .child(MarkdownElement::new(
                body.clone(),
                hover_markdown_style(window, cx),
            ))
    }

    fn render_thread(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let Thread {
            thread,
            comments,
            is_expanded,
        } = self.threads.get(index)?;
        let author = |index: usize| {
            let author = thread
                .comments()
                .get(index)
                .and_then(|comment| comment.author.as_ref());
            author_name(author.map(|author| &author.login))
        };
        let id = thread.id.clone();
        let is_resolved = thread.is_resolved;
        let is_outdated = thread.is_outdated || thread.line.is_none();
        let replying = self
            .composer
            .as_ref()
            .filter(|composer| {
                matches!(&composer.target, ComposerTarget::Reply { thread_id } if *thread_id == id)
            });
        Some(
            v_flex()
                .gap_2()
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Disclosure::new(("review-thread", index), *is_expanded).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    if let Some(thread) = this.threads.get_mut(index) {
                                        thread.is_expanded = !thread.is_expanded;
                                        this.redraw_blocks(cx);
                                    }
                                }),
                            ),
                        )
                        .when(!is_expanded, |this| {
                            this.child(Label::new(author(0)).size(LabelSize::Small))
                                .children(thread.comments().first().map(|comment| {
                                    let line = comment.body.lines().next().unwrap_or_default();
                                    Label::new(line.to_string())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate()
                                }))
                        })
                        .children(lines_label(thread.start_line, thread.line))
                        .when(is_resolved, |this| this.child(Chip::new(t!("Resolved"))))
                        .when(is_outdated, |this| this.child(Chip::new(t!("Outdated")))),
                )
                .when(*is_expanded, |this| {
                    this.children(
                        comments.iter().enumerate().map(|(index, body)| {
                            Self::render_comment(author(index), body, window, cx)
                        }),
                    )
                    .child(match replying {
                        Some(composer) => self.render_composer(composer, cx),
                        None => h_flex()
                            .gap_1()
                            .child(
                                Button::new(("reply", index), t!("Reply"))
                                    .label_size(LabelSize::Small)
                                    .style(ButtonStyle::Outlined)
                                    .disabled(self.is_sending)
                                    .on_click(cx.listener({
                                        let thread_id = id.clone();
                                        move |this, _, window, cx| {
                                            let thread_id = thread_id.clone();
                                            this.compose(
                                                ComposerTarget::Reply { thread_id },
                                                window,
                                                cx,
                                            )
                                        }
                                    })),
                            )
                            .child(
                                Button::new(
                                    ("resolve", index),
                                    if is_resolved {
                                        t!("Unresolve")
                                    } else {
                                        t!("Resolve")
                                    },
                                )
                                .label_size(LabelSize::Small)
                                .disabled(self.is_sending)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        let github = this.github.clone();
                                        let id = id.clone();
                                        this.send(
                                            async move {
                                                github.set_resolved(&id, !is_resolved).await
                                            },
                                            |_, _, _| {},
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .into_any_element(),
                    })
                })
                .into_any_element(),
        )
    }

    fn render_draft(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(composer) = &self.composer
            && composer.target == ComposerTarget::Draft(index)
        {
            return Some(self.render_composer(composer, cx));
        }
        let draft = self.drafts.get(index)?;
        Some(
            v_flex()
                .gap_2()
                .children(lines_label(
                    draft.comment.start_line,
                    Some(draft.comment.line),
                ))
                .child(Self::render_comment(
                    t!("Your comment (not sent yet)"),
                    &draft.markdown,
                    window,
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new(("edit-draft", index), t!("Edit"))
                                .label_size(LabelSize::Small)
                                .disabled(self.is_sending)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.compose(ComposerTarget::Draft(index), window, cx)
                                })),
                        )
                        .child(
                            Button::new(("delete-draft", index), t!("Delete"))
                                .label_size(LabelSize::Small)
                                .disabled(self.is_sending)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if index < this.drafts.len() {
                                        this.composer = None;
                                        this.drafts.remove(index);
                                        this.save_drafts(cx);
                                        this.place_comments(cx);
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_composer(&self, composer: &Composer, cx: &Context<Self>) -> AnyElement {
        let is_reply = matches!(composer.target, ComposerTarget::Reply { .. });
        let lines = match &composer.target {
            ComposerTarget::Line(line) => {
                lines_label(line.start.map(|(start, _)| start), Some(line.line))
            }
            _ => None,
        };
        v_flex()
            .gap_2()
            .children(lines)
            .child(input_field(&composer.editor, cx))
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new(
                            "save-comment",
                            if is_reply {
                                t!("Send Reply")
                            } else {
                                t!("Add to Review")
                            },
                        )
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::Small)
                        .disabled(self.is_sending)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.finish_composing(window, cx)),
                        ),
                    )
                    .child(
                        Button::new("cancel-comment", t!("Cancel"))
                            .label_size(LabelSize::Small)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.stop_composing(window, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn redraw_blocks(&self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.update_editors(cx, |_, cx| cx.notify());
        });
        cx.notify();
    }

    fn add_comment(&mut self, _: &AddReviewComment, window: &mut Window, cx: &mut Context<Self>) {
        let line = {
            let rhs_editor = self.editor.read(cx).rhs_editor().clone();
            let editor = self.editor.read(cx).focused_editor().clone();
            let rhs_snapshot = rhs_editor.read(cx).buffer().read(cx).snapshot(cx);
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            let selection = *editor.read(cx).selections.newest_anchor();
            let start = selection.start.to_point(&snapshot);
            let end = selection.end.to_point(&snapshot);
            // A selection of whole lines ends at the start of the next one.
            let last_row = if end.column == 0 && end.row > start.row {
                end.row - 1
            } else {
                end.row
            };
            comment_lines(&snapshot, &rhs_snapshot, start.row..last_row + 1)
        };
        match line {
            Some(line) => self.compose(ComposerTarget::Line(line), window, cx),
            None => {
                cx.spawn_in(window, async move |_, _| -> Result<()> {
                    anyhow::bail!(
                        "{}",
                        t!("GitHub only accepts comments on changed lines and the three lines around them.")
                    )
                })
                .detach_and_prompt_err(
                    &t!("This line cannot have a comment"),
                    window,
                    cx,
                    |error, _, _| Some(error.to_string()),
                );
            }
        }
    }

    fn compose(&mut self, target: ComposerTarget, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &target {
            ComposerTarget::Draft(index) => self
                .drafts
                .get(*index)
                .map(|draft| draft.comment.body.clone())
                .unwrap_or_default(),
            _ => String::new(),
        };
        // Moving to another line must not lose what was already written.
        let text = match self.composer.take() {
            Some(composer)
                if matches!(
                    (&composer.target, &target),
                    (ComposerTarget::Line(_), ComposerTarget::Line(_))
                ) =>
            {
                composer.editor.read(cx).text(cx)
            }
            _ => text,
        };
        let editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(3, 12, window, cx);
            editor.set_placeholder_text(&t!("Write a comment…"), window, cx);
            editor.set_text(text, window, cx);
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        self.composer = Some(Composer { target, editor });
        self.place_comments(cx);
    }

    fn stop_composing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer = None;
        self.editor.focus_handle(cx).focus(window, cx);
        self.place_comments(cx);
    }

    fn finish_composing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(composer) = &self.composer else {
            return;
        };
        let body = composer.editor.read(cx).text(cx).trim().to_string();
        if body.is_empty() || self.is_sending {
            return;
        }
        match composer.target.clone() {
            ComposerTarget::Reply { thread_id } => {
                let github = self.github.clone();
                self.send(
                    async move { github.reply(&thread_id, &body).await },
                    |this, window, cx| this.stop_composing(window, cx),
                    window,
                    cx,
                );
                return;
            }
            ComposerTarget::Line(line) => {
                self.drafts.push(Draft {
                    markdown: Self::markdown(&body, &self.project, cx),
                    comment: DraftComment {
                        path: line.path,
                        line: line.line,
                        side: line.side,
                        start_line: line.start.map(|(line, _)| line),
                        start_side: line.start.map(|(_, side)| side),
                        body,
                    },
                });
            }
            ComposerTarget::Draft(index) => {
                let markdown = Self::markdown(&body, &self.project, cx);
                if let Some(draft) = self.drafts.get_mut(index) {
                    draft.comment.body = body;
                    draft.markdown = markdown;
                }
            }
        }
        self.save_drafts(cx);
        self.stop_composing(window, cx);
    }

    /// Comments that are not sent yet have to survive closing the tab.
    fn save_drafts(&self, cx: &mut Context<Self>) {
        let store = KeyValueStore::global(cx);
        let key = drafts_key(&self.pull_request);
        let comments = self
            .drafts
            .iter()
            .map(|draft| &draft.comment)
            .collect::<Vec<_>>();
        let Some(comments) = serde_json::to_string(&comments).log_err() else {
            return;
        };
        cx.background_spawn(async move { store.write_kvp(key, comments).await })
            .detach_and_log_err(cx);
    }

    fn submit_review(&mut self, verdict: Verdict, window: &mut Window, cx: &mut Context<Self>) {
        let Some(review) = &self.review else {
            return;
        };
        let body = review.read(cx).text(cx).trim().to_string();
        let comments = self
            .drafts
            .iter()
            .map(|draft| draft.comment.clone())
            .collect::<Vec<_>>();
        let github = self.github.clone();
        let pull_request = self.pull_request.clone();
        self.send(
            async move {
                github
                    .submit_review(&pull_request, verdict, &body, &comments)
                    .await
            },
            |this, window, cx| {
                this.review = None;
                this.drafts.clear();
                this.save_drafts(cx);
                this.stop_composing(window, cx);
            },
            window,
            cx,
        );
    }

    /// Changes something on GitHub, then shows the comments as they are there.
    fn send(
        &mut self,
        request: impl Future<Output = Result<()>> + 'static,
        on_success: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_sending {
            return;
        }
        self.is_sending = true;
        self.redraw_blocks(cx);
        let github = self.github.clone();
        let number = self.pull_request.number;
        cx.spawn_in(window, async move |this, cx| {
            let sent = request.await;
            let is_sent = sent.is_ok();
            this.update_in(cx, |this, window, cx| {
                this.is_sending = false;
                if is_sent {
                    on_success(this, window, cx);
                }
                this.redraw_blocks(cx);
            })?;
            sent?;
            let threads = github.threads(number).await?;
            this.update(cx, |this, cx| this.set_threads(threads, cx))
        })
        .detach_and_prompt_err(
            &t!("GitHub did not accept this"),
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
    }

    fn check_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.is_checking_out = true;
        cx.notify();
        let github = self.github.clone();
        let number = self.pull_request.number;
        cx.spawn_in(window, async move |this, cx| {
            let result = github.check_out(number).await;
            this.update(cx, |this, cx| {
                this.is_checking_out = false;
                cx.notify();
            })?;
            result
        })
        .detach_and_prompt_err(
            &t!("Failed to check out the pull request"),
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
    }

    fn edit_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let details = PullRequestDetails {
            title: self.pull_request.title.clone(),
            body: self.pull_request.body.clone(),
            ..Default::default()
        };
        let heading = t!(
            "Edit pull request #{number}",
            number = self.pull_request.number
        );
        let view = cx.entity().downgrade();
        let github = self.github.clone();
        let number = self.pull_request.number;
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    let submit: Submit = Box::new(move |details, window, cx| {
                        let github = github.clone();
                        let view = view.clone();
                        let task = window.spawn(cx, async move |cx| {
                            github.edit_pull_request(number, &details).await?;
                            view.update_in(cx, |view, window, cx| {
                                view.pull_request.title = details.title;
                                view.pull_request.body = details.body;
                                view.load(window, cx);
                                cx.emit(EditorEvent::TitleChanged);
                            })
                        });
                        Box::pin(task)
                    });
                    PullRequestForm::new(heading, details, false, submit, window, cx)
                });
            });
        });
    }

    /// Merges after asking, then offers to delete the branch.
    fn merge(&mut self, method: MergeMethod, window: &mut Window, cx: &mut Context<Self>) {
        let question = t!(
            "Merge pull request #{number} into {branch}?",
            number = self.pull_request.number,
            branch = self.pull_request.base_ref_name
        );
        let confirmed = window.prompt(
            PromptLevel::Warning,
            &question,
            None,
            &[t!("Merge").as_str(), t!("Cancel").as_str()],
            cx,
        );
        let github = self.github.clone();
        let pull_request = self.pull_request.clone();
        cx.spawn_in(window, async move |this, cx| {
            if confirmed.await != Ok(0) {
                return Ok(());
            }
            github.merge(&pull_request, method).await?;
            this.update(cx, |this, cx| {
                this.is_merged = true;
                cx.notify();
            })?;
            // A fork's branch is its owner's to delete.
            if pull_request.is_cross_repository {
                return Ok(());
            }
            let delete = cx.update(|window, cx| {
                window.prompt(
                    PromptLevel::Info,
                    &t!(
                        "Merged. Delete the branch {branch} on GitHub?",
                        branch = pull_request.head_ref_name
                    ),
                    None,
                    &[t!("Delete Branch").as_str(), t!("Keep Branch").as_str()],
                    cx,
                )
            })?;
            if delete.await == Ok(0) {
                github.delete_branch(&pull_request.head_ref_name).await?;
            }
            anyhow::Ok(())
        })
        .detach_and_prompt_err(
            &t!("GitHub did not accept this"),
            window,
            cx,
            |error, _, _| Some(error.to_string()),
        );
    }

    fn render_merge_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        PopoverMenu::new("merge-pull-request")
            .trigger(
                Button::new("merge", t!("Merge"))
                    .label_size(LabelSize::Small)
                    .disabled(self.is_loading || self.pull_request.is_draft),
            )
            .menu(move |window, cx| {
                let view = view.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    [
                        (t!("Create a Merge Commit"), MergeMethod::Merge),
                        (t!("Squash and Merge"), MergeMethod::Squash),
                        (t!("Rebase and Merge"), MergeMethod::Rebase),
                    ]
                    .into_iter()
                    .fold(menu, |menu, (label, method)| {
                        let view = view.clone();
                        menu.entry(label, None, move |window, cx| {
                            view.update(cx, |view, cx| view.merge(method, window, cx))
                                .log_err();
                        })
                    })
                }))
            })
    }

    fn render_checks(&self) -> Option<impl IntoElement> {
        let checks = self.checks.clone().filter(|checks| !checks.is_empty())?;
        let count = |state| checks.iter().filter(|check| check.state == state).count();
        let (label, state) = match (count(CheckState::Failed), count(CheckState::Running)) {
            (0, 0) => (t!("Checks passed"), CheckState::Passed),
            (0, running) => (
                t!("{count} checks running", count = running),
                CheckState::Running,
            ),
            (failed, _) => (
                t!("{count} checks failed", count = failed),
                CheckState::Failed,
            ),
        };
        let (icon, color) = check_icon(state);
        Some(
            PopoverMenu::new("pull-request-checks")
                .trigger(
                    Button::new("checks", label)
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(icon).size(IconSize::Small).color(color)),
                )
                .menu(move |window, cx| {
                    let checks = checks.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        checks.into_iter().fold(menu, |menu, check| {
                            let (icon, color) = check_icon(check.state);
                            let entry = ContextMenuEntry::new(check.name)
                                .icon(icon)
                                .icon_color(color)
                                .disabled(check.url.is_none());
                            menu.item(entry.handler(move |_, cx| {
                                if let Some(url) = &check.url {
                                    cx.open_url(url);
                                }
                            }))
                        })
                    }))
                }),
        )
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pull_request = &self.pull_request;
        let author = author_name(pull_request.author.as_ref().map(|author| &author.login));
        let has_description = !pull_request.body.trim().is_empty();
        let small =
            |text: SharedString| Label::new(text).size(LabelSize::Small).color(Color::Muted);
        v_flex()
            .flex_none()
            .w_full()
            .p_2()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .gap_2()
                    .when(has_description, |this| {
                        this.child(
                            Disclosure::new("pull-request-description", self.description_expanded)
                                .tooltip(Tooltip::text(t!("Show Description")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.description_expanded = !this.description_expanded;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(format!("#{} {}", pull_request.number, pull_request.title))
                                .truncate(),
                        ),
                    )
                    .child(
                        IconButton::new("refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .disabled(self.is_loading)
                            .tooltip(Tooltip::text(t!("Refresh")))
                            .on_click(cx.listener(|this, _, window, cx| this.load(window, cx))),
                    )
                    .child(
                        IconButton::new("open-on-github", IconName::ArrowUpRight)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(t!("Open on GitHub")))
                            .on_click({
                                let url = pull_request.url.clone();
                                move |_, _, cx| cx.open_url(&url)
                            }),
                    )
                    .child(
                        IconButton::new("edit-pull-request", IconName::Pencil)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(t!("Edit the title and description")))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.edit_details(window, cx)),
                            ),
                    )
                    .when(!self.is_merged, |this| {
                        this.child(self.render_merge_button(cx))
                    })
                    .child(
                        Button::new("check-out", t!("Check Out"))
                            .label_size(LabelSize::Small)
                            .disabled(self.is_checking_out)
                            .tooltip(Tooltip::text(t!("Switch to a branch with these changes")))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.check_out(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("add-comment", t!("Add Comment"))
                            .label_size(LabelSize::Small)
                            .disabled(self.is_loading)
                            .tooltip(Tooltip::text(t!("Comment on the selected lines")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_comment(&AddReviewComment, window, cx)
                            })),
                    )
                    .child(
                        Button::new(
                            "finish-review",
                            match self.drafts.len() {
                                0 => t!("Finish Review…"),
                                count => t!("Finish Review ({count})…", count = count),
                            },
                        )
                        .style(ButtonStyle::Filled)
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.review = match this.review.take() {
                                Some(_) => None,
                                None => {
                                    let editor = cx.new(|cx| {
                                        let mut editor = Editor::auto_height(3, 12, window, cx);
                                        editor.set_placeholder_text(
                                            &t!("Summary of your review"),
                                            window,
                                            cx,
                                        );
                                        editor
                                    });
                                    editor.focus_handle(cx).focus(window, cx);
                                    Some(editor)
                                }
                            };
                            cx.notify();
                        })),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(small(author))
                    .child(small(
                        format!(
                            "{} ← {}",
                            pull_request.base_ref_name, pull_request.head_ref_name
                        )
                        .into(),
                    ))
                    .when(self.is_merged, |this| {
                        this.child(Chip::new(t!("Merged")).label_color(Color::Success))
                    })
                    .when(pull_request.is_draft, |this| {
                        this.child(Chip::new(t!("Draft")))
                    })
                    .children(pull_request.review_decision.map(|decision| match decision {
                        ReviewDecision::Approved => {
                            Chip::new(t!("Approved")).label_color(Color::Success)
                        }
                        ReviewDecision::ChangesRequested => {
                            Chip::new(t!("Changes requested")).label_color(Color::Error)
                        }
                        ReviewDecision::ReviewRequired => Chip::new(t!("Review required")),
                    }))
                    .children(self.render_checks())
                    .when(self.is_loading, |this| {
                        this.child(small(t!("Loading the changes…")))
                    })
                    .when(self.unplaced_threads > 0 && !self.is_loading, |this| {
                        this.child(small(t!(
                            "{count} comments are about files that are no longer changed",
                            count = self.unplaced_threads
                        )))
                    }),
            )
            .when(has_description && self.description_expanded, |this| {
                this.child(
                    div()
                        .relative()
                        .child(
                            div()
                                .id("pull-request-body")
                                .max_h(window.line_height() * DESCRIPTION_MAX_LINES)
                                .overflow_y_scroll()
                                .track_scroll(&self.description_scroll_handle)
                                .child(MarkdownElement::new(
                                    self.description.clone(),
                                    hover_markdown_style(window, cx),
                                )),
                        )
                        .vertical_scrollbar_for(&self.description_scroll_handle, window, cx),
                )
            })
            .children(self.review.as_ref().map(|review| {
                let submit = |id, label, verdict, cx: &mut Context<Self>| {
                    Button::new(id, label)
                        .style(ButtonStyle::Outlined)
                        .label_size(LabelSize::Small)
                        .disabled(self.is_sending)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.submit_review(verdict, window, cx)
                        }))
                };
                v_flex()
                    .gap_2()
                    .pt_1()
                    .child(input_field(review, cx))
                    .child(
                        h_flex()
                            .gap_1()
                            .child(submit("comment", t!("Comment"), Verdict::Comment, cx))
                            .child(submit("approve", t!("Approve"), Verdict::Approve, cx))
                            .child(submit(
                                "request-changes",
                                t!("Request Changes"),
                                Verdict::RequestChanges,
                                cx,
                            )),
                    )
            }))
    }
}

fn drafts_key(pull_request: &PullRequest) -> String {
    format!("pull-request-drafts:{}", pull_request.url)
}

/// `row` is a row of `snapshot`, which shows the new versions or, in a divided diff, the old ones.
fn comment_line(
    snapshot: &MultiBufferSnapshot,
    rhs_snapshot: &MultiBufferSnapshot,
    row: u32,
) -> Option<CommentLine> {
    let info = snapshot.row_infos(MultiBufferRow(row)).next()?;
    let (buffer_id, is_old) = *files_by_buffer(rhs_snapshot).get(&info.buffer_id?)?;
    let hunks = hunk_rows(
        rhs_snapshot.diff_for_buffer_id(buffer_id)?,
        rhs_snapshot.buffer_for_id(buffer_id)?,
    );
    let (side, row) = comment_position(&hunks, info.buffer_row?, is_old)?;
    Some(CommentLine {
        path: rhs_snapshot
            .path_for_buffer(buffer_id)?
            .path
            .as_unix_str()
            .to_string(),
        line: row + 1,
        side,
        start: None,
    })
}

/// `None` if the rows are not all in one file and close to its changes.
fn comment_lines(
    snapshot: &MultiBufferSnapshot,
    rhs_snapshot: &MultiBufferSnapshot,
    rows: Range<u32>,
) -> Option<CommentLine> {
    let mut lines = rows.map(|row| comment_line(snapshot, rhs_snapshot, row));
    let first = lines.next()??;
    let mut last = first.clone();
    for line in lines {
        last = line.filter(|line| line.path == first.path)?;
    }
    if (first.line, first.side) != (last.line, last.side) {
        last.start = Some((first.line, first.side));
    }
    Some(last)
}

fn lines_label(start: Option<u32>, end: Option<u32>) -> Option<Label> {
    let (start, end) = (start?, end?);
    // GitHub repeats the line for some comments about a single one.
    (start != end).then(|| {
        Label::new(t!("Lines {start}–{end}", start = start, end = end))
            .size(LabelSize::Small)
            .color(Color::Muted)
    })
}

fn check_icon(state: CheckState) -> (IconName, Color) {
    match state {
        CheckState::Failed => (IconName::XCircle, Color::Error),
        CheckState::Running => (IconName::ArrowCircle, Color::Warning),
        CheckState::Passed => (IconName::Check, Color::Success),
        CheckState::Skipped => (IconName::Dash, Color::Muted),
    }
}

fn input_field(editor: &Entity<Editor>, cx: &App) -> impl IntoElement {
    div()
        .w_full()
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(cx.theme().colors().border)
        .bg(cx.theme().colors().editor_background)
        .child(editor.clone())
}

impl EventEmitter<EditorEvent> for PullRequestView {}

impl Focusable for PullRequestView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for PullRequestView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_empty = self.editor.read(cx).rhs_editor().read(cx).is_empty(cx);
        v_flex()
            .key_context("PullRequest")
            .on_action(cx.listener(Self::add_comment))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(window, cx))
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

impl Item for PullRequestView {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::PullRequest).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let title = truncate_and_trailoff(&self.pull_request.title, 20);
        format!("#{} {title}", self.pull_request.number).into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        Some(TabTooltipContent::Text(
            self.pull_request.title.clone().into(),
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
        // What is being written is only here. Two of these would save over each other's comments.
        if self.composer.is_some() || self.review.is_some() || self.is_sending {
            WindowTransfer::None
        } else {
            WindowTransfer::Move
        }
    }

    fn open_in_window(
        &mut self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        Task::ready(Some(cx.new(|cx| {
            let mut view = Self::new(
                self.github.clone(),
                self.pull_request.clone(),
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
    use settings::{DiffViewStyle, SettingsStore};
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    #[test]
    fn test_comment_position() {
        // Rows 10 and 11 became row 10, then two rows were added before the old row 20.
        let hunks = [(10..12, 10..11), (20..20, 19..21)];
        let new = |row| comment_position(&hunks, row, false);
        let old = |row| comment_position(&hunks, row, true);
        assert_eq!(new(6), None);
        assert_eq!(new(7), Some((DiffSide::Right, 7)));
        assert_eq!(new(13), Some((DiffSide::Right, 13)));
        assert_eq!(new(14), None);
        assert_eq!(new(23), Some((DiffSide::Right, 23)));
        assert_eq!(new(24), None);
        assert_eq!(old(9), Some((DiffSide::Right, 9)));
        assert_eq!(old(11), Some((DiffSide::Left, 11)));
        assert_eq!(old(12), Some((DiffSide::Right, 11)));
        assert_eq!(old(20), Some((DiffSide::Right, 21)));
        assert_eq!(old(16), None);
    }

    fn thread(path: &str, line: Option<u32>, side: &str, is_resolved: bool) -> ReviewThread {
        serde_json::from_value(json!({
            "id": format!("{path}-{line:?}-{side}"), "isResolved": is_resolved, "isOutdated": false,
            "path": path, "line": line, "diffSide": side,
            "comments": { "nodes": [{ "author": { "login": "someone" }, "body": "Why?" }] }
        }))
        .expect("a valid thread")
    }

    async fn open_view(
        style: DiffViewStyle,
        cx: &mut TestAppContext,
    ) -> (Entity<PullRequestView>, &mut VisualTestContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(style);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let old = (1..=40)
            .map(|line| format!("line {line}\n"))
            .collect::<String>();
        let new = old
            .replace("line 10\nline 11\n", "changed 10\n")
            .replace("line 35\n", "");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {}, "a.txt": new }))
            .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_merge_base_content_for_repo(dot_git, &[("a.txt", old)]);
        fs.set_head_for_repo(
            dot_git,
            &[("a.txt", new), ("added.txt", "one\n".to_string())],
            "head",
        );
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        cx.run_until_parked();
        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("a repository");
        let pull_request = PullRequest {
            number: 1,
            title: "Change lines".into(),
            author: None,
            is_draft: false,
            review_decision: None,
            head_ref_name: "feature".into(),
            head_ref_oid: "head".into(),
            base_ref_name: "main".into(),
            base_ref_oid: "base".into(),
            body: String::new(),
            url: format!("https://github.com/owner/name/pull/{style:?}"),
            is_cross_repository: false,
        };
        let github = GitHubRepository {
            owner: "owner".into(),
            name: "name".into(),
            host: "github.com".into(),
            remote_url: String::new(),
            directory: PathBuf::new(),
            tool: PathBuf::new(),
            machine: Default::default(),
        };
        let changes = repository
            .read_with(cx, |repository, cx| {
                repository.load_changes_between("base".into(), "head".into(), true, cx)
            })
            .await
            .expect("changes");
        let view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let view = cx.new(|cx| {
                PullRequestView::new(
                    github,
                    pull_request,
                    project,
                    repository,
                    workspace_entity,
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
            view
        });
        view.update(cx, |view, cx| {
            view.set_threads(
                vec![
                    thread("a.txt", Some(10), "RIGHT", false),
                    // Nothing changed near this line.
                    thread("a.txt", Some(22), "RIGHT", true),
                    thread("a.txt", Some(35), "LEFT", false),
                    thread("a.txt", None, "RIGHT", false),
                    thread("gone.txt", Some(1), "RIGHT", false),
                ],
                cx,
            )
        });
        let shown = view.update_in(cx, |_, window, cx| {
            cx.spawn_in(window, async move |view, cx| {
                PullRequestView::show_changes(view, changes, cx).await
            })
        });
        shown.await.expect("the changes are shown");
        cx.run_until_parked();
        (view, cx)
    }

    fn move_to(view: &Entity<PullRequestView>, text: &str, cx: &mut VisualTestContext) {
        view.update_in(cx, |view, window, cx| {
            let editor = view.editor.read(cx).rhs_editor().clone();
            editor.update(cx, |editor, cx| {
                let shown = editor.buffer().read(cx).snapshot(cx).text();
                let row = shown
                    .lines()
                    .position(|line| line == text)
                    .expect("the line is shown") as u32;
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([Point::new(row, 0)..Point::new(row, 0)])
                });
            });
        });
    }

    #[test]
    fn test_lines_label() {
        assert!(lines_label(Some(3), Some(5)).is_some());
        assert!(lines_label(Some(5), Some(5)).is_none());
        assert!(lines_label(None, Some(5)).is_none());
    }

    #[gpui::test]
    async fn test_commenting_on_lines(cx: &mut TestAppContext) {
        let (view, cx) = open_view(DiffViewStyle::Unified, cx).await;
        view.read_with(cx, |view, cx| {
            assert_eq!(view.blocks.len(), 4);
            assert_eq!(view.unplaced_threads, 1);
            let text = view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .buffer()
                .read(cx)
                .snapshot(cx)
                .text();
            assert!(text.contains("line 23"), "lines with comments are shown");
            assert!(text.contains("one"), "added files are shown");
        });

        for (text, expected) in [
            ("changed 10", Some((10, DiffSide::Right))),
            ("line 11", Some((11, DiffSide::Left))),
            ("line 12", Some((11, DiffSide::Right))),
            ("line 23", None),
            ("line 35", Some((35, DiffSide::Left))),
            ("line 36", Some((34, DiffSide::Right))),
        ] {
            move_to(&view, text, cx);
            view.update_in(cx, |view, window, cx| {
                view.composer = None;
                view.add_comment(&AddReviewComment, window, cx);
                let target = view
                    .composer
                    .as_ref()
                    .map(|composer| composer.target.clone());
                let expected = expected.map(|(line, side)| {
                    ComposerTarget::Line(CommentLine {
                        path: "a.txt".into(),
                        line,
                        side,
                        start: None,
                    })
                });
                assert_eq!(target, expected, "{text}");
            });
            cx.run_until_parked();
            if expected.is_none() {
                cx.simulate_prompt_answer("OK");
            }
        }

        view.update_in(cx, |view, window, cx| {
            let composer = view.composer.as_ref().expect("a comment is written");
            composer
                .editor
                .update(cx, |editor, cx| editor.set_text("Please keep", window, cx));
            view.finish_composing(window, cx);
            assert!(view.composer.is_none());
            assert_eq!(view.blocks.len(), 5);
            view.compose(ComposerTarget::Draft(0), window, cx);
            let composer = view.composer.as_ref().expect("the comment is edited");
            assert_eq!(composer.editor.read(cx).text(cx), "Please keep");
            view.stop_composing(window, cx);
        });
        cx.run_until_parked();
        let key = view.read_with(cx, |view, _| drafts_key(&view.pull_request));
        let stored = cx
            .update(|_, cx| KeyValueStore::global(cx).read_kvp(&key))
            .expect("the comments can be read")
            .expect("the comments are kept");
        assert_eq!(
            serde_json::from_str::<Vec<DraftComment>>(&stored).expect("valid comments"),
            [DraftComment {
                path: "a.txt".into(),
                line: 34,
                side: DiffSide::Right,
                start_line: None,
                start_side: None,
                body: "Please keep".into(),
            }]
        );

        view.read_with(cx, |view, cx| {
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let text = snapshot.text();
            let row = |line: &str| {
                text.lines()
                    .position(|text| text == line)
                    .expect("the line is shown") as u32
            };
            let lines = |first, last| {
                comment_lines(&snapshot, &snapshot, row(first)..row(last) + 1)
                    .map(|line| (line.start, line.line, line.side))
            };
            assert_eq!(
                lines("line 11", "line 12"),
                Some((Some((11, DiffSide::Left)), 11, DiffSide::Right))
            );
            assert_eq!(
                lines("line 12", "line 12"),
                Some((None, 11, DiffSide::Right))
            );
            assert_eq!(
                lines("line 12", "line 23"),
                None,
                "too far from the changes"
            );
            assert_eq!(lines("line 36", "one"), None, "not in one file");
        });
    }

    #[gpui::test]
    async fn test_comments_in_a_divided_diff(cx: &mut TestAppContext) {
        let (view, cx) = open_view(DiffViewStyle::Split, cx).await;
        view.read_with(cx, |view, cx| {
            let editor = view.editor.read(cx);
            let lhs_editor = editor.lhs_editor().expect("the diff is divided");
            assert_eq!(view.blocks.len(), 4);
            let on_the_left = view
                .blocks
                .iter()
                .filter(|(editor, _)| editor == lhs_editor)
                .count();
            assert_eq!(on_the_left, 1, "comments on deleted lines are on the left");
        });
        view.update_in(cx, |view, window, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.toggle_split(&Default::default(), window, cx)
            });
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.editor.read(cx).lhs_editor().is_none());
            assert_eq!(view.blocks.len(), 4, "the comments move with the lines");
            let rhs_editor = view.editor.read(cx).rhs_editor();
            assert!(view.blocks.iter().all(|(editor, _)| editor == rhs_editor));
        });
    }
}
