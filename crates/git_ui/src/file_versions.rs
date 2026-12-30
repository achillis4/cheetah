use crate::{
    commit_view::CommitView,
    git_panel::GitStatusEntry,
    solo_diff_view::{SoloDiffBase, SoloDiffView},
};
use anyhow::{Context as _, Result};
use editor::Editor;
use futures::channel::oneshot;
use git::{
    NextFileVersion, Oid, PreviousFileVersion,
    repository::{LogOrder, LogSource, RepoPath},
};
use gpui::{App, AsyncWindowContext, Context, Entity, EntityId, Task, WeakEntity, Window};
use i18n::t;
use project::{
    ProjectPath,
    git_store::{GitGraphEvent, Repository, RepositoryEvent},
};
use std::str::FromStr as _;
use ui::{Tooltip, prelude::*};
use workspace::{Workspace, notifications::DetachAndPromptErr as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Older,
    Newer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    Commit(Oid),
    Uncommitted,
}

/// One version of a file, from which the versions before and after it can be opened.
#[derive(Clone)]
pub(crate) struct FileVersion {
    pub(crate) repository: Entity<Repository>,
    pub(crate) path: RepoPath,
    pub(crate) version: ShownVersion,
    pub(crate) workspace: WeakEntity<Workspace>,
}

#[derive(Clone, Copy)]
pub(crate) enum ShownVersion {
    WorkingCopy,
    Commit { sha: Oid, item_id: EntityId },
}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &PreviousFileVersion, window, cx| {
        if let Some(version) = FileVersion::active(workspace, cx) {
            version.open(Step::Older, window, cx);
        }
    });
    workspace.register_action(|workspace, _: &NextFileVersion, window, cx| {
        if let Some(version) = FileVersion::active(workspace, cx) {
            version.open(Step::Newer, window, cx);
        }
    });
}

fn step(commits: &[Oid], shown: Option<Oid>, has_changes: bool, step: Step) -> Option<Version> {
    let position = match shown {
        Some(sha) => Some(commits.iter().position(|commit| *commit == sha)?),
        None => None,
    };
    match (step, position) {
        (Step::Older, None) => commits.first().copied().map(Version::Commit),
        (Step::Older, Some(position)) => commits.get(position + 1).copied().map(Version::Commit),
        (Step::Newer, None) => None,
        (Step::Newer, Some(0)) => has_changes.then_some(Version::Uncommitted),
        (Step::Newer, Some(position)) => commits.get(position - 1).copied().map(Version::Commit),
    }
}

impl FileVersion {
    fn active(workspace: &Workspace, cx: &App) -> Option<Self> {
        if let Some(commit_view) = workspace.active_item_as::<CommitView>(cx) {
            return CommitView::file_version(&commit_view, cx);
        }
        if let Some(diff) = workspace.active_item_as::<SoloDiffView>(cx) {
            return Some(diff.read(cx).file_version());
        }
        let editor = workspace.active_item_as::<Editor>(cx)?;
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        let file = project::File::from_dyn(buffer.read(cx).file())?;
        let project_path = ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: file.path.clone(),
        };
        let (repository, path) = workspace
            .project()
            .read(cx)
            .git_store()
            .read(cx)
            .repository_and_path_for_project_path(&project_path, cx)?;
        Some(Self {
            repository,
            path,
            version: ShownVersion::WorkingCopy,
            workspace: workspace.weak_handle(),
        })
    }

    fn shown_commit(&self) -> Option<Oid> {
        match self.version {
            ShownVersion::WorkingCopy => None,
            ShownVersion::Commit { sha, .. } => Some(sha),
        }
    }

    /// Returns `None` until the history has loaded.
    fn target(&self, direction: Step, cx: &mut App) -> Result<Option<Option<Version>>> {
        self.repository.update(cx, |repository, cx| {
            let has_changes = repository.status_for_path(&self.path).is_some();
            let history = repository.graph_data(
                LogSource::Path(self.path.clone()),
                LogOrder::default(),
                0..usize::MAX,
                cx,
            );
            if let Some(error) = history.error {
                anyhow::bail!("{error}");
            }
            if history.is_loading {
                return Ok(None);
            }
            let commits = history
                .commits
                .iter()
                .map(|commit| commit.sha)
                .collect::<Vec<_>>();
            Ok(Some(step(
                &commits,
                self.shown_commit(),
                has_changes,
                direction,
            )))
        })
    }

    fn wait_for_history(&self, cx: &mut App) -> Task<()> {
        let (sender, receiver) = oneshot::channel();
        let mut sender = Some(sender);
        let path = self.path.clone();
        let subscription = cx.subscribe(&self.repository, move |_, event, _| {
            if let RepositoryEvent::GraphEvent(
                (LogSource::Path(loaded), _),
                GitGraphEvent::FullyLoaded | GitGraphEvent::LoadingError,
            ) = event
                && *loaded == path
                && let Some(sender) = sender.take()
            {
                sender.send(()).ok();
            }
        });
        cx.spawn(async move |_| {
            receiver.await.ok();
            drop(subscription);
        })
    }

    fn open(self, direction: Step, window: &mut Window, cx: &mut App) {
        window
            .spawn(cx, async move |cx| self.load_and_open(direction, cx).await)
            .detach_and_prompt_err(
                &t!("Failed to load commit history"),
                window,
                cx,
                |_, _, _| None,
            );
    }

    async fn load_and_open(self, direction: Step, cx: &mut AsyncWindowContext) -> Result<()> {
        let target = loop {
            let (target, loaded) = cx.update(|_, cx| {
                let target = self.target(direction, cx)?;
                anyhow::Ok((target, self.wait_for_history(cx)))
            })??;
            match target {
                Some(target) => break target,
                None => loaded.await,
            }
        };
        match target {
            None => Ok(()),
            Some(Version::Commit(sha)) => cx.update(|window, cx| {
                let replaced = match self.version {
                    ShownVersion::Commit { item_id, .. } => Some(item_id),
                    ShownVersion::WorkingCopy => None,
                };
                CommitView::open_file_version(
                    sha.to_string(),
                    self.repository.downgrade(),
                    self.workspace,
                    self.path,
                    replaced,
                    window,
                    cx,
                );
            }),
            Some(Version::Uncommitted) => {
                let entry = self
                    .repository
                    .read_with(cx, |repository, _| repository.status_for_path(&self.path))
                    .context("the file has no uncommitted changes")?;
                cx.update(|window, cx| {
                    SoloDiffView::open_or_focus(
                        GitStatusEntry {
                            repo_path: entry.repo_path.clone(),
                            status: entry.status,
                            staging: entry.status.staging(),
                            diff_stat: entry.diff_stat,
                        },
                        SoloDiffBase::Head,
                        self.repository,
                        self.workspace,
                        window,
                        cx,
                    )
                })?
                .await?;
                Ok(())
            }
        }
    }

    pub(crate) fn render_buttons(&self, cx: &mut App) -> impl IntoElement + use<> {
        let mut has_target = |direction| {
            self.target(direction, cx)
                .is_ok_and(|target| target.flatten().is_some())
        };
        let has_older = has_target(Step::Older);
        let has_newer = has_target(Step::Newer);
        h_flex()
            .child(
                IconButton::new("previous-file-version", IconName::ArrowLeft)
                    .icon_size(IconSize::Small)
                    .disabled(!has_older)
                    .tooltip(|_, cx| {
                        Tooltip::for_action(
                            t!("Previous Version of This File"),
                            &PreviousFileVersion,
                            cx,
                        )
                    })
                    .on_click({
                        let version = self.clone();
                        move |_, window, cx| version.clone().open(Step::Older, window, cx)
                    }),
            )
            .child(
                IconButton::new("next-file-version", IconName::ArrowRight)
                    .icon_size(IconSize::Small)
                    .disabled(!has_newer)
                    .tooltip(|_, cx| {
                        Tooltip::for_action(t!("Next Version of This File"), &NextFileVersion, cx)
                    })
                    .on_click({
                        let version = self.clone();
                        move |_, window, cx| version.clone().open(Step::Newer, window, cx)
                    }),
            )
    }
}

/// Redraws a toolbar once the history that its buttons need has loaded.
pub(crate) fn observe_history<T: 'static>(
    version: Option<&FileVersion>,
    cx: &mut Context<T>,
) -> Option<gpui::Subscription> {
    let version = version?;
    Some(cx.subscribe(&version.repository, |_, _, event, cx| {
        if matches!(
            event,
            RepositoryEvent::GraphEvent(
                (LogSource::Path(_), _),
                GitGraphEvent::FullyLoaded | GitGraphEvent::LoadingError
            ) | RepositoryEvent::HeadChanged
                | RepositoryEvent::StatusesChanged
        ) {
            cx.notify();
        }
    }))
}

pub(crate) fn parse_sha(sha: &str) -> Option<Oid> {
    Oid::from_str(sha).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_step() {
        let [newest, middle, oldest] =
            ["1", "2", "3"].map(|digit| Oid::from_str(&digit.repeat(40)).expect("valid object id"));
        let commits = [newest, middle, oldest];
        let commit = |sha| Some(Version::Commit(sha));

        assert_eq!(step(&commits, None, true, Step::Older), commit(newest));
        assert_eq!(step(&commits, None, true, Step::Newer), None);
        assert_eq!(
            step(&commits, Some(newest), true, Step::Older),
            commit(middle)
        );
        assert_eq!(
            step(&commits, Some(middle), true, Step::Newer),
            commit(newest)
        );
        assert_eq!(step(&commits, Some(oldest), true, Step::Older), None);
        assert_eq!(
            step(&commits, Some(newest), true, Step::Newer),
            Some(Version::Uncommitted)
        );
        assert_eq!(step(&commits, Some(newest), false, Step::Newer), None);

        let unrelated = Oid::from_str(&"4".repeat(40)).expect("valid object id");
        assert_eq!(step(&commits, Some(unrelated), true, Step::Older), None);
        assert_eq!(step(&commits, Some(unrelated), true, Step::Newer), None);
    }
}
