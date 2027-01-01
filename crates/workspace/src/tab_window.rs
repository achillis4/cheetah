//! Windows that only show tabs of a project, next to the main window with its panels. Each has a
//! [`Workspace`] of its own on the same [`Project`](project::Project), so that edits, language
//! servers and the state of Git are shared.

use crate::{ItemHandle, MultiWorkspace, Pane, SaveIntent, Workspace, item::WindowTransfer};
use anyhow::{Context as _, Result};
use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Context, Entity, EntityId, Pixels,
    Task, TaskExt as _, WeakEntity, Window, WindowBounds, WindowHandle, point, px, size,
};
use util::ResultExt as _;

const DEFAULT_SIZE: (Pixels, Pixels) = (px(1024.), px(768.));
const OFFSET_FROM_WINDOW: Pixels = px(40.);

#[derive(Clone)]
pub(crate) struct MainWindow {
    pub(crate) window: AnyWindowHandle,
    pub(crate) workspace: WeakEntity<Workspace>,
}

/// The window that gets a tab.
#[derive(Clone)]
pub(crate) enum TabDestination {
    NewWindow { bounds: Bounds<Pixels> },
    MainWindow(MainWindow),
}

impl Workspace {
    /// Whether this is in a window that only shows tabs of the project.
    pub fn is_tab_window(&self) -> bool {
        self.main_window.is_some()
    }

    /// The other windows of the project, with the workspace in each.
    pub(crate) fn other_windows(&self, cx: &App) -> Vec<(AnyWindowHandle, Entity<Workspace>)> {
        let mut windows = self
            .app_state
            .workspace_store
            .read(cx)
            .workspaces
            .iter()
            .filter(|(_, workspace)| *workspace != self.weak_self)
            .filter_map(|(window, workspace)| Some((*window, workspace.upgrade()?)))
            .filter(|(_, workspace)| workspace.read(cx).project == self.project)
            .collect::<Vec<_>>();
        windows.sort_by_key(|(window, _)| window.window_id());
        windows
    }

    /// Does what needs a panel in the main window instead. Returns whether this is a tab window.
    pub(crate) fn run_in_main_window(
        &self,
        cx: &mut App,
        action: impl FnOnce(&mut Workspace, &mut Window, &mut Context<Workspace>) + 'static,
    ) -> bool {
        let Some(main) = self.main_window.clone() else {
            return false;
        };
        cx.defer(move |cx| {
            main.window
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    main.workspace
                        .update(cx, |workspace, cx| action(workspace, window, cx))
                })
                .and_then(|result| result)
                .log_err();
        });
        true
    }

    /// Asks about what is unsaved in the tab windows, before the main window closes.
    pub(crate) async fn prepare_tab_windows_to_close(
        this: &WeakEntity<Self>,
        cx: &mut AsyncApp,
    ) -> Result<bool> {
        let mut tab_windows = this.read_with(cx, |this, cx| {
            if this.is_tab_window() {
                Vec::new()
            } else {
                this.other_windows(cx)
            }
        })?;
        while let Some((window, workspace)) = tab_windows.pop() {
            // What is open in several windows is left to the last of them.
            let still_open = tab_windows
                .iter()
                .map(|(_, workspace)| workspace.clone())
                .chain(this.upgrade())
                .collect();
            let prepared = window.update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_all_internal(SaveIntent::Close, false, still_open, window, cx)
                })
            })?;
            if !prepared.await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn close_tab_window_if_empty(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_tab_window() {
            return;
        }
        // A tab that moves to another pane is in neither for a moment.
        cx.defer_in(window, |this, window, cx| {
            if this.items(cx).next().is_none() {
                window.remove_window();
            }
        });
    }
}

fn open_tab_window(
    main: MainWindow,
    bounds: Bounds<Pixels>,
    display: Option<uuid::Uuid>,
    cx: &mut App,
) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    let main_workspace = main.workspace.upgrade().context("the project was closed")?;
    let (project, app_state) = {
        let workspace = main_workspace.read(cx);
        (workspace.project.clone(), workspace.app_state.clone())
    };
    let mut options = (app_state.build_window_options)(display, cx);
    options.window_bounds = Some(WindowBounds::Windowed(bounds));
    let window = cx.open_window(options, |window, cx| {
        let workspace = cx.new(|cx| {
            cx.observe_release_in(&main_workspace, window, |_, _, window, _| {
                window.remove_window()
            })
            .detach();
            let mut workspace = Workspace::new(None, project, app_state, window, cx);
            workspace.main_window = Some(main);
            workspace
        });
        cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.read(cx)?.workspace().clone();
    Ok((window, workspace))
}

/// Opens the same as `item` in another window, and closes `item` unless it is to be kept.
pub(crate) fn send_item(
    pane: Entity<Pane>,
    item: Box<dyn ItemHandle>,
    keep_item: bool,
    destination: TabDestination,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    let display = window.display(cx).and_then(|display| display.uuid().ok());
    let source_window = window.window_handle();
    window.spawn(cx, async move |cx| {
        let (target_window, workspace, is_new): (AnyWindowHandle, _, _) = match destination {
            TabDestination::NewWindow { bounds } => cx.update(|_, cx| {
                let main = {
                    let workspace = pane
                        .read(cx)
                        .workspace
                        .upgrade()
                        .context("the project was closed")?;
                    let main = workspace.read(cx).main_window.clone();
                    main.unwrap_or(MainWindow {
                        window: source_window,
                        workspace: workspace.downgrade(),
                    })
                };
                let (window, workspace) = open_tab_window(main, bounds, display, cx)?;
                anyhow::Ok((window.into(), workspace, true))
            })??,
            TabDestination::MainWindow(main) => (
                main.window,
                main.workspace.upgrade().context("the project was closed")?,
                false,
            ),
        };
        let opened = target_window
            .update(cx, |_, window, cx| {
                item.open_in_window(workspace.clone(), window, cx)
            })?
            .await;
        target_window.update(cx, |_, window, cx| {
            let Some(opened) = opened else {
                if is_new {
                    window.remove_window();
                }
                anyhow::bail!("could not open the tab in another window");
            };
            workspace.update(cx, |workspace, cx| {
                workspace.add_item_to_active_pane(opened, None, true, window, cx)
            });
            window.activate_window();
            Ok(())
        })??;
        if !keep_item {
            pane.update_in(cx, |pane, window, cx| {
                pane.remove_item(item.item_id(), false, true, window, cx)
            })?;
        }
        Ok(())
    })
}

impl Pane {
    fn item_or_active(&self, item_id: Option<EntityId>) -> Option<Box<dyn ItemHandle>> {
        match item_id {
            Some(item_id) => self
                .items()
                .find(|item| item.item_id() == item_id)
                .map(|item| item.boxed_clone()),
            None => self.active_item(),
        }
    }

    pub(crate) fn open_in_new_window(
        &mut self,
        item_id: Option<EntityId>,
        keep_item: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = window.bounds();
        let destination = TabDestination::NewWindow {
            bounds: Bounds {
                origin: bounds.origin + point(OFFSET_FROM_WINDOW, OFFSET_FROM_WINDOW),
                size: size(
                    DEFAULT_SIZE.0.min(bounds.size.width),
                    DEFAULT_SIZE.1.min(bounds.size.height),
                ),
            },
        };
        self.send_item_to(item_id, keep_item, destination, window, cx);
    }

    pub(crate) fn move_to_main_window(
        &mut self,
        item_id: Option<EntityId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(workspace) = self.workspace.upgrade()
            && let Some(main) = workspace.read(cx).main_window.clone()
        {
            self.send_item_to(item_id, false, TabDestination::MainWindow(main), window, cx);
        }
    }

    fn send_item_to(
        &mut self,
        item_id: Option<EntityId>,
        keep_item: bool,
        destination: TabDestination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self.item_or_active(item_id) else {
            return;
        };
        let keep_item = match item.window_transfer(cx) {
            WindowTransfer::None => return,
            WindowTransfer::Move => false,
            WindowTransfer::Copy => keep_item,
        };
        send_item(cx.entity(), item, keep_item, destination, window, cx).detach_and_log_err(cx);
    }
}
