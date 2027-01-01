use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result};
use file_icons::FileIcons;
use gpui::{App, Context, Entity, EventEmitter, Subscription, Task, WeakEntity, Window};
use project::{Project, ProjectEntryId, ProjectPath, WorktreeId};
use settings::Settings as _;
use ui::prelude::*;
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{ItemSettings, Pane, ProjectItem, invalid_item_view::InvalidItemView};
use worktree::PathChange;

use crate::{BrowserView, GlobalEngineProvider, PageStorage, is_enabled};

/// Programs write a PDF in several steps, each of which the file system reports.
const RELOAD_DELAY: Duration = Duration::from_millis(300);

/// A PDF file of the project, which the browser's engine shows.
pub struct PdfFile {
    project: WeakEntity<Project>,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    is_deleted: bool,
    /// The file itself, or the copy of one on another machine.
    local_path: PathBuf,
    copies: Option<tempfile::TempDir>,
    reload: Task<()>,
    _subscription: Subscription,
}

pub enum PdfFileEvent {
    /// The contents or the name.
    Changed,
}

impl EventEmitter<PdfFileEvent> for PdfFile {}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// Downloads a file of a remote project.
fn copy_file(
    project: &Entity<Project>,
    path: &ProjectPath,
    directory: &Path,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    let name = path.path.file_name().unwrap_or("file.pdf");
    let copy = directory.join(name);
    let download = project.update(cx, |project, cx| {
        project.download_file(path.worktree_id, path.path.clone(), copy.clone(), cx)
    });
    cx.background_spawn(async move {
        download.await?;
        Ok(copy)
    })
}

/// Where a file is on this machine, unless it is on another one.
fn path_on_this_machine(
    project: &Entity<Project>,
    path: &ProjectPath,
    cx: &App,
) -> Option<PathBuf> {
    let worktree = project
        .read(cx)
        .worktree_for_id(path.worktree_id, cx)?
        .read(cx);
    worktree.is_local().then(|| worktree.absolutize(&path.path))
}

impl PdfFile {
    fn new(
        project: &Entity<Project>,
        project_path: ProjectPath,
        local_path: PathBuf,
        copies: Option<tempfile::TempDir>,
        cx: &mut Context<Self>,
    ) -> Self {
        let entry_id = project
            .read(cx)
            .entry_for_path(&project_path, cx)
            .map(|entry| entry.id);
        Self {
            project: project.downgrade(),
            project_path,
            entry_id,
            is_deleted: false,
            local_path,
            copies,
            reload: Task::ready(()),
            _subscription: cx.subscribe(project, |this, project, event, cx| {
                if let project::Event::WorktreeUpdatedEntries(worktree_id, changes) = event {
                    this.entries_changed(&project, *worktree_id, changes, cx);
                }
            }),
        }
    }

    fn entries_changed(
        &mut self,
        project: &Entity<Project>,
        worktree_id: WorktreeId,
        changes: &worktree::UpdatedEntriesSet,
        cx: &mut Context<Self>,
    ) {
        if worktree_id != self.project_path.worktree_id {
            return;
        }
        let mut is_removed = false;
        let mut is_changed = false;
        for (path, entry_id, change) in changes.iter() {
            let is_same_path = *path == self.project_path.path;
            let is_same_entry = self.entry_id == Some(*entry_id);
            if *change == PathChange::Removed {
                is_removed |= is_same_path;
            } else if is_same_path || is_same_entry {
                is_changed = true;
                self.project_path.path = path.clone();
                self.entry_id = Some(*entry_id);
            }
        }
        if is_changed {
            self.is_deleted = false;
            self.reload(project.clone(), cx);
        } else if is_removed {
            self.is_deleted = true;
            cx.notify();
        }
    }

    fn reload(&mut self, project: Entity<Project>, cx: &mut Context<Self>) {
        self.reload = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RELOAD_DELAY).await;
            let local_path = this.update(cx, |this, cx| match &this.copies {
                Some(copies) => copy_file(&project, &this.project_path, copies.path(), cx),
                None => Task::ready(
                    path_on_this_machine(&project, &this.project_path, cx)
                        .context("the folder is no longer in the project"),
                ),
            });
            let Ok(local_path) = local_path else {
                return;
            };
            let Some(local_path) = local_path.await.log_err() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.local_path = local_path;
                cx.emit(PdfFileEvent::Changed);
            })
            .log_err();
        });
    }

    pub(crate) fn file_name(&self) -> SharedString {
        self.project_path
            .path
            .file_name()
            .unwrap_or_default()
            .to_string()
            .into()
    }

    pub(crate) fn tooltip(&self, cx: &App) -> Option<SharedString> {
        let project = self.project.upgrade()?;
        let path = project.read(cx).absolute_path(&self.project_path, cx)?;
        Some(path.compact().to_string_lossy().into_owned().into())
    }

    pub(crate) fn icon(&self, cx: &App) -> Option<Icon> {
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(self.project_path.path.as_std_path(), cx))
            .flatten()
            .map(Icon::from_path)
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.is_deleted
    }

    fn url(&self) -> String {
        url::Url::from_file_path(&self.local_path).map_or_else(|()| String::new(), String::from)
    }
}

impl project::ProjectItem for PdfFile {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        // A worktree can be a single file, whose path in it is empty.
        let absolute_path = project.read(cx).absolute_path(path, cx)?;
        let has_viewer = cx
            .try_global::<GlobalEngineProvider>()
            .is_some_and(|provider| provider.0.shows_pdf_files());
        if !has_viewer || !is_enabled(cx) || !is_pdf(&absolute_path) {
            return None;
        }
        let project = project.clone();
        let path = path.clone();
        if let Some(local_path) = path_on_this_machine(&project, &path, cx) {
            let file = cx.new(|cx| Self::new(&project, path, local_path, None, cx));
            return Some(Task::ready(Ok(file)));
        }
        Some(cx.spawn(async move |cx| {
            let copies = tempfile::Builder::new().prefix("cheetah-pdf-").tempdir()?;
            let copy = cx
                .update(|cx| copy_file(&project, &path, copies.path(), cx))
                .await?;
            Ok(cx.new(|cx| Self::new(&project, path, copy, Some(copies), cx)))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

impl ProjectItem for BrowserView {
    type Item = PdfFile;

    fn for_project_item(
        _: Entity<Project>,
        _: Option<&Pane>,
        file: Entity<PdfFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = Some(file.read(cx).url());
        // The tab gets its workspace once it is added to one.
        let workspace = WeakEntity::new_invalid();
        let mut this = Self::new(url, PageStorage::Shared, workspace, window, cx);
        this.show_pdf_file(file, cx);
        this
    }

    fn for_broken_project_item(
        path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(path, is_local, error, window, cx))
    }
}

/// The viewer adds the number of the page to the address.
fn is_same_page(url: &str, other: &str) -> bool {
    url.split('#').next() == other.split('#').next()
}

impl BrowserView {
    /// Follows the file, whose page is already open.
    pub(crate) fn show_pdf_file(&mut self, file: Entity<PdfFile>, cx: &mut Context<Self>) {
        let subscription = cx.subscribe(&file, |this, file, _: &PdfFileEvent, cx| {
            let url = file.read(cx).url();
            let was_shown = is_same_page(&this.url, &url);
            if let Some(engine) = this.engine.as_mut() {
                if was_shown {
                    engine.reload();
                } else {
                    engine.navigate(&url);
                }
            }
            if !was_shown {
                this.url = url.into();
            }
            cx.emit(crate::BrowserViewEvent::TitleChanged);
            cx.notify();
        });
        self.pdf = Some((file, subscription));
    }

    /// The viewer has a toolbar of its own, but a link in the file may lead elsewhere.
    pub(crate) fn shows_pdf(&self, cx: &App) -> bool {
        self.pdf
            .as_ref()
            .is_some_and(|(file, _)| is_same_page(&self.url, &file.read(cx).url()))
    }
}
