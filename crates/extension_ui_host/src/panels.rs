//! Docked panels that show pages from extensions' `webview` folders, as their manifests'
//! `webview_panels` declare. The dock keys panels by type, so there is one panel type per
//! side, which shows every extension panel declared for that side, with a switcher when there
//! are several.

use std::{marker::PhantomData, str::FromStr as _, sync::Arc};

use browser::{BrowserView, WebviewOptions};
use collections::HashMap;
use extension::{ExtensionManifest, WebviewPanelDock};
use gpui::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, ParentElement as _, Render, SharedString, Styled as _, Subscription, WeakEntity,
    Window, actions, div, px,
};
use i18n::{n, t};
use project::Project;
use ui::{Button, ButtonStyle, Color, IconName, Label, LabelSize, prelude::*};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::{ExtensionUi, OpenWebview, watch};

actions!(
    extension_ui,
    [
        /// Shows or hides the extension panels in the left dock.
        ToggleLeftPanel,
        /// Shows or hides the extension panels in the right dock.
        ToggleRightPanel,
        /// Shows or hides the extension panels in the bottom dock.
        ToggleBottomPanel,
    ]
);

/// A panel that an extension's manifest declares.
#[derive(Clone)]
pub(crate) struct PanelDeclaration {
    pub extension: Arc<str>,
    pub id: Arc<str>,
    pub title: SharedString,
    pub icon: IconName,
    pub dock: WebviewPanelDock,
    pub entry: String,
    pub enable_scripts: bool,
}

pub(crate) fn declarations(manifest: &ExtensionManifest) -> Vec<PanelDeclaration> {
    manifest
        .webview_panels
        .iter()
        .map(|(id, panel)| PanelDeclaration {
            extension: manifest.id.clone(),
            id: id.clone(),
            title: panel.title.clone().into(),
            icon: panel
                .icon
                .as_deref()
                .and_then(|icon| IconName::from_str(icon).ok())
                .unwrap_or(IconName::Blocks),
            dock: panel.dock,
            entry: panel.entry.clone().unwrap_or_else(|| "index.html".into()),
            enable_scripts: panel.enable_scripts,
        })
        .collect()
}

pub(crate) trait Side: 'static {
    const NAME: &'static str;
    const KEY: &'static str;
    const DOCK: WebviewPanelDock;
    const POSITION: DockPosition;
    fn toggle_action() -> Box<dyn Action>;
}

pub(crate) struct Left;
pub(crate) struct Right;
pub(crate) struct Bottom;

impl Side for Left {
    const NAME: &'static str = "Extension Panel Left";
    const KEY: &'static str = "ExtensionPanelLeft";
    const DOCK: WebviewPanelDock = WebviewPanelDock::Left;
    const POSITION: DockPosition = DockPosition::Left;
    fn toggle_action() -> Box<dyn Action> {
        Box::new(ToggleLeftPanel)
    }
}

impl Side for Right {
    const NAME: &'static str = "Extension Panel Right";
    const KEY: &'static str = "ExtensionPanelRight";
    const DOCK: WebviewPanelDock = WebviewPanelDock::Right;
    const POSITION: DockPosition = DockPosition::Right;
    fn toggle_action() -> Box<dyn Action> {
        Box::new(ToggleRightPanel)
    }
}

impl Side for Bottom {
    const NAME: &'static str = "Extension Panel Bottom";
    const KEY: &'static str = "ExtensionPanelBottom";
    const DOCK: WebviewPanelDock = WebviewPanelDock::Bottom;
    const POSITION: DockPosition = DockPosition::Bottom;
    fn toggle_action() -> Box<dyn Action> {
        Box::new(ToggleBottomPanel)
    }
}

type PanelKey = (Arc<str>, Arc<str>);

pub(crate) struct ExtensionPanel<S: Side> {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    selected: Option<PanelKey>,
    views: HashMap<PanelKey, (u32, Entity<BrowserView>)>,
    _registry: Subscription,
    _side: PhantomData<S>,
}

pub(crate) fn add_panels(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let weak_workspace = workspace.weak_handle();
    let project = workspace.project().clone();
    workspace.add_panel(
        cx.new(|cx| ExtensionPanel::<Left>::new(weak_workspace.clone(), project.clone(), cx)),
        window,
        cx,
    );
    workspace.add_panel(
        cx.new(|cx| ExtensionPanel::<Right>::new(weak_workspace.clone(), project.clone(), cx)),
        window,
        cx,
    );
    workspace.add_panel(
        cx.new(|cx| ExtensionPanel::<Bottom>::new(weak_workspace, project, cx)),
        window,
        cx,
    );
    workspace.register_action(|workspace, _: &ToggleLeftPanel, window, cx| {
        workspace.toggle_panel_focus::<ExtensionPanel<Left>>(window, cx);
    });
    workspace.register_action(|workspace, _: &ToggleRightPanel, window, cx| {
        workspace.toggle_panel_focus::<ExtensionPanel<Right>>(window, cx);
    });
    workspace.register_action(|workspace, _: &ToggleBottomPanel, window, cx| {
        workspace.toggle_panel_focus::<ExtensionPanel<Bottom>>(window, cx);
    });
}

/// Shows the declared panel `id` of `extension` in `workspace`, and returns the handle of its
/// web view.
pub(crate) fn show_panel(
    workspace: &mut Workspace,
    extension: &Arc<str>,
    id: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> anyhow::Result<u32> {
    let declaration = cx
        .global::<ExtensionUi>()
        .panels
        .iter()
        .find(|panel| panel.extension == *extension && panel.id.as_ref() == id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the extension declares no panel {id}"))?;
    let key = (declaration.extension, declaration.id);
    match declaration.dock {
        WebviewPanelDock::Left => show::<Left>(workspace, key, window, cx),
        WebviewPanelDock::Right => show::<Right>(workspace, key, window, cx),
        WebviewPanelDock::Bottom => show::<Bottom>(workspace, key, window, cx),
    }
}

fn show<S: Side>(
    workspace: &mut Workspace,
    key: PanelKey,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> anyhow::Result<u32> {
    let panel = workspace
        .panel::<ExtensionPanel<S>>(cx)
        .ok_or_else(|| anyhow::anyhow!("the workspace has no extension panels"))?;
    workspace.open_panel::<ExtensionPanel<S>>(window, cx);
    panel.update(cx, |panel, cx| {
        panel.select(key, cx);
        panel
            .view(window, cx)
            .map(|(handle, _)| handle)
            .ok_or_else(|| anyhow::anyhow!("the panel's page couldn't open"))
    })
}

/// Drops the web view `handle` from whichever panel shows it.
pub(crate) fn close_panel_view(handle: u32, cx: &mut App) {
    for workspace in crate::workspaces(cx) {
        workspace.update(cx, |workspace, cx| {
            drop_view::<Left>(workspace, handle, cx);
            drop_view::<Right>(workspace, handle, cx);
            drop_view::<Bottom>(workspace, handle, cx);
        });
    }
}

fn drop_view<S: Side>(workspace: &Workspace, handle: u32, cx: &mut App) {
    if let Some(panel) = workspace.panel::<ExtensionPanel<S>>(cx) {
        panel.update(cx, |panel, cx| {
            let before = panel.views.len();
            panel.views.retain(|_, (open, _)| *open != handle);
            if panel.views.len() != before {
                cx.notify();
            }
        });
    }
}

impl<S: Side> ExtensionPanel<S> {
    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let registry = cx.observe_global::<ExtensionUi>(|panel: &mut Self, cx| {
            // Close the pages of panels that are no longer declared, such as an unloaded
            // extension's.
            let declared = panel.declarations(cx);
            let before = panel.views.len();
            panel.views.retain(|(extension, id), _| {
                declared
                    .iter()
                    .any(|panel| panel.extension == *extension && panel.id == *id)
            });
            if panel.views.len() != before || declared.is_empty() {
                cx.notify();
            }
            if declared.is_empty() {
                cx.emit(PanelEvent::Close);
            }
        });
        Self {
            project,
            workspace,
            focus_handle: cx.focus_handle(),
            selected: None,
            views: HashMap::default(),
            _registry: registry,
            _side: PhantomData,
        }
    }

    fn declarations(&self, cx: &App) -> Vec<PanelDeclaration> {
        cx.try_global::<ExtensionUi>()
            .map(|ui| {
                ui.panels
                    .iter()
                    .filter(|panel| panel.dock == S::DOCK)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn select(&mut self, key: PanelKey, cx: &mut Context<Self>) {
        if let Some(active) = self.active_declaration(cx)
            && (active.extension != key.0 || active.id != key.1)
        {
            self.hide_active(cx);
        }
        self.selected = Some(key);
        cx.notify();
    }

    /// Hides the active panel's page, which its native view would otherwise keep showing.
    fn hide_active(&self, cx: &mut Context<Self>) {
        let Some(active) = self.active_declaration(cx) else {
            return;
        };
        if let Some((_, view)) = self.views.get(&(active.extension, active.id)) {
            view.update(cx, |view, cx| view.hide_embedded(cx));
        }
    }

    fn active_declaration(&self, cx: &App) -> Option<PanelDeclaration> {
        let declarations = self.declarations(cx);
        let selected = self.selected.as_ref().and_then(|(extension, id)| {
            declarations
                .iter()
                .find(|panel| panel.extension == *extension && panel.id == *id)
        });
        selected.or(declarations.first()).cloned()
    }

    /// The active panel's web view, opened if it isn't yet.
    fn view(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(u32, Entity<BrowserView>)> {
        let declaration = self.active_declaration(cx)?;
        let key = (declaration.extension.clone(), declaration.id.clone());
        if let Some(open) = self.views.get(&key) {
            return Some(open.clone());
        }
        let ui = cx.global::<ExtensionUi>();
        let extension = ui.extensions.get(&declaration.extension)?.calls.clone();
        let root = extension.installed_dir()?.join("webview");
        let options = WebviewOptions {
            project_root: crate::webview_project_root(&declaration.extension, &self.project, cx),
            owner: declaration.extension.to_string(),
            root,
            entry: declaration.entry.clone(),
            enable_scripts: declaration.enable_scripts,
            embedded_files: &[],
            allowed_origins: crate::allowed_origins(&declaration.extension, cx),
            retain_when_hidden: true,
        };
        let ui = cx.global_mut::<ExtensionUi>();
        ui.next_webview += 1;
        let handle = ui.next_webview;
        let workspace = self.workspace.clone();
        let view = cx.new(|cx| {
            BrowserView::webview(
                options,
                declaration.title.clone(),
                declaration.icon,
                None,
                workspace,
                window,
                cx,
            )
        });
        watch(handle, &extension, declaration.id.to_string(), &view, cx);
        cx.global_mut::<ExtensionUi>().webviews.insert(
            handle,
            OpenWebview {
                extension: declaration.extension.clone(),
                id: declaration.id.to_string(),
                view: view.downgrade(),
                kind: crate::WebviewKind::Panel,
            },
        );
        self.views.insert(key, (handle, view.clone()));
        Some((handle, view))
    }
}

impl<S: Side> EventEmitter<PanelEvent> for ExtensionPanel<S> {}

impl<S: Side> Focusable for ExtensionPanel<S> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let active = self.active_declaration(cx);
        active
            .and_then(|panel| self.views.get(&(panel.extension, panel.id)))
            .map(|(_, view)| view.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }
}

impl<S: Side> Render for ExtensionPanel<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let declarations = self.declarations(cx);
        let active = self.active_declaration(cx);
        let view = self.view(window, cx);
        let switcher = (declarations.len() > 1).then(|| {
            h_flex()
                .gap_1()
                .p_1()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .children(declarations.iter().enumerate().map(|(index, panel)| {
                    let selected = active.as_ref().is_some_and(|active| {
                        active.extension == panel.extension && active.id == panel.id
                    });
                    let key = (panel.extension.clone(), panel.id.clone());
                    Button::new(("extension-panel", index), panel.title.clone())
                        .style(ButtonStyle::Subtle)
                        .toggle_state(selected)
                        .on_click(cx.listener(move |panel, _, _, cx| {
                            panel.select(key.clone(), cx);
                        }))
                }))
        });
        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .children(switcher)
            .child(match view {
                Some((_, view)) => div().flex_1().size_full().child(view).into_any_element(),
                None => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new(t!("This panel's page couldn't open."))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            })
    }
}

impl<S: Side> Panel for ExtensionPanel<S> {
    fn persistent_name() -> &'static str {
        S::NAME
    }

    fn panel_key() -> &'static str {
        S::KEY
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        S::POSITION
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == S::POSITION
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if !active {
            self.hide_active(cx);
        }
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(360.)
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        self.active_declaration(cx).map(|panel| panel.icon)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(n!("Extension Panels"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        S::toggle_action()
    }

    fn activation_priority(&self) -> u32 {
        20
    }

    fn enabled(&self, cx: &App) -> bool {
        !self.declarations(cx).is_empty()
    }
}
