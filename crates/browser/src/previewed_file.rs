use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use file_icons::FileIcons;
use fs::{CopyOptions, Fs};
use gpui::{App, Context, Entity, EventEmitter, Rgba, Subscription, Task, WeakEntity, Window};
use i18n::t;
use project::{Project, ProjectEntryId, ProjectPath, WorktreeId};
use settings::Settings as _;
use theme::Appearance;
use ui::prelude::*;
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{ItemSettings, Pane, ProjectItem, invalid_item_view::InvalidItemView};
use worktree::PathChange;

use crate::{BrowserView, GlobalEngineProvider, PageStorage, is_enabled};

/// Programs write a PDF in several steps, each of which the file system reports.
const RELOAD_DELAY: Duration = Duration::from_millis(300);

/// A PDF, audio or video file of the project, which the browser's engine shows.
pub struct PreviewedFile {
    project: WeakEntity<Project>,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    is_deleted: bool,
    /// The file itself, or the copy of one on another machine.
    local_path: PathBuf,
    /// The page that plays the file. A PDF is shown without one.
    player: Option<Player>,
    /// Holds the player and the copy.
    directory: Option<tempfile::TempDir>,
    /// Whether a file on this machine is copied beside the player, for an engine whose pages
    /// can't read other folders.
    copies_local_file: bool,
    reload: Task<()>,
    _subscription: Subscription,
}

pub enum PreviewedFileEvent {
    /// The contents or the name.
    Changed,
}

impl EventEmitter<PreviewedFileEvent> for PreviewedFile {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    Pdf,
    Audio,
    Video,
}

impl FileKind {
    fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "pdf" => Some(Self::Pdf),
            "mp3" | "wav" | "ogg" | "oga" | "opus" | "flac" | "m4a" | "weba" => Some(Self::Audio),
            "mp4" | "m4v" | "mov" | "webm" | "ogv" | "mkv" => Some(Self::Video),
            _ => None,
        }
    }
}

/// What the player adds to its address when the engine can't play the file.
const UNPLAYABLE: &str = "unplayable";

#[derive(Clone)]
struct Player {
    path: PathBuf,
    element: &'static str,
    color_scheme: &'static str,
    background: String,
}

impl Player {
    fn new(kind: FileKind, directory: &Path, cx: &App) -> Option<Self> {
        let element = match kind {
            FileKind::Pdf => return None,
            FileKind::Audio => "audio",
            FileKind::Video => "video",
        };
        let background = Rgba::from(cx.theme().colors().editor_background.alpha(1.));
        let [red, green, blue] =
            [background.r, background.g, background.b].map(|color| (color * 255.).round() as u8);
        Some(Self {
            path: directory.join("player.html"),
            element,
            color_scheme: match cx.theme().appearance() {
                Appearance::Light => "light",
                Appearance::Dark => "dark",
            },
            background: format!("rgb({red} {green} {blue})"),
        })
    }

    fn write(self, file: &Path) -> Result<()> {
        let Self {
            path,
            element,
            color_scheme,
            background,
        } = self;
        let source = file_url(file).replace('&', "&amp;");
        let page = format!(
            r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>
html {{ color-scheme: {color_scheme}; background: {background} }}
body {{ margin: 0; height: 100vh; display: grid; place-items: center }}
video {{ max-width: 100vw; max-height: 100vh }}
audio {{ width: min(600px, 90vw) }}
</style>
<{element} controls src="{source}" onerror="location.replace('#{UNPLAYABLE}')" onloadedmetadata="if (location.hash) location.replace('#')"></{element}>
<script>
// Space plays and pauses and the arrow keys skip 5 seconds, wherever the focus is in the page.
// Captured, so that a focused control of the engine doesn't also act on the key.
addEventListener("keydown", event => {{
  if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
  const media = document.querySelector("{element}");
  const step = {{ ArrowLeft: -5, ArrowRight: 5 }}[event.key];
  if (event.key === " ") {{
    if (media.paused) media.play(); else media.pause();
  }} else if (step !== undefined) {{
    const end = Number.isFinite(media.duration) ? media.duration : Infinity;
    media.currentTime = Math.min(Math.max(media.currentTime + step, 0), end);
  }} else {{
    return;
  }}
  event.preventDefault();
  event.stopPropagation();
}}, true);
</script>
"#
        );
        std::fs::write(&path, page).context("writing the page that plays the file")
    }
}

fn file_url(path: &Path) -> String {
    url::Url::from_file_path(path).map_or_else(|()| String::new(), String::from)
}

/// Downloads a file of a remote project.
fn copy_file(
    project: &Entity<Project>,
    path: &ProjectPath,
    directory: &Path,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    let name = path.path.file_name().unwrap_or("file");
    let copy = directory.join(name);
    let download = project.update(cx, |project, cx| {
        project.download_file(path.worktree_id, path.path.clone(), copy.clone(), cx)
    });
    cx.background_spawn(async move {
        download.await?;
        Ok(copy)
    })
}

/// Copies a file of this machine beside the player. On APFS the copy is a clone, which takes
/// no time or space.
async fn copy_beside_player(fs: Arc<dyn Fs>, file: PathBuf, directory: PathBuf) -> Result<PathBuf> {
    let name = file.file_name().context("the file has no name")?;
    let copy = directory.join(name);
    fs.create_dir(&directory).await?;
    fs.copy_file(
        &file,
        &copy,
        CopyOptions {
            overwrite: true,
            ignore_if_exists: false,
        },
    )
    .await
    .with_context(|| format!("copying {}", file.display()))?;
    Ok(copy)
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

impl PreviewedFile {
    fn new(
        project: &Entity<Project>,
        project_path: ProjectPath,
        local_path: PathBuf,
        player: Option<Player>,
        directory: Option<tempfile::TempDir>,
        copies_local_file: bool,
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
            player,
            directory,
            copies_local_file,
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
            let Ok((local_path, player)) = this.update(cx, |this, cx| {
                let on_this_machine = path_on_this_machine(&project, &this.project_path, cx);
                let local_path = match (on_this_machine, &this.directory) {
                    (Some(path), Some(directory)) if this.copies_local_file => {
                        let fs = project.read(cx).fs().clone();
                        let directory = directory.path().to_path_buf();
                        cx.background_spawn(copy_beside_player(fs, path, directory))
                    }
                    (Some(path), _) => Task::ready(Ok(path)),
                    (None, Some(directory)) => {
                        copy_file(&project, &this.project_path, directory.path(), cx)
                    }
                    (None, None) => {
                        Task::ready(Err(anyhow!("the folder is no longer in the project")))
                    }
                };
                (local_path, this.player.clone())
            }) else {
                return;
            };
            let Some(local_path) = local_path.await.log_err() else {
                return;
            };
            if let Some(player) = player {
                cx.background_spawn({
                    let local_path = local_path.clone();
                    async move { player.write(&local_path) }
                })
                .await
                .log_err();
            }
            this.update(cx, |this, cx| {
                this.local_path = local_path;
                cx.emit(PreviewedFileEvent::Changed);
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
        file_url(
            self.player
                .as_ref()
                .map_or(&self.local_path, |player| &player.path),
        )
    }
}

impl project::ProjectItem for PreviewedFile {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        // A worktree can be a single file, whose path in it is empty.
        let absolute_path = project.read(cx).absolute_path(path, cx)?;
        let kind = FileKind::for_path(&absolute_path)?;
        let provider = cx.try_global::<GlobalEngineProvider>()?;
        if !provider.0.shows_files() || !is_enabled(cx) {
            return None;
        }
        let copies_local_file = kind != FileKind::Pdf && provider.0.reads_only_the_page_folder();
        let project = project.clone();
        let path = path.clone();
        let on_this_machine = path_on_this_machine(&project, &path, cx);
        if kind == FileKind::Pdf
            && let Some(local_path) = on_this_machine
        {
            let file = cx.new(|cx| Self::new(&project, path, local_path, None, None, false, cx));
            return Some(Task::ready(Ok(file)));
        }
        Some(cx.spawn(async move |cx| {
            let directory = tempfile::Builder::new().prefix("cheetah-file-").tempdir()?;
            let local_path = match on_this_machine {
                Some(local_path) if copies_local_file => {
                    let fs = cx.update(|cx| project.read(cx).fs().clone());
                    let directory = directory.path().to_path_buf();
                    cx.background_spawn(copy_beside_player(fs, local_path, directory))
                        .await?
                }
                Some(local_path) => local_path,
                None => {
                    cx.update(|cx| copy_file(&project, &path, directory.path(), cx))
                        .await?
                }
            };
            let player = cx.update(|cx| Player::new(kind, directory.path(), cx));
            if let Some(player) = player.clone() {
                cx.background_spawn({
                    let local_path = local_path.clone();
                    async move { player.write(&local_path) }
                })
                .await?;
            }
            Ok(cx.new(|cx| {
                Self::new(
                    &project,
                    path,
                    local_path,
                    player,
                    Some(directory),
                    copies_local_file,
                    cx,
                )
            }))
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
    type Item = PreviewedFile;

    fn for_project_item(
        _: Entity<Project>,
        _: Option<&Pane>,
        file: Entity<PreviewedFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let url = Some(file.read(cx).url());
        // The tab gets its workspace once it is added to one.
        let workspace = WeakEntity::new_invalid();
        let mut this = Self::new(url, PageStorage::Shared, workspace, window, cx);
        this.show_file(file, cx);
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
    pub(crate) fn show_file(&mut self, file: Entity<PreviewedFile>, cx: &mut Context<Self>) {
        let subscription = cx.subscribe(&file, |this, file, _: &PreviewedFileEvent, cx| {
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
        self.file = Some((file, subscription));
    }

    pub(crate) fn render_unplayable_file(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let (file, _) = self.file.as_ref()?;
        let (_, fragment) = self.url.split_once('#')?;
        if fragment != UNPLAYABLE || !self.shows_file(cx) {
            return None;
        }
        let path = file.read(cx).local_path.clone();
        Some(
            h_flex()
                .p_2()
                .gap_2()
                .border_b_1()
                .border_color(cx.theme().colors().border_variant)
                .child(Icon::new(IconName::Warning).color(Color::Warning))
                .child(div().flex_1().child(Label::new(t!(
                    "Cheetah can't play the format of this file."
                ))))
                .child(
                    Button::new("open-in-default-app", t!("Open in Default App"))
                        .on_click(move |_, _, cx| cx.open_with_system(&path)),
                ),
        )
    }

    /// The viewer has a toolbar of its own, but a link in the file may lead elsewhere.
    pub(crate) fn shows_file(&self, cx: &App) -> bool {
        self.file
            .as_ref()
            .is_some_and(|(file, _)| is_same_page(&self.url, &file.read(cx).url()))
    }
}
