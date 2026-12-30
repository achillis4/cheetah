//! Keeps copies of files when they are saved in the app, so that earlier contents can be looked at
//! and restored without Git.

mod storage;

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result};
use futures::{
    StreamExt as _,
    channel::{mpsc, oneshot},
};
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task, TaskExt as _};
use language::{Buffer, BufferEvent, Rope};
use project::buffer_store::{BufferStore, BufferStoreEvent};
use settings::{RegisterSetting, Settings};
use storage::Storage;
use util::ResultExt as _;
use uuid::Uuid;

pub use storage::{FileWithHistory, Version, VersionKind};

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct LocalHistorySettings {
    pub enabled: bool,
    pub max_file_size: usize,
    pub max_file_entries: usize,
}

impl Settings for LocalHistorySettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.workspace.local_history.unwrap_or_default();
        Self {
            enabled: content.enabled.unwrap_or(true),
            max_file_size: content.max_file_size.unwrap_or(256),
            max_file_entries: content.max_file_entries.unwrap_or(50),
        }
    }
}

type Work = Box<dyn FnOnce(&Storage) + Send>;

/// The saved versions of all files, which every window shares.
pub struct LocalHistory {
    /// One task does all the work, so versions are stored and read in the order of the requests.
    work: mpsc::UnboundedSender<Work>,
    _worker: Task<()>,
}

/// The versions of this file changed.
pub struct HistoryChanged(pub PathBuf);

impl EventEmitter<HistoryChanged> for LocalHistory {}

struct GlobalLocalHistory(Entity<LocalHistory>);

impl Global for GlobalLocalHistory {}

pub fn init(cx: &mut App) {
    init_in(paths::data_dir().join("local_history"), cx);
}

#[cfg(any(test, feature = "test-support"))]
pub fn init_test(cx: &mut App) -> tempfile::TempDir {
    #[allow(clippy::expect_used, reason = "only used by tests")]
    let directory = tempfile::tempdir().expect("temporary folder");
    init_in(directory.path().join("local_history"), cx);
    directory
}

fn init_in(root: PathBuf, cx: &mut App) {
    let history = cx.new(|cx| LocalHistory::new(root, cx));
    cx.set_global(GlobalLocalHistory(history.clone()));
    cx.observe_new(move |_: &mut BufferStore, _, cx| {
        let history = history.clone();
        cx.subscribe_self(move |_, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                track(history.clone(), buffer, cx);
            }
        })
        .detach();
    })
    .detach();
}

fn track(history: Entity<LocalHistory>, buffer: &Entity<Buffer>, cx: &mut App) {
    let mut path = local_path(buffer.read(cx), cx);
    cx.subscribe(buffer, move |buffer, event, cx| match event {
        BufferEvent::Saved => record(&history, &buffer, VersionKind::Saved, cx),
        BufferEvent::DirtyChanged if buffer.read(cx).is_dirty() => {
            record(&history, &buffer, VersionKind::BeforeEditing, cx)
        }
        BufferEvent::FileHandleChanged => {
            let new_path = local_path(buffer.read(cx), cx);
            if new_path != path
                && let Some(old_path) = std::mem::replace(&mut path, new_path)
                && let Some(new_path) = path.clone()
            {
                history.update(cx, |history, cx| history.follow(old_path, new_path, cx));
            }
        }
        _ => {}
    })
    .detach();
}

fn local_path(buffer: &Buffer, cx: &App) -> Option<PathBuf> {
    Some(buffer.file()?.as_local()?.abs_path(cx))
}

fn record(
    history: &Entity<LocalHistory>,
    buffer: &Entity<Buffer>,
    kind: VersionKind,
    cx: &mut App,
) {
    let buffer = buffer.read(cx);
    let settings = LocalHistorySettings::get_global(cx);
    let (enabled, limit) = (settings.enabled, settings.max_file_entries);
    let is_too_large = buffer.len() > settings.max_file_size.saturating_mul(1024);
    // Private files are the ones with passwords and keys, which shouldn't be copied around.
    let is_private = buffer.file().is_none_or(|file| file.is_private());
    if !enabled || is_too_large || is_private {
        return;
    }
    let Some(path) = local_path(buffer, cx) else {
        return;
    };
    let (text, saved_at) = match kind {
        VersionKind::Saved => (buffer.as_rope().clone(), SystemTime::now()),
        VersionKind::BeforeEditing => {
            let Some(modified) = buffer.saved_mtime() else {
                return;
            };
            (
                buffer.rope_for_version(buffer.saved_version()),
                modified.timestamp_for_user(),
            )
        }
    };
    let line_ending = buffer.line_ending();
    history.update(cx, |history, cx| {
        history
            .record(path, text, line_ending, kind, saved_at, limit, cx)
            .detach();
    });
}

fn milliseconds(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
        .unwrap_or_default()
}

impl LocalHistory {
    fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        let (work, mut requests) = mpsc::unbounded::<Work>();
        Self {
            work,
            _worker: cx.background_spawn(async move {
                let storage = Storage::new(root);
                while let Some(request) = requests.next().await {
                    request(&storage);
                }
            }),
        }
    }

    /// `None` where files are not recorded, such as in most tests.
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalLocalHistory>()
            .map(|history| history.0.clone())
    }

    fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Storage) -> Result<T> + Send + 'static,
        cx: &App,
    ) -> Task<Result<T>> {
        let (sender, receiver) = oneshot::channel();
        let sent = self.work.unbounded_send(Box::new(move |storage| {
            // The receiver is gone when nobody waits for the result.
            sender.send(work(storage)).ok();
        }));
        cx.background_spawn(async move {
            sent.ok().context("the local history has stopped")?;
            receiver.await?
        })
    }

    fn run_and_notify(
        &self,
        path: PathBuf,
        work: impl FnOnce(&Storage, &Path) -> Result<bool> + Send + 'static,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let work = self.run(
            {
                let path = path.clone();
                move |storage| work(storage, &path)
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            if work.await? {
                this.update(cx, |_, cx| cx.emit(HistoryChanged(path)))?;
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        path: PathBuf,
        text: Rope,
        line_ending: text::LineEnding,
        kind: VersionKind,
        saved_at: SystemTime,
        limit: usize,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let task = self.run_and_notify(
            path,
            move |storage, path| {
                let contents = line_ending.apply(text.to_string());
                storage.record(path, &contents, kind, milliseconds(saved_at), limit)
            },
            cx,
        );
        cx.background_spawn(async move {
            task.await.log_err();
        })
    }

    fn follow(&self, old_path: PathBuf, new_path: PathBuf, cx: &mut Context<Self>) {
        self.run_and_notify(
            new_path,
            move |storage, new_path| {
                // "Save as" leaves the old file where it was, with its history.
                if old_path.exists() {
                    return Ok(false);
                }
                storage.rename(&old_path, new_path)?;
                Ok(true)
            },
            cx,
        )
        .detach_and_log_err(cx);
    }

    /// The versions of a file, newest first
    pub fn versions(&self, path: PathBuf, cx: &App) -> Task<Result<Vec<Version>>> {
        self.run(move |storage| storage.versions(&path), cx)
    }

    /// The contents with the line endings that the file had
    pub fn contents(&self, path: PathBuf, id: Uuid, cx: &App) -> Task<Result<String>> {
        self.run(move |storage| storage.contents(&path, id), cx)
    }

    /// Every file with a history, the most recently saved first
    pub fn files(&self, cx: &App) -> Task<Result<Vec<FileWithHistory>>> {
        self.run(|storage| storage.files(), cx)
    }

    pub fn delete(&self, path: PathBuf, id: Uuid, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.run_and_notify(
            path,
            move |storage, path| storage.delete(path, id).map(|()| true),
            cx,
        )
    }

    pub fn delete_all(&self, path: PathBuf, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.run_and_notify(
            path,
            |storage, path| storage.delete_all(path).map(|()| true),
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::TestAppContext;
    use language::Point;
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    fn init_test(cx: &mut TestAppContext) -> tempfile::TempDir {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            super::init_test(cx)
        })
    }

    async fn contents(path: &str, cx: &mut TestAppContext) -> Vec<(VersionKind, String)> {
        cx.run_until_parked();
        let history = cx.update(|cx| LocalHistory::try_global(cx).expect("initialized"));
        let path = PathBuf::from(path);
        let versions = history
            .read_with(cx, |history, cx| history.versions(path.clone(), cx))
            .await
            .expect("versions");
        let mut contents = Vec::new();
        for version in versions {
            let text = history
                .read_with(cx, |history, cx| {
                    history.contents(path.clone(), version.id, cx)
                })
                .await
                .expect("contents");
            contents.push((version.kind, text));
        }
        contents
    }

    #[gpui::test]
    async fn test_saving_keeps_versions(cx: &mut TestAppContext) {
        let _directory = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ "a.txt": "one\r\ntwo\r\n", ".env": "SECRET=1" }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let open = |path: &'static str, cx: &mut TestAppContext| {
            project.update(cx, |project, cx| project.open_local_buffer(path, cx))
        };
        let buffer = open(path!("/project/a.txt"), cx).await.expect("opens");
        assert!(contents(path!("/project/a.txt"), cx).await.is_empty());

        buffer.update(cx, |buffer, cx| {
            buffer.edit([(Point::new(0, 0)..Point::new(0, 3), "1")], None, cx);
            buffer.edit([(Point::new(1, 0)..Point::new(1, 3), "2")], None, cx);
        });
        let original = (VersionKind::BeforeEditing, "one\r\ntwo\r\n".to_string());
        assert_eq!(
            contents(path!("/project/a.txt"), cx).await,
            std::slice::from_ref(&original),
            "the original is kept before it is overwritten"
        );

        project
            .update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
            .await
            .expect("saves");
        let saved = (VersionKind::Saved, "1\r\n2\r\n".to_string());
        assert_eq!(
            contents(path!("/project/a.txt"), cx).await,
            [saved.clone(), original.clone()]
        );

        // Contents that came from elsewhere are kept as well once they are edited.
        fs.save(
            path!("/project/a.txt").as_ref(),
            &"elsewhere\n".into(),
            Default::default(),
        )
        .await
        .expect("writes");
        cx.run_until_parked();
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "x")], None, cx));
        let elsewhere = (VersionKind::BeforeEditing, "elsewhere\n".to_string());
        assert_eq!(
            contents(path!("/project/a.txt"), cx).await,
            [elsewhere, saved, original]
        );

        let private = open(path!("/project/.env"), cx).await.expect("opens");
        private.update(cx, |buffer, cx| buffer.edit([(0..0, "x")], None, cx));
        project
            .update(cx, |project, cx| project.save_buffer(private, cx))
            .await
            .expect("saves");
        assert!(contents(path!("/project/.env"), cx).await.is_empty());
    }

    #[gpui::test]
    async fn test_history_follows_a_renamed_file(cx: &mut TestAppContext) {
        let _directory = init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ "a.txt": "a" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/project/a.txt"), cx)
            })
            .await
            .expect("opens");
        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "x")], None, cx));
        cx.run_until_parked();
        fs.rename(
            path!("/project/a.txt").as_ref(),
            path!("/project/b.txt").as_ref(),
            Default::default(),
        )
        .await
        .expect("renames");
        assert_eq!(contents(path!("/project/b.txt"), cx).await.len(), 1);
        assert!(contents(path!("/project/a.txt"), cx).await.is_empty());
    }
}
