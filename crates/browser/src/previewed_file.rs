use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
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

use crate::{
    BrowserView, GlobalEngineProvider, PageStorage, is_enabled,
    matroska::Matroska,
    transcode::{Transcoder, find_ffmpeg},
};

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
    /// Whether the player streams the file, when it can, instead of letting the engine read it.
    streams: bool,
    stream: Option<Stream>,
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
            "mp3" | "wav" | "ogg" | "oga" | "opus" | "flac" | "m4a" | "weba" | "wma" => {
                Some(Self::Audio)
            }
            "mp4" | "m4v" | "mov" | "webm" | "ogv" | "mkv" | "avi" | "wmv" | "flv" | "mpg"
            | "mpeg" | "m2ts" | "mts" | "3gp" => Some(Self::Video),
            _ => None,
        }
    }
}

/// What the player adds to its address when the engine can't play the file.
const UNPLAYABLE: &str = "unplayable";
/// What the player adds to its address when it plays the picture but can't play the sound.
const SILENT: &str = "silent";
/// What the player adds to its address when the file needs FFmpeg, which isn't installed.
const NEEDS_FFMPEG: &str = "needs-ffmpeg";

/// The scheme a player fetches the parts of a streamed file from.
pub const MEDIA_SCHEME: &str = "cheetah-media";

/// The files players stream, by the token in their addresses.
static STREAMS: LazyLock<parking_lot::Mutex<HashMap<String, Arc<StreamSource>>>> =
    LazyLock::new(Default::default);

enum StreamSource {
    Matroska(Matroska),
    Transcoder(Transcoder),
}

impl StreamSource {
    fn respond(&self, path: &str) -> Result<(Vec<u8>, &'static str)> {
        match self {
            Self::Matroska(matroska) => matroska.respond(path),
            Self::Transcoder(transcoder) => transcoder.respond(path),
        }
    }
}

/// A file a player streams, until this is dropped. Only such files can be read through
/// [`MEDIA_SCHEME`].
struct Stream {
    token: String,
}

/// How a file that needs streaming is played.
struct StreamOpening {
    stream: Option<Stream>,
    /// Whether the file needs FFmpeg, which isn't installed.
    needs_ffmpeg: bool,
}

impl Stream {
    /// Streams a Matroska or WebM file itself when it can, and through FFmpeg when it can't,
    /// or when the file is in a format WebKit can't play.
    fn open(path: &Path) -> StreamOpening {
        let log_error = |error: anyhow::Error| {
            log::info!("{} is played without streaming: {error:#}", path.display());
        };
        let mut matroska = None;
        if is_matroska(path) {
            match Matroska::open(path) {
                Ok(opened) if !opened.is_silent() => {
                    return StreamOpening {
                        stream: Some(Self::register(StreamSource::Matroska(opened))),
                        needs_ffmpeg: false,
                    };
                }
                Ok(opened) => matroska = Some(opened),
                Err(error) => log_error(error),
            }
        }
        let transcoder = match find_ffmpeg() {
            Some((ffmpeg, ffprobe)) => Transcoder::open(path, &ffmpeg, &ffprobe)
                .map_err(log_error)
                .ok(),
            None => None,
        };
        let source = transcoder
            .map(StreamSource::Transcoder)
            .or(matroska.map(StreamSource::Matroska));
        StreamOpening {
            needs_ffmpeg: source.is_none() && needs_ffmpeg(path) && find_ffmpeg().is_none(),
            stream: source.map(Self::register),
        }
    }

    fn register(source: StreamSource) -> Self {
        let token = uuid::Uuid::new_v4().simple().to_string();
        STREAMS.lock().insert(token.clone(), Arc::new(source));
        Self { token }
    }

    fn url(&self) -> String {
        format!("{MEDIA_SCHEME}://{}/", self.token)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        STREAMS.lock().remove(&self.token);
    }
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn is_matroska(path: &Path) -> bool {
    has_extension(path, &["mkv", "webm", "weba"])
}

/// Formats WebKit doesn't play at all.
fn needs_ffmpeg(path: &Path) -> bool {
    has_extension(
        path,
        &[
            "ogv", "avi", "wmv", "flv", "mpg", "mpeg", "m2ts", "mts", "3gp", "wma",
        ],
    )
}

fn is_streamed(path: &Path) -> bool {
    is_matroska(path) || needs_ffmpeg(path)
}

/// Answers a player's request for part of a file it streams.
pub fn respond_to_media_request(url: &str) -> Result<(Vec<u8>, &'static str)> {
    let rest = url
        .strip_prefix(MEDIA_SCHEME)
        .and_then(|rest| rest.strip_prefix("://"))
        .with_context(|| format!("not a {MEDIA_SCHEME} address: {url}"))?;
    let (token, path) = rest.split_once('/').context("an address with no path")?;
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let source = STREAMS
        .lock()
        .get(token)
        .cloned()
        .context("the file is no longer open")?;
    source.respond(path)
}

/// Plays a file through Media Source Extensions, fetching from the keyframe before the playhead
/// to half a minute ahead, and dropping what is further behind, so that memory stays small however
/// long the file is. Falls back to the engine reading the file itself.
const STREAM_SCRIPT: &str = r#"
(async () => {
  const media = document.querySelector("[data-stream]");
  if (!media) return;
  const base = media.dataset.stream;
  const playFile = () => {
    media.srcObject = null;
    media.src = media.dataset.file;
  };
  const AHEAD = 30;
  const BEHIND = 30;
  let index, source, buffers;
  const get = async path => {
    const response = await fetch(base + path);
    if (!response.ok) throw new Error(`${path}: ${await response.text()}`);
    return response;
  };
  const bytes = async path => new Uint8Array(await (await get(path)).arrayBuffer());
  const settle = buffer => buffer.updating
    ? new Promise(resolve => buffer.addEventListener("updateend", resolve, { once: true }))
    : Promise.resolve();
  const append = async (buffer, data) => {
    await settle(buffer);
    try {
      buffer.appendBuffer(data);
    } catch (error) {
      if (error.name !== "QuotaExceededError") throw error;
      buffer.remove(0, Math.max(0, media.currentTime - 5));
      await settle(buffer);
      buffer.appendBuffer(data);
    }
    await settle(buffer);
  };
  const remove = async (buffer, start, end) => {
    await settle(buffer);
    if (end > start) buffer.remove(start, end);
    await settle(buffer);
  };
  const isBuffered = time => buffers.every(({ buffer }) => {
    const ranges = buffer.buffered;
    for (let i = 0; i < ranges.length; i++) {
      if (ranges.start(i) <= time && time < ranges.end(i)) return true;
    }
    return false;
  });
  const openSource = async () => {
    source = new MediaSource();
    media.srcObject = source;
    await new Promise(resolve => source.addEventListener("sourceopen", resolve, { once: true }));
    if (index.duration > 0) source.duration = index.duration;
  };
  // FFmpeg's stream from the playhead, restarted when the playhead leaves what is loaded.
  const playTranscoded = async () => {
    await openSource();
    const buffer = source.addSourceBuffer(index.type);
    buffers = [{ buffer }];
    let start = 0, chunk = 0, generation = 0, restart = false, ended = false, pumping = false;
    const pump = async () => {
      if (pumping) return;
      pumping = true;
      try {
        for (;;) {
          if (restart) {
            restart = false;
            ended = false;
            chunk = 0;
            await remove(buffer, 0, Infinity);
          }
          if (ended) break;
          const ranges = buffer.buffered;
          const end = ranges.length ? ranges.end(ranges.length - 1) : start;
          if (end - media.currentTime >= AHEAD) break;
          const current = generation;
          const data = await bytes(`chunk/${Math.round(start * 1000)}/${chunk}`);
          if (current !== generation) continue;
          if (data.byteLength === 0) {
            ended = true;
            await settle(buffer);
            if (source.readyState === "open") source.endOfStream();
            break;
          }
          await append(buffer, data);
          chunk++;
          const behind = media.currentTime - BEHIND;
          if (buffer.buffered.length && buffer.buffered.start(0) < behind) {
            await remove(buffer, 0, behind);
          }
        }
      } catch (error) {
        console.error(error);
      } finally {
        pumping = false;
      }
    };
    media.addEventListener("seeking", () => {
      if (isBuffered(media.currentTime)) return pump();
      generation++;
      restart = true;
      start = media.currentTime;
      pump();
    });
    media.addEventListener("timeupdate", pump);
    pump();
  };
  try {
    index = await (await get("index")).json();
    if (index.mode === "transcode") return await playTranscoded();
    const tracks = index.tracks.filter(track => MediaSource.isTypeSupported(track.type));
    if (tracks.length === 0 || index.tracks.some(track => track.video && !tracks.includes(track))) {
      return playFile();
    }
    await openSource();
    buffers = tracks.map(track => ({ track, buffer: source.addSourceBuffer(track.type) }));
    for (const { track, buffer } of buffers) {
      const data = await bytes(`init/${track.id}`);
      if (data.byteLength) await append(buffer, data);
    }
    if (index.silent || index.tracks.some(track => !track.video && !tracks.includes(track))) {
      const showSilent = () => setTimeout(() => location.replace('#silent'));
      if (media.readyState >= 1) showSilent();
      else media.addEventListener("loadedmetadata", showSilent, { once: true });
    }
  } catch (error) {
    console.error(error);
    return playFile();
  }
  const starts = index.segments;
  const segmentAt = time => {
    let low = 0, high = starts.length - 1;
    while (low < high) {
      const middle = (low + high + 1) >> 1;
      if (starts[middle] <= time) low = middle; else high = middle - 1;
    }
    return low;
  };
  let next = 0, generation = 0, clear = false, pumping = false;
  const pump = async () => {
    if (pumping) return;
    pumping = true;
    try {
      for (;;) {
        if (clear) {
          clear = false;
          for (const { buffer } of buffers) await remove(buffer, 0, Infinity);
        }
        if (next >= starts.length || starts[next] - media.currentTime >= AHEAD) break;
        const current = generation, segment = next;
        const parts = await Promise.all(
          buffers.map(({ track }) => bytes(`segment/${track.id}/${segment}`)));
        if (current !== generation) continue;
        for (let i = 0; i < buffers.length; i++) {
          const { track, buffer } = buffers[i];
          let part = parts[i];
          if (track.raw) {
            // A bare stream starts with where it goes on the timeline.
            await settle(buffer);
            buffer.timestampOffset = new DataView(part.buffer).getFloat64(0);
            part = part.subarray(8);
          }
          await append(buffer, part);
        }
        if (current !== generation) continue;
        next = segment + 1;
        const behind = media.currentTime - BEHIND;
        for (const { buffer } of buffers) {
          if (buffer.buffered.length && buffer.buffered.start(0) < behind) {
            await remove(buffer, 0, behind);
          }
        }
      }
      if (next >= starts.length && source.readyState === "open") source.endOfStream();
    } catch (error) {
      console.error(error);
    } finally {
      pumping = false;
    }
  };
  media.addEventListener("seeking", () => {
    if (!isBuffered(media.currentTime)) {
      generation++;
      clear = true;
      next = segmentAt(media.currentTime);
    }
    pump();
  });
  media.addEventListener("timeupdate", pump);
  pump();
})();
"#;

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

    /// Writes the page, which streams the file from `stream` when there is one. A file that
    /// needs FFmpeg, which isn't installed, asks for it when the engine can't play it.
    fn write(self, file: &Path, stream: Option<&str>, needs_ffmpeg: bool) -> Result<()> {
        let unplayable = if needs_ffmpeg {
            NEEDS_FFMPEG
        } else {
            UNPLAYABLE
        };
        let Self {
            path,
            element,
            color_scheme,
            background,
        } = self;
        let source = file_url(file).replace('&', "&amp;");
        let (source_attribute, stream_script) = match stream {
            Some(stream) => (
                format!(r#"data-file="{source}" data-stream="{stream}""#),
                STREAM_SCRIPT,
            ),
            None => (format!(r#"src="{source}""#), ""),
        };
        let page = format!(
            r#"<!DOCTYPE html>
<meta charset="utf-8">
<style>
html {{ color-scheme: {color_scheme}; background: {background} }}
body {{ margin: 0; height: 100vh; display: grid; place-items: center }}
video {{ max-width: 100vw; max-height: 100vh }}
audio {{ width: min(600px, 90vw) }}
</style>
<{element} controls {source_attribute} onerror="location.replace('#{unplayable}')" onloadedmetadata="if (location.hash) location.replace('#')"></{element}>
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
{stream_script}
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
        stream: Option<Stream>,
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
            streams: stream.is_some(),
            stream,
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
            let Ok((local_path, player, streams)) = this.update(cx, |this, cx| {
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
                (local_path, this.player.clone(), this.streams)
            }) else {
                return;
            };
            let Some(local_path) = local_path.await.log_err() else {
                return;
            };
            let StreamOpening {
                stream,
                needs_ffmpeg,
            } = if streams {
                let local_path = local_path.clone();
                cx.background_spawn(async move { Stream::open(&local_path) })
                    .await
            } else {
                StreamOpening {
                    stream: None,
                    needs_ffmpeg: false,
                }
            };
            if let Some(player) = player {
                cx.background_spawn({
                    let local_path = local_path.clone();
                    let stream = stream.as_ref().map(Stream::url);
                    async move { player.write(&local_path, stream.as_deref(), needs_ffmpeg) }
                })
                .await
                .log_err();
            }
            this.update(cx, |this, cx| {
                this.local_path = local_path;
                this.stream = stream;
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
        let streams = provider.0.streams_media() && is_streamed(&absolute_path);
        let project = project.clone();
        let path = path.clone();
        let on_this_machine = path_on_this_machine(&project, &path, cx);
        if kind == FileKind::Pdf
            && let Some(local_path) = on_this_machine
        {
            let file =
                cx.new(|cx| Self::new(&project, path, local_path, None, None, false, None, cx));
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
            let StreamOpening {
                stream,
                needs_ffmpeg,
            } = if streams {
                let local_path = local_path.clone();
                cx.background_spawn(async move { Stream::open(&local_path) })
                    .await
            } else {
                StreamOpening {
                    stream: None,
                    needs_ffmpeg: false,
                }
            };
            let player = cx.update(|cx| Player::new(kind, directory.path(), cx));
            if let Some(player) = player.clone() {
                cx.background_spawn({
                    let local_path = local_path.clone();
                    let stream = stream.as_ref().map(Stream::url);
                    async move { player.write(&local_path, stream.as_deref(), needs_ffmpeg) }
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
                    stream,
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
        let message = match fragment {
            UNPLAYABLE => t!("Cheetah can't play the format of this file."),
            SILENT => t!("Cheetah can't play the sound of this file."),
            NEEDS_FFMPEG => t!("Install FFmpeg to play this format in Cheetah."),
            _ => return None,
        };
        if !self.shows_file(cx) {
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
                .child(div().flex_1().child(Label::new(message)))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_streamed_files_are_served_while_open() {
        let file = crate::matroska::tests::write_file("V_VP9", &[], "A_OPUS");
        let stream = Stream::open(file.path()).stream.unwrap();
        let url = stream.url();
        assert!(url.starts_with("cheetah-media://"), "{url}");
        let (index, mime) = respond_to_media_request(&format!("{url}index")).unwrap();
        assert_eq!(mime, "application/json");
        assert!(String::from_utf8(index).unwrap().contains("vp9"));
        assert!(respond_to_media_request(&format!("{url}nothing")).is_err());
        assert!(respond_to_media_request("cheetah-media://unknown/index").is_err());
        drop(stream);
        assert!(
            respond_to_media_request(&format!("{url}index")).is_err(),
            "a closed file can't be read"
        );

        let not_matroska = tempfile::NamedTempFile::new().unwrap();
        assert!(Stream::open(not_matroska.path()).stream.is_none());
    }

    #[test]
    fn test_streaming_player_keeps_the_file_to_fall_back_to() {
        let directory = tempfile::tempdir().unwrap();
        let player = Player {
            path: directory.path().join("player.html"),
            element: "video",
            color_scheme: "dark",
            background: "black".into(),
        };
        player
            .clone()
            .write(
                Path::new(util::path!("/files/a.mkv")),
                Some("cheetah-media://token/"),
                false,
            )
            .unwrap();
        let page = std::fs::read_to_string(&player.path).unwrap();
        assert!(
            page.contains(&format!(
                r#"data-file="{}" data-stream="cheetah-media://token/""#,
                util::uri!("file:///files/a.mkv")
            )),
            "{page}"
        );
        assert!(!page.contains(" src="), "the page streams the file: {page}");
        assert!(page.contains("new MediaSource()"), "{page}");

        player
            .clone()
            .write(Path::new(util::path!("/files/a.mp4")), None, false)
            .unwrap();
        let page = std::fs::read_to_string(&player.path).unwrap();
        let source = format!(r#"src="{}""#, util::uri!("file:///files/a.mp4"));
        assert!(page.contains(&source), "{page}");
        player
            .clone()
            .write(Path::new(util::path!("/files/a.avi")), None, true)
            .unwrap();
        let page = std::fs::read_to_string(&player.path).unwrap();
        assert!(page.contains("#needs-ffmpeg"), "{page}");
        assert!(!page.contains("MediaSource"), "{page}");
        assert!(is_matroska(Path::new("a.MKV")) && !is_matroska(Path::new("a.mp4")));
    }
}
