//! What extensions show through Cheetah's API: their commands in the command palette, web
//! views in tabs and docked panels, and custom editors for files.

mod custom_editors;
mod panels;
mod reopen_with;
mod walkthroughs;
mod window_api;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use browser::{BrowserView, BrowserViewEvent, WebviewOptions};
use collections::HashMap;
use command_palette_hooks::{CommandPaletteExtraCommands, ExtraCommand};
use extension::{
    Extension, ExtensionHostProxy, ExtensionManifest, ExtensionUiProxy, UiRequest, UiResponse,
    WebviewRequest,
};
use extension_host::ExtensionSettings;
use futures::{FutureExt as _, future::BoxFuture};
use gpui::{
    Action, App, AppContext as _, Entity, EntityId, Global, Task, TaskExt as _, WeakEntity,
};
use i18n::t;
use project::Project;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::Settings as _;
use ui::IconName;
use util::ResultExt as _;
use workspace::{MultiWorkspace, SaveIntent, Toast, Workspace, notifications::NotificationId};

/// Runs a command that an extension declares.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = extension_ui)]
#[serde(deny_unknown_fields)]
pub struct RunCommand {
    /// The extension's id.
    pub extension: String,
    /// The command's id in the extension's manifest.
    pub command: String,
    /// Arguments for the command, passed to it as JSON.
    #[serde(default)]
    pub args: Option<serde_json::Value>,
}

gpui::actions!(
    extension_ui,
    [
        /// Opens the active file in the text editor or in one of the extensions' custom
        /// editors that can open it.
        ReopenWith,
    ]
);

/// Shows a panel that an extension declares.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = extension_ui)]
#[serde(deny_unknown_fields)]
pub struct ShowPanel {
    /// The extension's id.
    pub extension: String,
    /// The panel's id in the extension's manifest.
    pub panel: String,
}

pub fn init(cx: &mut App) {
    ExtensionHostProxy::default_global(cx).register_ui_proxy(UiProxy);
    cx.set_global(ExtensionUi::default());
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        workspace.register_action(|_, action: &RunCommand, _, cx| {
            run_command(action.clone(), cx);
        });
        workspace.register_action(walkthroughs::open);
        workspace.register_action(|workspace, _: &ReopenWith, window, cx| {
            reopen_with::toggle(workspace, window, cx);
        });
        workspace.register_action(|workspace, action: &ShowPanel, window, cx| {
            let extension: Arc<str> = action.extension.as_str().into();
            if let Err(error) = panels::show_panel(workspace, &extension, &action.panel, window, cx)
            {
                show_error(format!("{error:#}"), cx);
            }
        });
        if let Some(window) = window {
            panels::add_panels(workspace, window, cx);
            let status_items = cx.new(window_api::ExtensionStatusItems::new);
            workspace.status_bar().update(cx, |status_bar, cx| {
                status_bar.add_right_item(status_items, window, cx)
            });
        }
    })
    .detach();
}

/// Lets files open in extensions' custom editors. Call it after every other crate that opens
/// files, since the last to register is asked first.
pub fn register_custom_editors(cx: &mut App) {
    workspace::register_project_item::<custom_editors::CustomEditor>(cx);
    workspace::register_serializable_item::<custom_editors::CustomEditor>(cx);
}

/// What the UI calls on an extension.
trait ExtensionCalls: Send + Sync {
    fn installed_dir(&self) -> Option<Arc<Path>>;
    fn run_command(&self, id: Arc<str>, args: String) -> BoxFuture<'static, Result<()>>;
    fn webview_message(
        &self,
        webview: u32,
        id: Arc<str>,
        message: String,
    ) -> BoxFuture<'static, Result<()>>;
    fn webview_closed(&self, webview: u32, id: Arc<str>) -> BoxFuture<'static, Result<()>>;
    fn custom_editor_opened(
        &self,
        webview: u32,
        view_type: Arc<str>,
    ) -> BoxFuture<'static, Result<()>>;
    fn document_changed(&self, webview: u32, view_type: Arc<str>)
    -> BoxFuture<'static, Result<()>>;
}

impl ExtensionCalls for Arc<dyn Extension> {
    fn installed_dir(&self) -> Option<Arc<Path>> {
        Extension::installed_dir(self.as_ref())
    }

    fn run_command(&self, id: Arc<str>, args: String) -> BoxFuture<'static, Result<()>> {
        let extension = self.clone();
        async move { Extension::run_command(extension.as_ref(), id, args).await }.boxed()
    }

    fn webview_message(
        &self,
        webview: u32,
        id: Arc<str>,
        message: String,
    ) -> BoxFuture<'static, Result<()>> {
        let extension = self.clone();
        async move { Extension::webview_message(extension.as_ref(), webview, id, message).await }
            .boxed()
    }

    fn webview_closed(&self, webview: u32, id: Arc<str>) -> BoxFuture<'static, Result<()>> {
        let extension = self.clone();
        async move { Extension::webview_closed(extension.as_ref(), webview, id).await }.boxed()
    }

    fn custom_editor_opened(
        &self,
        webview: u32,
        view_type: Arc<str>,
    ) -> BoxFuture<'static, Result<()>> {
        let extension = self.clone();
        async move { Extension::custom_editor_opened(extension.as_ref(), webview, view_type).await }
            .boxed()
    }

    fn document_changed(
        &self,
        webview: u32,
        view_type: Arc<str>,
    ) -> BoxFuture<'static, Result<()>> {
        let extension = self.clone();
        async move { Extension::document_changed(extension.as_ref(), webview, view_type).await }
            .boxed()
    }
}

struct LoadedExtension {
    manifest: Arc<ExtensionManifest>,
    calls: Arc<dyn ExtensionCalls>,
}

/// The origins an extension's pages may load from, besides its own files.
fn allowed_origins(extension_id: &str, cx: &App) -> Vec<String> {
    let Some(extension) = cx.global::<ExtensionUi>().extensions.get(extension_id) else {
        return Vec::new();
    };
    extension
        .manifest
        .webview_origins(&ExtensionSettings::get_global(cx).granted_capabilities)
}

/// The project folder the extension's web view pages may load files from, if they may.
fn webview_project_root(
    extension_id: &str,
    project: &Entity<Project>,
    cx: &App,
) -> Option<PathBuf> {
    let manifest = &cx
        .global::<ExtensionUi>()
        .extensions
        .get(extension_id)?
        .manifest;
    if !manifest.webview_project_files(&ExtensionSettings::get_global(cx).granted_capabilities) {
        return None;
    }
    let project = project.read(cx);
    // Only a local project's files are on this machine to serve.
    if !project.is_local() {
        return None;
    }
    let worktree = project.visible_worktrees(cx).next()?;
    Some(worktree.read(cx).abs_path().to_path_buf())
}

#[derive(Default)]
struct ExtensionUi {
    extensions: HashMap<Arc<str>, LoadedExtension>,
    panels: Vec<panels::PanelDeclaration>,
    custom_editors: Vec<Arc<custom_editors::CustomEditorDeclaration>>,
    webviews: HashMap<u32, OpenWebview>,
    next_webview: u32,
    /// By extension and the item's id.
    status_items: BTreeMap<(Arc<str>, String), window_api::ExtensionStatusItem>,
    /// Output channels, by extension and the channel's name.
    outputs: HashMap<(Arc<str>, String), Entity<language::Buffer>>,
    /// Counts the walkthrough steps ticked off or back, so that open pages notice.
    walkthrough_progress: usize,
}

impl Global for ExtensionUi {}

struct OpenWebview {
    extension: Arc<str>,
    id: String,
    view: WeakEntity<BrowserView>,
    kind: WebviewKind,
}

enum WebviewKind {
    Tab,
    Panel,
    Editor {
        /// The custom editor's item in its pane.
        item: EntityId,
        document: WeakEntity<custom_editors::CustomEditorDocument>,
    },
}

/// One of `extension_id`'s web views: extensions can't reach each other's.
fn owned_webview<'a>(extension_id: &str, handle: u32, cx: &'a App) -> Result<&'a OpenWebview> {
    cx.global::<ExtensionUi>()
        .webviews
        .get(&handle)
        .filter(|webview| *webview.extension == *extension_id)
        .with_context(|| format!("there is no open web view {handle}"))
}

fn document(
    extension_id: &str,
    handle: u32,
    cx: &App,
) -> Result<Entity<custom_editors::CustomEditorDocument>> {
    match &owned_webview(extension_id, handle, cx)?.kind {
        WebviewKind::Editor { document, .. } => {
            document.upgrade().context("the custom editor closed")
        }
        _ => anyhow::bail!("web view {handle} isn't a custom editor"),
    }
}

fn workspaces(cx: &App) -> Vec<Entity<Workspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .filter_map(|window| window.read(cx).ok())
        .flat_map(|multi_workspace| multi_workspace.workspaces().cloned().collect::<Vec<_>>())
        .collect()
}

/// Closes a web view's tab or drops it from its panel.
fn close_webview_handle(handle: u32, cx: &mut App) {
    let Some(webview) = cx.global::<ExtensionUi>().webviews.get(&handle) else {
        return;
    };
    match webview.kind {
        WebviewKind::Panel => panels::close_panel_view(handle, cx),
        WebviewKind::Editor { item, .. } => close_item(item, cx),
        WebviewKind::Tab => {
            if let Some(view) = webview.view.upgrade() {
                close_item(view.entity_id(), cx);
            }
        }
    }
}

fn palette_owner(extension_id: &str) -> String {
    format!("extension:{extension_id}")
}

fn run_command(action: RunCommand, cx: &mut gpui::Context<Workspace>) {
    let extension = cx
        .global::<ExtensionUi>()
        .extensions
        .get(action.extension.as_str())
        .map(|extension| (extension.manifest.name.clone(), extension.calls.clone()));
    let Some((name, extension)) = extension else {
        show_error(
            t!(
                "The extension {extension} isn't loaded.",
                extension = action.extension
            )
            .to_string(),
            cx,
        );
        return;
    };
    let args = action.args.unwrap_or(serde_json::Value::Null).to_string();
    cx.spawn(async move |workspace, cx| {
        let command = action.command.clone();
        match extension.run_command(action.command.into(), args).await {
            Ok(()) => {
                cx.update(|cx| walkthroughs::command_ran(&action.extension, &command, cx));
            }
            Err(error) => {
                workspace
                    .update(cx, |_, cx| show_error(format!("{name}: {error:#}"), cx))
                    .log_err();
            }
        }
    })
    .detach();
}

fn show_error(message: String, cx: &mut gpui::Context<Workspace>) {
    struct ExtensionCommandError;
    let workspace = cx.entity();
    workspace.update(cx, |workspace, cx| {
        workspace.show_toast(
            Toast::new(NotificationId::unique::<ExtensionCommandError>(), message).autohide(),
            cx,
        )
    });
}

/// The workspace the user is looking at, with its window.
fn active_workspace(cx: &App) -> Option<(gpui::WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    let window = cx
        .active_window()
        .and_then(|window| window.downcast::<MultiWorkspace>())
        .or_else(|| {
            cx.windows()
                .into_iter()
                .find_map(|window| window.downcast::<MultiWorkspace>())
        })?;
    let workspace = window.read(cx).ok()?.workspace().clone();
    Some((window, workspace))
}

fn open_view(extension_id: &str, handle: u32, cx: &App) -> Result<Entity<BrowserView>> {
    owned_webview(extension_id, handle, cx)?
        .view
        .upgrade()
        .with_context(|| format!("there is no open web view {handle}"))
}

/// Closes the item `item_id`, in whichever pane it is.
fn close_item(item_id: EntityId, cx: &mut App) {
    for window in cx.windows() {
        let Some(window) = window.downcast::<MultiWorkspace>() else {
            continue;
        };
        window
            .update(cx, |multi_workspace, window, cx| {
                let workspaces = multi_workspace.workspaces().cloned().collect::<Vec<_>>();
                for workspace in workspaces {
                    let panes = workspace.read(cx).panes().to_vec();
                    for pane in panes {
                        if pane.read(cx).items().any(|item| item.item_id() == item_id) {
                            pane.update(cx, |pane, cx| {
                                pane.close_item_by_id(item_id, SaveIntent::Skip, window, cx)
                            })
                            .detach_and_log_err(cx);
                        }
                    }
                }
            })
            .log_err();
    }
}

fn register(manifest: Arc<ExtensionManifest>, calls: Arc<dyn ExtensionCalls>, cx: &mut App) {
    let commands = manifest.commands.iter().map(|(id, command)| ExtraCommand {
        name: format!("{}: {}", manifest.name, command.title).into(),
        action: Box::new(RunCommand {
            extension: manifest.id.to_string(),
            command: id.to_string(),
            args: None,
        }),
    });
    let declarations = panels::declarations(&manifest);
    let commands = commands
        .chain(declarations.iter().map(|panel| {
            ExtraCommand {
                name: t!(
                    "{extension}: Show {panel}",
                    extension = manifest.name,
                    panel = panel.title
                )
                .to_string()
                .into(),
                action: Box::new(ShowPanel {
                    extension: manifest.id.to_string(),
                    panel: panel.id.to_string(),
                }),
            }
        }))
        .chain(manifest.walkthroughs.iter().map(|(id, walkthrough)| {
            ExtraCommand {
                name: t!(
                    "{extension}: Walkthrough: {title}",
                    extension = manifest.name,
                    title = walkthrough.title
                )
                .to_string()
                .into(),
                action: Box::new(walkthroughs::OpenWalkthrough {
                    extension: manifest.id.to_string(),
                    walkthrough: id.to_string(),
                }),
            }
        }))
        .collect();
    CommandPaletteExtraCommands::set(palette_owner(&manifest.id), commands, cx);
    let ui = cx.global_mut::<ExtensionUi>();
    ui.panels.retain(|panel| panel.extension != manifest.id);
    ui.panels.extend(declarations);
    ui.custom_editors
        .retain(|editor| editor.extension != manifest.id);
    ui.custom_editors
        .extend(custom_editors::declarations(&manifest));
    ui.extensions
        .insert(manifest.id.clone(), LoadedExtension { manifest, calls });
    update_welcome_links(cx);
}

fn update_welcome_links(cx: &mut App) {
    let links = walkthroughs::welcome_links(
        cx.global::<ExtensionUi>()
            .extensions
            .values()
            .map(|extension| &extension.manifest),
    );
    cx.set_global(workspace::welcome::WelcomeWalkthroughs(links));
}

struct UiProxy;

impl ExtensionUiProxy for UiProxy {
    fn ui_request(
        &self,
        extension_id: Arc<str>,
        request: UiRequest,
        cx: &mut App,
    ) -> Task<Result<UiResponse>> {
        window_api::handle(extension_id, request, cx)
    }

    fn register_extension_ui(&self, extension: Arc<dyn Extension>, cx: &mut App) {
        register(extension.manifest(), Arc::new(extension), cx);
    }

    fn unregister_extension_ui(&self, extension_id: Arc<str>, cx: &mut App) {
        CommandPaletteExtraCommands::remove(&palette_owner(&extension_id), cx);
        let ui = cx.global_mut::<ExtensionUi>();
        ui.extensions.remove(&extension_id);
        ui.status_items
            .retain(|(extension, _), _| *extension != extension_id);
        ui.outputs
            .retain(|(extension, _), _| *extension != extension_id);
        update_welcome_links(cx);
        let ui = cx.global_mut::<ExtensionUi>();
        // Panels drop their pages when their declarations go.
        ui.panels.retain(|panel| panel.extension != extension_id);
        ui.custom_editors
            .retain(|editor| editor.extension != extension_id);
        let items = ui
            .webviews
            .values()
            .filter(|webview| webview.extension == extension_id)
            .filter_map(|webview| match webview.kind {
                WebviewKind::Tab => Some(webview.view.upgrade()?.entity_id()),
                WebviewKind::Editor { item, .. } => Some(item),
                WebviewKind::Panel => None,
            })
            .collect::<Vec<_>>();
        for item in items {
            close_item(item, cx);
        }
    }

    fn open_webview(
        &self,
        extension_id: Arc<str>,
        request: WebviewRequest,
        cx: &mut App,
    ) -> Result<u32> {
        if request.panel {
            let (window, workspace) =
                active_workspace(cx).context("there is no window to show the panel in")?;
            return window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    panels::show_panel(workspace, &extension_id, &request.id, window, cx)
                })
            })?;
        }
        let ui = cx.global::<ExtensionUi>();
        let extension = ui
            .extensions
            .get(&extension_id)
            .map(|extension| extension.calls.clone())
            .context("the extension isn't loaded")?;
        let open = ui.webviews.iter().find_map(|(handle, webview)| {
            (webview.extension == extension_id
                && webview.id == request.id
                && matches!(webview.kind, WebviewKind::Tab))
            .then(|| Some((*handle, webview.view.upgrade()?)))
            .flatten()
        });
        let (window, workspace) =
            active_workspace(cx).context("there is no window to open the web view in")?;
        if let Some((handle, view)) = open {
            window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&view, true, true, window, cx);
                })
            })?;
            return Ok(handle);
        }

        let root = extension
            .installed_dir()
            .context("the extension has no folder")?
            .join("webview");
        let project_root = window.update(cx, |_, _, cx| {
            let project = workspace.read(cx).project().clone();
            webview_project_root(&extension_id, &project, cx)
        })?;
        let options = WebviewOptions {
            project_root,
            owner: extension_id.to_string(),
            root,
            entry: request.entry.unwrap_or_else(|| "index.html".into()),
            enable_scripts: request.enable_scripts,
            embedded_files: &[],
            allowed_origins: allowed_origins(&extension_id, cx),
            retain_when_hidden: request.retain_when_hidden,
        };
        let ui = cx.global_mut::<ExtensionUi>();
        ui.next_webview += 1;
        let handle = ui.next_webview;
        let title = request.title.into();
        let view = window.update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                let weak_workspace = workspace.weak_handle();
                let view = cx.new(|cx| {
                    BrowserView::webview(
                        options,
                        title,
                        IconName::Blocks,
                        None,
                        weak_workspace,
                        window,
                        cx,
                    )
                });
                workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
                view
            })
        })?;
        watch(handle, &extension, request.id.clone(), &view, cx);
        cx.global_mut::<ExtensionUi>().webviews.insert(
            handle,
            OpenWebview {
                extension: extension_id,
                id: request.id,
                view: view.downgrade(),
                kind: WebviewKind::Tab,
            },
        );
        Ok(handle)
    }

    fn post_webview_message(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        message: String,
        cx: &mut App,
    ) -> Result<()> {
        let message = serde_json::from_str(&message).context("the message isn't valid JSON")?;
        open_view(&extension_id, webview, cx)?.update(cx, |view, _| view.post_message(&message));
        Ok(())
    }

    fn set_webview_title(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        title: String,
        cx: &mut App,
    ) -> Result<()> {
        open_view(&extension_id, webview, cx)?
            .update(cx, |view, cx| view.set_webview_title(title.into(), cx));
        Ok(())
    }

    fn close_webview(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) {
        if owned_webview(&extension_id, webview, cx).is_ok() {
            close_webview_handle(webview, cx);
        }
    }

    fn document_path(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String> {
        let document = document(&extension_id, webview, cx)?;
        Ok(document
            .read(cx)
            .project_path
            .path
            .as_unix_str()
            .to_string())
    }

    fn document_text(&self, extension_id: Arc<str>, webview: u32, cx: &mut App) -> Result<String> {
        document(&extension_id, webview, cx)?.read(cx).text(cx)
    }

    fn edit_document(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        range: Option<std::ops::Range<usize>>,
        text: String,
        cx: &mut App,
    ) -> Result<()> {
        document(&extension_id, webview, cx)?
            .update(cx, |document, cx| document.edit(range, text, cx))
    }

    fn document_bytes(
        &self,
        extension_id: Arc<str>,
        webview: u32,
        cx: &mut App,
    ) -> Task<Result<Vec<u8>>> {
        match document(&extension_id, webview, cx) {
            Ok(document) => document.update(cx, |document, cx| document.bytes(cx)),
            Err(error) => Task::ready(Err(error)),
        }
    }
}

/// Passes a web view's messages to its extension, and tells it when the view closes. Calls into
/// the extension are queued, never made while it waits on Cheetah.
fn watch(
    handle: u32,
    extension: &Arc<dyn ExtensionCalls>,
    id: String,
    view: &Entity<BrowserView>,
    cx: &mut App,
) {
    let id: Arc<str> = id.into();
    cx.subscribe(view, {
        let extension = extension.clone();
        let id = id.clone();
        move |_, event, cx| {
            if let BrowserViewEvent::WebviewMessage(message) = event {
                let extension = extension.clone();
                let id = id.clone();
                let message = message.to_string();
                cx.background_spawn(
                    async move { extension.webview_message(handle, id, message).await },
                )
                .detach_and_log_err(cx);
            }
        }
    })
    .detach();
    let extension = extension.clone();
    cx.observe_release(view, move |_, cx| {
        if let Some(ui) = cx.try_global::<ExtensionUi>()
            && ui.webviews.contains_key(&handle)
        {
            cx.global_mut::<ExtensionUi>().webviews.remove(&handle);
        }
        let extension = extension.clone();
        let id = id.clone();
        cx.background_spawn(async move { extension.webview_closed(handle, id).await })
            .detach_and_log_err(cx);
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;
    use browser::{
        BrowserEngine, BrowserEngineProvider, BrowserEvent, EngineChannels, ScriptResult,
        ScriptWorld, WebviewBootstrap,
    };
    use futures::channel::{mpsc, oneshot};
    use gpui::{BorrowAppContext as _, Bounds, Pixels, TestAppContext, VisualTestContext, Window};
    use parking_lot::Mutex;
    use project::{FakeFs, Project};
    use util::{path, rel_path::rel_path};
    use workspace::{AppState, dock::Panel as _, item::Item as _};

    #[derive(Default)]
    struct Log {
        calls: Vec<String>,
        events: Option<mpsc::UnboundedSender<BrowserEvent>>,
    }

    type SharedLog = Arc<Mutex<Log>>;

    struct FakeEngine(SharedLog);

    impl BrowserEngine for FakeEngine {
        fn navigate(&mut self, url: &str) {
            self.0.lock().calls.push(format!("navigate {url}"));
        }
        fn go_back(&mut self) {}
        fn go_forward(&mut self) {}
        fn reload(&mut self) {}
        fn stop(&mut self) {}
        fn set_bounds(&mut self, _: Bounds<Pixels>, _: &mut Window) {}
        fn set_visible(&mut self, visible: bool) {
            self.0.lock().calls.push(format!("visible {visible}"));
        }
        fn focus(&mut self, _: &mut Window) {}
        fn evaluate(&mut self, script: &str, _: ScriptWorld) -> ScriptResult {
            self.0.lock().calls.push(format!("evaluate {script}"));
            let (done, result) = oneshot::channel();
            done.send(Ok(serde_json::Value::Null)).ok();
            result
        }
    }

    struct FakeProvider(SharedLog);

    impl BrowserEngineProvider for FakeProvider {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn create(
            &self,
            _: EngineChannels,
            _: &mut Window,
            _: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            anyhow::bail!("only web views")
        }

        fn create_webview(
            &self,
            channels: EngineChannels,
            options: &WebviewOptions,
            _: &WebviewBootstrap,
            _: &mut Window,
            _: &mut App,
        ) -> Result<Box<dyn BrowserEngine>> {
            let mut log = self.0.lock();
            log.calls.push(format!(
                "webview {} {} scripts={} origins={:?}",
                options.owner, options.entry, options.enable_scripts, options.allowed_origins
            ));
            log.events = Some(channels.events);
            Ok(Box::new(FakeEngine(self.0.clone())))
        }
    }

    struct FakeCalls(SharedLog);

    impl ExtensionCalls for FakeCalls {
        fn installed_dir(&self) -> Option<Arc<Path>> {
            Some(Path::new("/extensions/test").into())
        }

        fn run_command(&self, id: Arc<str>, args: String) -> BoxFuture<'static, Result<()>> {
            self.0.lock().calls.push(format!("run {id} {args}"));
            async { Ok(()) }.boxed()
        }

        fn webview_message(
            &self,
            webview: u32,
            id: Arc<str>,
            message: String,
        ) -> BoxFuture<'static, Result<()>> {
            self.0
                .lock()
                .calls
                .push(format!("message {webview} {id} {message}"));
            async { Ok(()) }.boxed()
        }

        fn webview_closed(&self, webview: u32, id: Arc<str>) -> BoxFuture<'static, Result<()>> {
            self.0.lock().calls.push(format!("closed {webview} {id}"));
            async { Ok(()) }.boxed()
        }

        fn custom_editor_opened(
            &self,
            webview: u32,
            view_type: Arc<str>,
        ) -> BoxFuture<'static, Result<()>> {
            self.0
                .lock()
                .calls
                .push(format!("opened {webview} {view_type}"));
            async { Ok(()) }.boxed()
        }

        fn document_changed(
            &self,
            webview: u32,
            view_type: Arc<str>,
        ) -> BoxFuture<'static, Result<()>> {
            self.0
                .lock()
                .calls
                .push(format!("changed {webview} {view_type}"));
            async { Ok(()) }.boxed()
        }
    }

    fn take(log: &SharedLog) -> Vec<String> {
        std::mem::take(&mut log.lock().calls)
    }

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (SharedLog, SharedLog, Entity<Workspace>, VisualTestContext) {
        let engine_log = SharedLog::default();
        let extension_log = SharedLog::default();
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            AppState::test(cx);
            editor::init(cx);
            browser::set_engine_provider(FakeProvider(engine_log.clone()), cx);
            browser::init(cx);
            init(cx);
            register_custom_editors(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            serde_json::json!({
                "notes": { "a.shout": "quiet words" },
                "b.txt": "plain text",
                "pic.bin": "\u{1}\u{2}\u{3}",
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/root").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        let cx = VisualTestContext::from_window(window.into(), cx);
        (engine_log, extension_log, workspace, cx)
    }

    #[gpui::test]
    async fn test_custom_editors(cx: &mut TestAppContext) {
        let (engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [custom_editors.shout]
            title = "Shouting Editor"
            file_patterns = ["*.shout"]
            entry = "shout.html"
            "#,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        let open = |path: &'static str, cx: &mut VisualTestContext| {
            let worktree_id = workspace.read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .worktrees(cx)
                    .next()
                    .unwrap()
                    .read(cx)
                    .id()
            });
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path(path)), None, true, window, cx)
            })
        };

        let item = open("notes/a.shout", cx).await.unwrap();
        let editor = item
            .downcast::<custom_editors::CustomEditor>()
            .expect("the file should open in the custom editor");
        cx.run_until_parked();
        assert_eq!(
            take(&engine_log),
            [
                "webview test shout.html scripts=true origins=[]",
                "navigate cheetah-webview://test/shout.html",
                "visible true",
            ]
        );
        assert_eq!(take(&extension_log), ["opened 1 shout"]);
        assert_eq!(cx.update(|_, cx| item.tab_content_text(0, cx)), "a.shout");

        let path = cx
            .cx
            .update(|cx| UiProxy.document_path("test".into(), 1, cx))
            .unwrap();
        assert_eq!(path, "notes/a.shout");
        let text = |cx: &mut VisualTestContext| {
            cx.cx
                .update(|cx| UiProxy.document_text("test".into(), 1, cx))
                .unwrap()
        };
        assert_eq!(text(cx), "quiet words");
        let error = cx
            .cx
            .update(|cx| UiProxy.document_text("other".into(), 1, cx))
            .unwrap_err();
        assert!(error.to_string().contains("no open web view"), "{error}");

        cx.cx
            .update(|cx| UiProxy.edit_document("test".into(), 1, Some(0..5), "LOUD".into(), cx))
            .unwrap();
        assert_eq!(text(cx), "LOUD words");
        assert!(editor.read_with(cx, |editor, cx| editor.is_dirty(cx)));
        let error = cx
            .cx
            .update(|cx| UiProxy.edit_document("test".into(), 1, Some(4..99), "".into(), cx))
            .unwrap_err();
        assert!(
            error.to_string().contains("isn't within the text"),
            "{error}"
        );
        cx.cx
            .update(|cx| UiProxy.edit_document("test".into(), 1, None, "é".into(), cx))
            .unwrap();
        let error = cx
            .cx
            .update(|cx| UiProxy.edit_document("test".into(), 1, Some(1..2), "".into(), cx))
            .unwrap_err();
        assert!(
            error.to_string().contains("character boundaries"),
            "{error}"
        );

        // Changes in quick succession reach the extension once.
        assert_eq!(take(&extension_log), Vec::<String>::new());
        cx.executor().advance_clock(custom_editors::CHANGE_DELAY);
        cx.run_until_parked();
        assert_eq!(take(&extension_log), ["changed 1 shout"]);

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(workspace::SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        assert!(!editor.read_with(cx, |editor, cx| editor.is_dirty(cx)));
        let fs = workspace.read_with(cx, |workspace, _| workspace.app_state().fs.clone());
        assert_eq!(
            fs.load(path!("/root/notes/a.shout").as_ref())
                .await
                .unwrap(),
            "é"
        );

        // Opening the file again shows the same tab.
        let again = open("notes/a.shout", cx).await.unwrap();
        assert_eq!(again.item_id(), item.item_id());
        let text_item = open("b.txt", cx).await.unwrap();
        assert!(text_item.downcast::<editor::Editor>().is_some());

        cx.cx
            .update(|cx| UiProxy.unregister_extension_ui("test".into(), cx));
        drop((item, again, editor));
        cx.run_until_parked();
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert_eq!(take(&extension_log), ["closed 1 shout"]);
        let text_item = open("notes/a.shout", cx).await.unwrap();
        assert!(text_item.downcast::<editor::Editor>().is_some());
    }

    #[gpui::test]
    async fn test_reopen_with_and_associations(cx: &mut TestAppContext) {
        let (_engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [custom_editors.shout]
            title = "Shouting Editor"
            file_patterns = ["*.shout"]

            [custom_editors.upper]
            title = "Upper Case"
            file_patterns = ["*.txt"]
            priority = "option"

            [custom_editors.hex]
            title = "Hex"
            file_patterns = ["*.bin"]
            priority = "option"
            binary = true
            "#,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        let worktree_id = workspace.read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .id()
        });
        let open = |path: &'static str, cx: &mut VisualTestContext| {
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path(path)), None, true, window, cx)
            })
        };
        let associate = |associations: &[(&str, &str)], cx: &mut VisualTestContext| {
            let associations = associations
                .iter()
                .map(|(pattern, view_type)| (pattern.to_string(), view_type.to_string()))
                .collect();
            cx.update(|_, cx| {
                cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.extension.custom_editor_associations = associations;
                    })
                })
            });
        };
        let find = |path: &'static str, cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_pane()
                    .read(cx)
                    .items()
                    .filter(|item| {
                        item.project_path(cx).is_some_and(|project_path| {
                            project_path.path.as_ref() == rel_path(path)
                        })
                    })
                    .map(|item| item.boxed_clone())
                    .collect::<Vec<_>>()
            })
        };

        // A `default` association opens the text editor; one naming an `option` editor opens
        // that editor; the longest matching glob wins.
        associate(&[("*.shout", "default")], cx);
        let item = open("notes/a.shout", cx).await.unwrap();
        assert!(item.downcast::<editor::Editor>().is_some());
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        pane.update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(item.item_id(), workspace::SaveIntent::Skip, window, cx)
        })
        .await
        .unwrap();
        associate(&[("*.txt", "default"), ("b.txt", "upper")], cx);
        let item = open("b.txt", cx).await.unwrap();
        let custom = item
            .downcast::<custom_editors::CustomEditor>()
            .expect("the association should pick the custom editor");
        assert_eq!(
            cx.update(|_, cx| custom.read(cx).view_type(cx)),
            "upper".into()
        );

        // Reopening in the text editor replaces the tab.
        workspace
            .update_in(cx, |workspace, window, cx| {
                reopen_with::reopen(
                    workspace,
                    pane.clone(),
                    (worktree_id, rel_path("b.txt")).into(),
                    reopen_with::Choice::Text,
                    item.item_id(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let items = find("b.txt", cx);
        assert_eq!(items.len(), 1);
        assert!(items[0].downcast::<editor::Editor>().is_some());

        // A binary editor reads the file's bytes.
        let bin = open("pic.bin", cx).await.unwrap();
        assert!(bin.downcast::<editor::Editor>().is_some());
        let hex = cx.update(|_, cx| {
            custom_editors::editors_for(rel_path("pic.bin"), cx)
                .into_iter()
                .find(|editor| &*editor.view_type == "hex")
                .unwrap()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                reopen_with::reopen(
                    workspace,
                    pane.clone(),
                    (worktree_id, rel_path("pic.bin")).into(),
                    reopen_with::Choice::Custom(hex),
                    bin.item_id(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        let items = find("pic.bin", cx);
        assert_eq!(items.len(), 1);
        assert!(
            items[0]
                .downcast::<custom_editors::CustomEditor>()
                .is_some()
        );
        let handle = cx.update(|_, cx| {
            cx.global::<ExtensionUi>()
                .webviews
                .iter()
                .find(|(_, webview)| webview.id == "hex")
                .map(|(handle, _)| *handle)
                .unwrap()
        });
        let bytes = cx
            .cx
            .update(|cx| UiProxy.document_bytes("test".into(), handle, cx))
            .await
            .unwrap();
        assert_eq!(bytes, [1, 2, 3]);
        let error = cx
            .cx
            .update(|cx| UiProxy.document_text("test".into(), handle, cx))
            .unwrap_err();
        assert!(error.to_string().contains("binary"), "{error}");
    }

    #[gpui::test]
    async fn test_custom_editors_are_restored(cx: &mut TestAppContext) {
        let (_engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let item_id: workspace::ItemId = 5;
        let (workspace_db, editor_db) = cx.update(|_, cx| {
            (
                workspace::WorkspaceDb::global(cx),
                custom_editors::persistence::CustomEditorDb::global(cx),
            )
        });
        let workspace_id = workspace_db.next_id().await.unwrap();
        editor_db
            .save_custom_editor(
                item_id,
                workspace_id,
                path!("/root/notes/a.shout").into(),
                "test".into(),
                "shout".into(),
            )
            .await
            .unwrap();

        // The extension loads after the workspace starts restoring its tabs.
        let restored = workspace.update_in(cx, |workspace, window, cx| {
            <custom_editors::CustomEditor as workspace::SerializableItem>::deserialize(
                workspace.project().clone(),
                workspace.weak_handle(),
                workspace_id,
                item_id,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [custom_editors.shout]
            title = "Shouting Editor"
            file_patterns = ["*.shout"]
            "#,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        let restored = restored.await.unwrap();
        assert_eq!(
            cx.update(|_, cx| restored.read(cx).view_type(cx)),
            "shout".into()
        );
        assert_eq!(
            cx.update(|_, cx| restored.read(cx).tab_content_text(0, cx)),
            "a.shout"
        );

        // A tab whose editor never loads isn't restored.
        editor_db
            .save_custom_editor(
                item_id + 1,
                workspace_id,
                path!("/root/notes/a.shout").into(),
                "gone".into(),
                "shout".into(),
            )
            .await
            .unwrap();
        let missing = workspace.update_in(cx, |workspace, window, cx| {
            <custom_editors::CustomEditor as workspace::SerializableItem>::deserialize(
                workspace.project().clone(),
                workspace.weak_handle(),
                workspace_id,
                item_id + 1,
                window,
                cx,
            )
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(4));
        assert!(missing.await.is_err());
    }

    #[gpui::test]
    async fn test_webview_panels(cx: &mut TestAppContext) {
        let (engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [webview_panels.notes]
            title = "Notes"
            dock = "left"
            entry = "notes.html"
            icon = "file_text"

            [[capabilities]]
            kind = "webview:network"
            host = "cdn.example.com"
            "#,
        )
        .unwrap();
        let panel_enabled = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .panel::<panels::ExtensionPanel<panels::Left>>(cx)
                    .is_some_and(|panel| panel.read(cx).enabled(cx))
            })
        };
        assert!(!panel_enabled(cx));
        cx.update(|_, cx| {
            register(
                Arc::new(manifest.clone()),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        assert!(panel_enabled(cx));
        let commands = cx.update(|_, cx| CommandPaletteExtraCommands::commands(cx));
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].0.as_ref(), "Test: Show Notes");

        let handle = cx
            .cx
            .update(|cx| {
                UiProxy.open_webview(
                    "test".into(),
                    WebviewRequest {
                        id: "notes".into(),
                        title: String::new(),
                        panel: true,
                        entry: None,
                        enable_scripts: true,
                        retain_when_hidden: true,
                    },
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            take(&engine_log),
            [
                r#"webview test notes.html scripts=true origins=["https://cdn.example.com"]"#,
                "navigate cheetah-webview://test/notes.html",
                "visible true",
            ]
        );
        assert!(workspace.read_with(cx, |workspace, cx| workspace.left_dock().read(cx).is_open()));

        let events = engine_log.lock().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::WebviewMessage(serde_json::json!({ "n": 1 })))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            take(&extension_log),
            [format!(r#"message {handle} notes {{"n":1}}"#)]
        );

        take(&engine_log);
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<panels::ExtensionPanel<panels::Left>>(window, cx)
        });
        assert_eq!(take(&engine_log), ["visible false"]);

        cx.cx
            .update(|cx| UiProxy.close_webview("test".into(), handle, cx));
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert_eq!(take(&extension_log), [format!("closed {handle} notes")]);

        cx.cx
            .update(|cx| UiProxy.unregister_extension_ui("test".into(), cx));
        cx.run_until_parked();
        assert!(!panel_enabled(cx));
    }

    #[gpui::test]
    async fn test_commands_and_webview_tabs(cx: &mut TestAppContext) {
        let (engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;

        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [commands.hello]
            title = "Say Hello"
            "#,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest.clone()),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        let commands = cx.update(|_, cx| CommandPaletteExtraCommands::commands(cx));
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].0.as_ref(), "Test: Say Hello");
        assert_eq!(commands[0].1.name(), "extension_ui::RunCommand");

        cx.dispatch_action(RunCommand {
            extension: "test".into(),
            command: "hello".into(),
            args: Some(serde_json::json!({ "who": "Ada" })),
        });
        cx.run_until_parked();
        assert_eq!(take(&extension_log), [r#"run hello {"who":"Ada"}"#]);

        let request = WebviewRequest {
            id: "greeting".into(),
            title: "Greeting".into(),
            panel: false,
            entry: None,
            enable_scripts: true,
            retain_when_hidden: true,
        };
        let handle = cx
            .cx
            .update(|cx| UiProxy.open_webview("test".into(), request.clone(), cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            take(&engine_log),
            [
                "webview test index.html scripts=true origins=[]",
                "navigate cheetah-webview://test/index.html",
                "visible true",
            ]
        );
        let view = workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_item_as::<BrowserView>(cx)
            })
            .unwrap();

        // The same id shows the open tab.
        let again = cx
            .cx
            .update(|cx| UiProxy.open_webview("test".into(), request, cx))
            .unwrap();
        assert_eq!(again, handle);
        assert!(take(&engine_log).is_empty());

        cx.cx
            .update(|cx| {
                UiProxy.post_webview_message("test".into(), handle, r#"{"a":1}"#.into(), cx)
            })
            .unwrap();
        assert!(take(&engine_log).is_empty());
        let events = engine_log.lock().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::LoadingChanged(false))
            .unwrap();
        cx.run_until_parked();
        assert!(
            take(&engine_log)
                .iter()
                .any(|call| call.starts_with("evaluate") && call.contains(r#"{"a":1}"#))
        );
        cx.cx
            .update(|cx| UiProxy.set_webview_title("test".into(), handle, "Hi".into(), cx))
            .unwrap();
        assert!(
            cx.cx
                .update(|cx| {
                    UiProxy.post_webview_message("test".into(), handle + 1, "1".into(), cx)
                })
                .is_err()
        );

        let events = engine_log.lock().events.clone().unwrap();
        events
            .unbounded_send(BrowserEvent::WebviewMessage(serde_json::json!("hi")))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(take(&extension_log), [r#"message 1 greeting "hi""#]);

        cx.cx
            .update(|cx| UiProxy.close_webview("test".into(), handle, cx));
        cx.run_until_parked();
        drop(view);
        // Release listeners run when effects are next flushed.
        cx.update(|_, _| {});
        cx.run_until_parked();
        assert_eq!(take(&extension_log), ["closed 1 greeting"]);
        assert!(
            workspace
                .read_with(cx, |workspace, cx| workspace
                    .active_item_as::<BrowserView>(cx))
                .is_none()
        );

        cx.cx
            .update(|cx| UiProxy.unregister_extension_ui("test".into(), cx));
        assert!(
            cx.update(|_, cx| CommandPaletteExtraCommands::commands(cx))
                .is_empty()
        );
    }

    #[gpui::test]
    async fn test_window_editor_and_workspace_api(cx: &mut TestAppContext) {
        let (_engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let manifest: ExtensionManifest = toml::from_str(
            r#"
            id = "test"
            name = "Test"
            version = "0.1.0"
            schema_version = 1

            [commands.choose]
            title = "Choose"

            [[capabilities]]
            kind = "editor:access"

            [[capabilities]]
            kind = "project:read"
            "#,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        let request = |request: UiRequest, cx: &mut VisualTestContext| {
            cx.cx
                .update(|cx| UiProxy.ui_request("test".into(), request, cx))
        };

        // Nothing is read without the user's grant.
        let error = request(UiRequest::ProjectFolders, cx).await.unwrap_err();
        assert!(error.to_string().contains("project:read"), "{error}");
        cx.update(|_, cx| {
            cx.update_global::<settings::SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |content| {
                    content.extension.granted_extension_capabilities = Some(vec![
                        settings::ExtensionCapabilityContent::EditorAccess,
                        settings::ExtensionCapabilityContent::ProjectRead,
                    ]);
                });
            });
        });

        let worktree_id = workspace.read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .id()
        });
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path(
                    (worktree_id, rel_path("notes/a.shout")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        request(
            UiRequest::SetStatusItem {
                id: "pick".into(),
                text: "Pick".into(),
                tooltip: None,
                command: Some("choose".into()),
            },
            cx,
        )
        .await
        .unwrap();
        assert_eq!(
            cx.update(|_, cx| cx.global::<ExtensionUi>().status_items.len()),
            1
        );

        let choice = request(
            UiRequest::QuickPick {
                items: vec!["one".into(), "two".into()],
                placeholder: "Which".into(),
            },
            cx,
        );
        cx.run_until_parked();
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        assert_eq!(choice.await.unwrap(), UiResponse::Choice(Some(1)));

        request(
            UiRequest::Insert {
                text: "two ".into(),
            },
            cx,
        )
        .await
        .unwrap();
        let text = request(UiRequest::EditorText, cx).await.unwrap();
        assert_eq!(text, UiResponse::Text(Some("two quiet words".into())));
        assert_eq!(
            request(UiRequest::ActivePath, cx).await.unwrap(),
            UiResponse::Text(Some("notes/a.shout".into()))
        );
        assert_eq!(
            request(
                UiRequest::ReadProjectFile {
                    path: "notes/a.shout".into()
                },
                cx
            )
            .await
            .unwrap(),
            UiResponse::Text(Some("quiet words".into()))
        );
        let error = request(
            UiRequest::ReadProjectFile {
                path: "../secret".into(),
            },
            cx,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("inside the project"), "{error}");

        let dismissed = request(
            UiRequest::InputBox {
                prompt: "Name".into(),
                value: "a".into(),
            },
            cx,
        );
        cx.run_until_parked();
        cx.dispatch_action(menu::Cancel);
        assert_eq!(dismissed.await.unwrap(), UiResponse::Text(None));

        request(
            UiRequest::Message {
                level: extension::MessageLevel::Information,
                message: "done".into(),
                actions: Vec::new(),
            },
            cx,
        )
        .await
        .unwrap();

        for text in ["one\n", "two\n"] {
            request(
                UiRequest::AppendOutput {
                    channel: "Log".into(),
                    text: text.into(),
                },
                cx,
            )
            .await
            .unwrap();
        }
        for _ in 0..2 {
            request(
                UiRequest::ShowOutput {
                    channel: "Log".into(),
                },
                cx,
            )
            .await
            .unwrap();
        }
        workspace.read_with(cx, |workspace, cx| {
            let shown = workspace
                .items_of_type::<editor::Editor>(cx)
                .filter(|editor| editor.read(cx).text(cx) == "one\ntwo\n")
                .count();
            assert_eq!(shown, 1);
        });

        cx.update(|_, cx| UiProxy.unregister_extension_ui("test".into(), cx));
        assert_eq!(
            cx.update(|_, cx| cx.global::<ExtensionUi>().status_items.len()),
            0
        );
    }

    #[gpui::test]
    async fn test_walkthrough_steps_are_ticked_off(cx: &mut TestAppContext) {
        let (_engine_log, extension_log, workspace, mut cx) = setup(cx).await;
        let cx = &mut cx;
        let manifest: ExtensionManifest = toml::from_str(
            r##"
            id = "tour"
            name = "Tour"
            version = "0.1.0"
            schema_version = 1

            [commands.start]
            title = "Start"

            [walkthroughs.intro]
            title = "Getting started"

            [[walkthroughs.intro.steps]]
            title = "Start it"
            description = "Run **Start**."
            done_when = { command = "start" }

            [[walkthroughs.intro.steps]]
            title = "Read about it"
            "##,
        )
        .unwrap();
        cx.update(|_, cx| {
            register(
                Arc::new(manifest),
                Arc::new(FakeCalls(extension_log.clone())),
                cx,
            )
        });
        cx.update(|_, cx| {
            let links = &cx.global::<workspace::welcome::WelcomeWalkthroughs>().0;
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].0, "Tour: Getting started");
        });

        workspace.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                Box::new(walkthroughs::OpenWalkthrough {
                    extension: "tour".into(),
                    walkthrough: "intro".into(),
                }),
                cx,
            );
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let item = workspace.active_item(cx).expect("the walkthrough opens");
            assert_eq!(item.tab_content_text(0, cx), "Tour: Getting started");
        });
        let done = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| walkthroughs::done_steps("tour", "intro", cx))
        };
        assert!(done(cx).is_empty());

        workspace.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                Box::new(RunCommand {
                    extension: "tour".into(),
                    command: "start".into(),
                    args: None,
                }),
                cx,
            );
        });
        cx.run_until_parked();
        assert_eq!(done(cx).into_iter().collect::<Vec<_>>(), [0]);
    }
}
