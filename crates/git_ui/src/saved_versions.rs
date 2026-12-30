use std::path::PathBuf;

use anyhow::{Context as _, Result};
use git_ui_core::file_diff_view::{FileDiffView, build_buffer_diff};
use gpui::{App, AppContext as _, AsyncWindowContext, Entity, PromptLevel, WeakEntity, Window};
use i18n::t;
use language::{Buffer, Capability};
use local_history::{LocalHistory, Version};
use project::{Project, ProjectPath};
use ui::SharedString;
use workspace::{Workspace, notifications::DetachAndPromptErr as _};
use wu_actions::git::RestoreDeletedFile;

use crate::picker_prompt;

/// An open file of which versions were saved.
#[derive(Clone)]
pub(crate) struct File {
    pub(crate) project_path: ProjectPath,
    pub(crate) path: PathBuf,
    pub(crate) workspace: WeakEntity<Workspace>,
}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &RestoreDeletedFile, window, cx| {
        let project = workspace.project().clone();
        let workspace = cx.weak_entity();
        window
            .spawn(cx, async move |cx| {
                restore_deleted_file(project, workspace, cx).await
            })
            .detach_and_prompt_err(&t!("Failed to restore file"), window, cx, |_, _, _| None);
    });
}

pub(crate) fn local_path(
    project: &Entity<Project>,
    project_path: &ProjectPath,
    cx: &App,
) -> Option<PathBuf> {
    let worktree = project
        .read(cx)
        .worktree_for_id(project_path.worktree_id, cx)?
        .read(cx);
    worktree
        .is_local()
        .then(|| worktree.absolutize(&project_path.path))
}

pub(crate) fn absolute_time(version: &Version) -> SharedString {
    let Ok(time) = time::OffsetDateTime::from_unix_timestamp(version.saved_at / 1000) else {
        return SharedString::default();
    };
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    time_format::format_localized_timestamp(
        time,
        time::OffsetDateTime::now_utc(),
        local_offset,
        time_format::TimestampFormat::EnhancedAbsolute,
    )
    .into()
}

async fn contents(path: PathBuf, version: &Version, cx: &mut AsyncWindowContext) -> Result<String> {
    cx.update(|_, cx| {
        let history = LocalHistory::try_global(cx).context("there is no local history")?;
        anyhow::Ok(history.read(cx).contents(path, version.id, cx))
    })??
    .await
}

impl File {
    fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn title(&self, version: &Version) -> SharedString {
        format!("{} ({})", self.name(), absolute_time(version)).into()
    }

    pub(crate) fn compare_with_current(&self, version: Version, window: &mut Window, cx: &mut App) {
        self.compare(version, None, window, cx);
    }

    pub(crate) fn compare_with_previous(
        &self,
        previous: Version,
        version: Version,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.compare(previous, Some(version), window, cx);
    }

    /// Compares with the file itself if there is no newer version.
    fn compare(&self, older: Version, newer: Option<Version>, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        window
            .spawn(cx, async move |cx| {
                let project = this
                    .workspace
                    .read_with(cx, |workspace, _| workspace.project().clone())?;
                let old_text = contents(this.path.clone(), &older, cx).await?;
                let old_buffer = cx.new(|cx| Buffer::local(old_text, cx));
                let old_title = this.title(&older);
                let (new_buffer, new_title) = match newer {
                    None => {
                        let buffer = project
                            .update(cx, |project, cx| {
                                project.open_buffer(this.project_path.clone(), cx)
                            })
                            .await?;
                        (buffer, this.name().into())
                    }
                    Some(newer) => {
                        let text = contents(this.path.clone(), &newer, cx).await?;
                        let languages =
                            project.read_with(cx, |project, _| project.languages().clone());
                        // Files without a known language are shown as plain text.
                        let language = languages.load_language_for_file_path(&this.path).await.ok();
                        let buffer = project.update(cx, |project, cx| {
                            project.create_local_buffer(&text, language, false, cx)
                        });
                        buffer.update(cx, |buffer, cx| {
                            buffer.set_capability(Capability::ReadOnly, cx)
                        });
                        (buffer, this.title(&newer))
                    }
                };
                let diff = build_buffer_diff(&old_buffer, &new_buffer, cx).await?;
                this.workspace.update_in(cx, |workspace, window, cx| {
                    let workspace_entity = cx.entity();
                    let view = cx.new(|cx| {
                        FileDiffView::new(
                            old_buffer,
                            new_buffer,
                            diff,
                            project,
                            workspace_entity,
                            window,
                            cx,
                        )
                        .with_titles(old_title, new_title, cx)
                    });
                    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                })
            })
            .detach_and_prompt_err(&t!("Failed to open version"), window, cx, |_, _, _| None);
    }

    /// Writes the version to the file. This can be undone in the editor.
    pub(crate) fn restore(&self, version: Version, window: &mut Window, cx: &mut App) {
        let this = self.clone();
        window
            .spawn(cx, async move |cx| {
                let project = this
                    .workspace
                    .read_with(cx, |workspace, _| workspace.project().clone())?;
                let text = contents(this.path.clone(), &version, cx).await?;
                write_to_file(&project, this.project_path.clone(), text, cx).await?;
                this.workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_path(this.project_path.clone(), None, true, window, cx)
                    })?
                    .await?;
                anyhow::Ok(())
            })
            .detach_and_prompt_err(&t!("Failed to restore version"), window, cx, |_, _, _| None);
    }

    pub(crate) fn delete(&self, version: Version, window: &mut Window, cx: &mut App) {
        let path = self.path.clone();
        self.confirm_and_delete(
            t!("Are you sure you want to delete this version?").into(),
            move |history, cx| history.delete(path, version.id, cx),
            window,
            cx,
        );
    }

    pub(crate) fn delete_all(&self, window: &mut Window, cx: &mut App) {
        let path = self.path.clone();
        self.confirm_and_delete(
            t!(
                "Are you sure you want to delete all saved versions of {file}?",
                file = self.name()
            )
            .into(),
            move |history, cx| history.delete_all(path, cx),
            window,
            cx,
        );
    }

    fn confirm_and_delete(
        &self,
        message: SharedString,
        delete: impl FnOnce(
            &mut LocalHistory,
            &mut gpui::Context<LocalHistory>,
        ) -> gpui::Task<Result<()>>
        + 'static,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(history) = LocalHistory::try_global(cx) else {
            return;
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            None,
            &[
                gpui::PromptButton::new(t!("Delete")),
                gpui::PromptButton::cancel(t!("Cancel")),
            ],
            cx,
        );
        window
            .spawn(cx, async move |cx| {
                if answer.await == Ok(0) {
                    history.update(cx, delete).await?;
                }
                anyhow::Ok(())
            })
            .detach_and_prompt_err(&t!("Failed to delete version"), window, cx, |_, _, _| None);
    }
}

async fn write_to_file(
    project: &Entity<Project>,
    project_path: ProjectPath,
    text: String,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let buffer = project
        .update(cx, |project, cx| project.open_buffer(project_path, cx))
        .await?;
    let diff = buffer
        .read_with(cx, |buffer, cx| buffer.diff(text, cx))
        .await;
    buffer.update(cx, |buffer, cx| {
        buffer.finalize_last_transaction();
        buffer.apply_diff(diff, cx);
    });
    project
        .update(cx, |project, cx| project.save_buffer(buffer, cx))
        .await
}

async fn restore_deleted_file(
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    let files = cx
        .update(|_, cx| {
            let history = LocalHistory::try_global(cx)?;
            Some(history.read(cx).files(cx))
        })?
        .context("there is no local history")?
        .await?;
    let deleted = project.read_with(cx, |project, cx| {
        files
            .into_iter()
            .filter_map(|file| {
                let project_path = project.project_path_for_absolute_path(&file.path, cx)?;
                project
                    .entry_for_path(&project_path, cx)
                    .is_none()
                    .then_some((file, project_path))
            })
            .collect::<Vec<_>>()
    });
    if deleted.is_empty() {
        let answer = cx.update(|window, cx| {
            window.prompt(
                PromptLevel::Info,
                &t!("No deleted files to restore"),
                Some(&t!(
                    "Only files that were edited in Cheetah before they were deleted can be restored."
                )),
                &[gpui::PromptButton::new(t!("Ok"))],
                cx,
            )
        })?;
        answer.await.ok();
        return Ok(());
    }
    let options = deleted
        .iter()
        .map(|(file, project_path)| {
            SharedString::from(format!(
                "{} ({})",
                project_path.path.as_unix_str(),
                absolute_time(&file.latest)
            ))
        })
        .collect();
    let choice = cx
        .update(|window, cx| {
            picker_prompt::prompt(
                &t!("Select a deleted file to restore"),
                options,
                workspace.clone(),
                window,
                cx,
            )
        })?
        .await;
    let Some((file, project_path)) = choice.and_then(|index| deleted.into_iter().nth(index)) else {
        return Ok(());
    };
    let text = contents(file.path, &file.latest, cx).await?;
    write_to_file(&project, project_path.clone(), text, cx).await?;
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_path(project_path, None, true, window, cx)
        })?
        .await?;
    Ok(())
}
