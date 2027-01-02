//! Extensions' custom editors: pages from an extension's `webview` folder that open files in
//! place of the text editor. Text files are read and changed through the project's buffer, so
//! unsaved changes, saving, undo and remote projects work as they do in the text editor.

use std::{ops::Range, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use browser::{BrowserView, WebviewOptions};
use extension::{CustomEditorPriority, ExtensionManifest};
use file_icons::FileIcons;
use globset::{Glob, GlobSet, GlobSetBuilder};
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription,
    Task, TaskExt as _, WeakEntity, Window, div,
};
use language::{Bias, Buffer, BufferEvent};
use project::{Project, ProjectEntryId, ProjectPath};
use settings::Settings as _;
use ui::{Icon, IconName};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    ItemId, ItemSettings, MultiWorkspace, Pane, ProjectItem, SerializableItem, Workspace,
    WorkspaceId,
    item::{Item, ItemBufferKind, ItemEvent, SaveOptions},
};

use crate::{ExtensionCalls, ExtensionUi, OpenWebview, WebviewKind, watch};
use extension_host::ExtensionSettings;

/// How long a custom editor's file must stay unchanged before the extension hears of a
/// change, so that typing in another editor doesn't call it on every key.
pub(crate) const CHANGE_DELAY: Duration = Duration::from_millis(100);

/// The most a binary custom editor reads.
const MAX_BINARY_SIZE: u64 = 64 * 1024 * 1024;

/// A custom editor an extension's manifest declares.
pub(crate) struct CustomEditorDeclaration {
    pub extension: Arc<str>,
    pub view_type: Arc<str>,
    pub title: SharedString,
    /// Globs without `/`, matched against the file name.
    names: GlobSet,
    /// Globs with `/`, matched against the path in the project folder.
    paths: GlobSet,
    pub priority: CustomEditorPriority,
    pub entry: String,
    pub enable_scripts: bool,
    pub binary: bool,
}

impl CustomEditorDeclaration {
    pub fn matches(&self, path: &RelPath) -> bool {
        path.file_name()
            .is_some_and(|name| self.names.is_match(name))
            || self.paths.is_match(path.as_unix_str())
    }
}

pub(crate) fn declarations(manifest: &ExtensionManifest) -> Vec<Arc<CustomEditorDeclaration>> {
    manifest
        .custom_editors
        .iter()
        .map(|(view_type, editor)| {
            let mut names = GlobSetBuilder::new();
            let mut paths = GlobSetBuilder::new();
            for pattern in &editor.file_patterns {
                match Glob::new(pattern) {
                    Ok(glob) if pattern.contains('/') => {
                        paths.add(glob);
                    }
                    Ok(glob) => {
                        names.add(glob);
                    }
                    Err(error) => log::warn!(
                        "{}: custom editor {view_type} has an invalid file pattern: {error}",
                        manifest.id
                    ),
                }
            }
            Arc::new(CustomEditorDeclaration {
                extension: manifest.id.clone(),
                view_type: view_type.clone(),
                title: editor.title.clone().into(),
                names: names.build().log_err().unwrap_or_else(GlobSet::empty),
                paths: paths.build().log_err().unwrap_or_else(GlobSet::empty),
                priority: editor.priority,
                entry: editor
                    .entry
                    .clone()
                    .unwrap_or_else(|| "index.html".to_string()),
                enable_scripts: editor.enable_scripts,
                binary: editor.binary,
            })
        })
        .collect()
}

/// Whether `pattern` matches `path`: its file name when the pattern has no `/`, otherwise its
/// path in the project folder.
fn pattern_matches(pattern: &str, path: &RelPath) -> bool {
    let Ok(glob) = Glob::new(pattern) else {
        return false;
    };
    let glob = glob.compile_matcher();
    if pattern.contains('/') {
        glob.is_match(path.as_unix_str())
    } else {
        path.file_name().is_some_and(|name| glob.is_match(name))
    }
}

/// The custom editor that opens `path` unless the user picks another, if any: the one
/// `custom_editor_associations` names for it, or else the first `default` editor whose
/// patterns match.
pub(crate) fn default_editor(path: &RelPath, cx: &App) -> Option<Arc<CustomEditorDeclaration>> {
    let editors = &cx.try_global::<ExtensionUi>()?.custom_editors;
    let associated = ExtensionSettings::get_global(cx)
        .custom_editor_associations
        .iter()
        .filter(|(pattern, _)| pattern_matches(pattern, path))
        .max_by_key(|(pattern, _)| pattern.len())
        .map(|(_, view_type)| view_type.as_str());
    match associated {
        Some("default") => return None,
        Some(view_type) => {
            if let Some(editor) = editors
                .iter()
                .find(|editor| *editor.view_type == *view_type)
            {
                return Some(editor.clone());
            }
        }
        None => {}
    }
    editors
        .iter()
        .find(|editor| editor.priority == CustomEditorPriority::Default && editor.matches(path))
        .cloned()
}

/// Every custom editor that can open `path`, for Reopen With.
pub(crate) fn editors_for(path: &RelPath, cx: &App) -> Vec<Arc<CustomEditorDeclaration>> {
    let Some(ui) = cx.try_global::<ExtensionUi>() else {
        return Vec::new();
    };
    ui.custom_editors
        .iter()
        .filter(|editor| editor.matches(path))
        .cloned()
        .collect()
}

/// The file a custom editor shows.
pub struct CustomEditorDocument {
    pub(crate) editor: Arc<CustomEditorDeclaration>,
    pub(crate) project: WeakEntity<Project>,
    pub(crate) project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    /// The text, for editors of text files.
    pub(crate) buffer: Option<Entity<Buffer>>,
    dirty: bool,
    _subscription: Option<Subscription>,
}

impl CustomEditorDocument {
    pub(crate) fn open(
        project: &Entity<Project>,
        project_path: ProjectPath,
        editor: Arc<CustomEditorDeclaration>,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let entry_id = project
            .read(cx)
            .entry_for_path(&project_path, cx)
            .map(|entry| entry.id);
        let buffer = (!editor.binary).then(|| {
            project.update(cx, |project, cx| {
                project.open_buffer(project_path.clone(), cx)
            })
        });
        let project = project.downgrade();
        cx.spawn(async move |cx| {
            let buffer = match buffer {
                Some(buffer) => Some(buffer.await?),
                None => None,
            };
            Ok(cx.new(|cx| {
                let subscription = buffer.as_ref().map(|buffer| {
                    cx.subscribe(buffer, |this: &mut Self, buffer, event, cx| {
                        if let BufferEvent::DirtyChanged | BufferEvent::Saved = event {
                            this.dirty = buffer.read(cx).is_dirty();
                        }
                    })
                });
                Self {
                    dirty: buffer
                        .as_ref()
                        .is_some_and(|buffer| buffer.read(cx).is_dirty()),
                    editor,
                    project,
                    project_path,
                    entry_id,
                    buffer,
                    _subscription: subscription,
                }
            }))
        })
    }

    pub(crate) fn text_buffer(&self) -> Result<Entity<Buffer>> {
        self.buffer
            .clone()
            .context("this custom editor shows a binary file: read its bytes instead")
    }

    pub(crate) fn text(&self, cx: &App) -> Result<String> {
        Ok(self.text_buffer()?.read(cx).text())
    }

    /// Replaces `range` of the text, or all of it.
    pub(crate) fn edit(
        &self,
        range: Option<Range<usize>>,
        text: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        self.text_buffer()?.update(cx, |buffer, cx| {
            anyhow::ensure!(!buffer.read_only(), "the file is read-only");
            let length = buffer.len();
            let range = range.unwrap_or(0..length);
            anyhow::ensure!(
                range.start <= range.end && range.end <= length,
                "the range {range:?} isn't within the text, which is {length} bytes long"
            );
            anyhow::ensure!(
                buffer.clip_offset(range.start, Bias::Left) == range.start
                    && buffer.clip_offset(range.end, Bias::Left) == range.end,
                "the range {range:?} doesn't fall on character boundaries"
            );
            buffer.edit([(range, text)], None, cx);
            Ok(())
        })
    }

    pub(crate) fn bytes(&self, cx: &mut Context<Self>) -> Task<Result<Vec<u8>>> {
        match self.load_bytes(cx) {
            Ok(task) => cx.background_spawn(async move { Ok(task.await?.content) }),
            Err(error) => Task::ready(Err(error)),
        }
    }

    fn load_bytes(&self, cx: &mut App) -> Result<Task<Result<worktree::LoadedBinaryFile>>> {
        let project = self.project.upgrade().context("the project closed")?;
        let project = project.read(cx);
        if let Some(entry) = project.entry_for_path(&self.project_path, cx) {
            anyhow::ensure!(
                entry.size <= MAX_BINARY_SIZE,
                "the file is larger than {} MB",
                MAX_BINARY_SIZE / 1024 / 1024
            );
        }
        let worktree = project
            .worktree_for_id(self.project_path.worktree_id, cx)
            .context("the file's project folder closed")?;
        let path = self.project_path.path.clone();
        Ok(worktree.update(cx, |worktree, cx| worktree.load_binary_file(&path, cx)))
    }
}

impl project::ProjectItem for CustomEditorDocument {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let editor = default_editor(&path.path, cx)?;
        Some(Self::open(project, path.clone(), editor, cx))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }
}

pub enum CustomEditorEvent {
    UpdateTab,
}

/// A custom editor's tab.
pub struct CustomEditor {
    document: Entity<CustomEditorDocument>,
    view: Entity<BrowserView>,
    project: Entity<Project>,
    calls: Option<Arc<dyn ExtensionCalls>>,
    handle: u32,
    change_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl CustomEditor {
    fn new(
        project: Entity<Project>,
        document: Entity<CustomEditorDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = document.read(cx).editor.clone();
        let calls = cx
            .global::<ExtensionUi>()
            .extensions
            .get(&editor.extension)
            .map(|extension| extension.calls.clone());
        let root = calls
            .as_ref()
            .and_then(|calls| calls.installed_dir())
            .map(|dir| dir.join("webview"))
            .unwrap_or_default();
        let options = WebviewOptions {
            project_root: crate::webview_project_root(&editor.extension, &project, cx),
            owner: editor.extension.to_string(),
            root,
            entry: editor.entry.clone(),
            enable_scripts: editor.enable_scripts,
            embedded_files: &[],
            allowed_origins: crate::allowed_origins(&editor.extension, cx),
            retain_when_hidden: true,
        };
        let workspace = window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|multi_workspace| multi_workspace.read(cx).workspace().downgrade())
            .unwrap_or_else(WeakEntity::new_invalid);
        let title = file_name(&document.read(cx).project_path);
        let view = cx.new(|cx| {
            BrowserView::webview(
                options,
                title,
                IconName::Blocks,
                None,
                workspace,
                window,
                cx,
            )
        });

        let ui = cx.global_mut::<ExtensionUi>();
        ui.next_webview += 1;
        let handle = ui.next_webview;
        let mut subscriptions = Vec::new();
        if let Some(buffer) = document.read(cx).buffer.clone() {
            subscriptions.push(cx.subscribe(&buffer, |this, _, event, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Reloaded => this.document_changed(cx),
                BufferEvent::DirtyChanged | BufferEvent::Saved | BufferEvent::FileHandleChanged => {
                    cx.emit(CustomEditorEvent::UpdateTab)
                }
                _ => {}
            }));
        }
        if let Some(calls) = &calls {
            watch(handle, calls, editor.view_type.to_string(), &view, cx);
            let item = cx.entity_id();
            cx.global_mut::<ExtensionUi>().webviews.insert(
                handle,
                OpenWebview {
                    extension: editor.extension.clone(),
                    id: editor.view_type.to_string(),
                    view: view.downgrade(),
                    kind: WebviewKind::Editor {
                        item,
                        document: document.downgrade(),
                    },
                },
            );
            let calls = calls.clone();
            let view_type = editor.view_type.clone();
            cx.background_spawn(async move { calls.custom_editor_opened(handle, view_type).await })
                .detach_and_log_err(cx);
        }
        Self {
            document,
            view,
            project,
            calls,
            handle,
            change_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    fn document_changed(&mut self, cx: &mut Context<Self>) {
        let Some(calls) = self.calls.clone() else {
            return;
        };
        let handle = self.handle;
        let view_type = self.document.read(cx).editor.view_type.clone();
        self.change_task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(CHANGE_DELAY).await;
            // Detached, so that a later change doesn't cancel a call the extension has begun.
            cx.background_spawn(async move {
                calls.document_changed(handle, view_type).await.log_err();
            })
            .detach();
        });
    }

    fn buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        self.document.read(cx).buffer.clone()
    }

    pub(crate) fn view_type(&self, cx: &App) -> Arc<str> {
        self.document.read(cx).editor.view_type.clone()
    }
}

fn file_name(project_path: &ProjectPath) -> SharedString {
    project_path
        .path
        .file_name()
        .unwrap_or_default()
        .to_string()
        .into()
}

impl EventEmitter<CustomEditorEvent> for CustomEditor {}

impl Focusable for CustomEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.focus_handle(cx)
    }
}

impl Render for CustomEditor {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.view.clone())
    }
}

impl Item for CustomEditor {
    type Event = CustomEditorEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            CustomEditorEvent::UpdateTab => f(ItemEvent::UpdateTab),
        }
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        file_name(&self.document.read(cx).project_path)
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let document = self.document.read(cx);
        let path = self
            .project
            .read(cx)
            .absolute_path(&document.project_path, cx)?;
        Some(format!("{} ({})", path.display(), document.editor.title).into())
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let path = self.document.read(cx).project_path.path.as_std_path();
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        f(self.document.entity_id(), self.document.read(cx))
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.buffer(cx)
            .is_some_and(|buffer| buffer.read(cx).is_dirty())
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.buffer(cx)
            .is_some_and(|buffer| buffer.read(cx).has_conflict())
    }

    fn can_save(&self, cx: &App) -> bool {
        self.buffer(cx).is_some()
    }

    fn save(
        &mut self,
        _: SaveOptions,
        project: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        match self.buffer(cx) {
            Some(buffer) => project.update(cx, |project, cx| project.save_buffer(buffer, cx)),
            None => Task::ready(Ok(())),
        }
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(buffer) = self.buffer(cx) else {
            return Task::ready(Ok(()));
        };
        let reload = project.update(cx, |project, cx| {
            project.reload_buffers([buffer].into_iter().collect(), true, cx)
        });
        cx.background_spawn(async move {
            reload.await?;
            Ok(())
        })
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.view.update(cx, |view, cx| view.hide_embedded(cx));
    }
}

impl ProjectItem for CustomEditor {
    type Item = CustomEditorDocument;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        document: Entity<CustomEditorDocument>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(project, document, window, cx)
    }
}

/// How long restoring a custom editor's tab waits for its extension to load.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(3);

impl SerializableItem for CustomEditor {
    fn serialized_item_kind() -> &'static str {
        "CustomEditor"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = persistence::CustomEditorDb::global(cx);
        workspace::delete_unloaded_items(alive_items, workspace_id, "custom_editors", &db, cx)
    }

    fn deserialize(
        project: Entity<Project>,
        _: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = persistence::CustomEditorDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (path, extension, view_type) = db
                .get_custom_editor(item_id, workspace_id)?
                .context("no custom editor to restore")?;
            let (worktree, path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(PathBuf::from(path), false, cx)
                })
                .await?;
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path,
            };
            // Extensions load in the background while the workspace is restored.
            let find = |cx: &mut AsyncWindowContext| {
                cx.update(|_, cx| {
                    cx.try_global::<ExtensionUi>()?
                        .custom_editors
                        .iter()
                        .find(|editor| {
                            *editor.extension == *extension && *editor.view_type == *view_type
                        })
                        .cloned()
                })
                .ok()
                .flatten()
            };
            let started = cx.background_executor().now();
            let editor = loop {
                if let Some(editor) = find(cx) {
                    break editor;
                }
                anyhow::ensure!(
                    cx.background_executor().now() - started < RESTORE_TIMEOUT,
                    "the extension {extension} has no custom editor {view_type}"
                );
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            };
            let document = cx
                .update(|_, cx| CustomEditorDocument::open(&project, project_path, editor, cx))?
                .await?;
            cx.update(|window, cx| cx.new(|cx| Self::new(project, document, window, cx)))
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let document = self.document.read(cx);
        let path = self
            .project
            .read(cx)
            .absolute_path(&document.project_path, cx)?
            .to_string_lossy()
            .into_owned();
        let extension = document.editor.extension.to_string();
        let view_type = document.editor.view_type.to_string();
        let db = persistence::CustomEditorDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_custom_editor(item_id, workspace_id, path, extension, view_type)
                .await
        }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

pub(crate) mod persistence {
    use db::{query, sqlez::domain::Domain, sqlez_macros::sql};
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct CustomEditorDb(db::sqlez::thread_safe_connection::ThreadSafeConnection);

    impl Domain for CustomEditorDb {
        const NAME: &str = stringify!(CustomEditorDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE custom_editors (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,
                path TEXT NOT NULL,
                extension TEXT NOT NULL,
                view_type TEXT NOT NULL,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(CustomEditorDb, [WorkspaceDb]);

    impl CustomEditorDb {
        query! {
            pub async fn save_custom_editor(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                path: String,
                extension: String,
                view_type: String
            ) -> Result<()> {
                INSERT OR REPLACE INTO custom_editors(item_id, workspace_id, path, extension, view_type)
                VALUES (?, ?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_custom_editor(
                item_id: ItemId,
                workspace_id: WorkspaceId
            ) -> Result<Option<(String, String, String)>> {
                SELECT path, extension, view_type
                FROM custom_editors
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
