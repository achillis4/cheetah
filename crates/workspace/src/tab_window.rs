//! Windows that only show tabs of a project, next to the main window with its panels. Each has a
//! [`Workspace`] of its own on the same [`Project`](project::Project), so that edits, language
//! servers and the state of Git are shared.

use crate::{
    DraggedTab, ItemHandle, MultiWorkspace, Pane, PathList, SaveIntent,
    SerializedWorkspaceLocation, SplitDirection, Workspace, WorkspaceDb, WorkspaceId,
    item::WindowTransfer,
    persistence::model::{DockStructure, SerializedWorkspace},
};
use anyhow::{Context as _, Result};
use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, Bounds, Context, DispatchPhase, Entity,
    EntityId, Global, InputEvent, IntoElement, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, Styled as _, Task, TaskExt as _, WeakEntity, Window, WindowBounds, WindowHandle, canvas,
    point, px,
};
use util::ResultExt as _;

const DEFAULT_SIZE: (Pixels, Pixels) = (px(1024.), px(768.));
const OFFSET_FROM_WINDOW: Pixels = px(40.);
/// About where its tab is.
const POINTER_IN_NEW_WINDOW: Point<Pixels> = point(px(120.), px(50.));

#[derive(Clone)]
pub(crate) struct MainWindow {
    pub(crate) window: AnyWindowHandle,
    pub(crate) workspace: WeakEntity<Workspace>,
    pub(crate) workspace_id: Option<WorkspaceId>,
}

/// The window that gets a tab.
pub(crate) enum TabDestination {
    New {
        bounds: Bounds<Pixels>,
    },
    Existing {
        window: AnyWindowHandle,
        workspace: WeakEntity<Workspace>,
        /// Instead of the end of the active pane.
        position: Option<TabPosition>,
    },
}

pub(crate) struct TabPosition {
    pane: Entity<Pane>,
    split_direction: Option<SplitDirection>,
    index: usize,
}

/// A tab that is dragged outside of the window it is from, which still gets the mouse events.
#[derive(Default)]
struct TabDrag {
    /// The window under the pointer, which gets them passed on.
    target: Option<AnyWindowHandle>,
    is_passing_on: bool,
}

impl Global for TabDrag {}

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
        allow_hot_exit_serialization: bool,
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
                    workspace.save_all_internal(
                        SaveIntent::Close,
                        allow_hot_exit_serialization && workspace.database_id.is_some(),
                        still_open,
                        window,
                        cx,
                    )
                })
            })?;
            if !prepared.await? {
                return Ok(false);
            }
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        workspace.flush_serialization(window, cx)
                    })
                })?
                .await;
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
                this.forget_tab_window(cx);
                window.remove_window();
            }
        });
    }

    /// A window that is closed on its own does not open again with the project.
    pub(crate) fn forget_tab_window(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.database_id.take() {
            let db = WorkspaceDb::global(cx);
            cx.background_spawn(async move { db.delete_workspace_by_id(id).await })
                .detach_and_log_err(cx);
        }
    }

    /// Opens the tab windows that were open when the project was closed.
    pub(crate) fn restore_tab_windows(&self, window: &Window, cx: &mut Context<Self>) {
        let Some(main_id) = self.database_id.filter(|_| !self.is_tab_window()) else {
            return;
        };
        let main = MainWindow {
            window: window.window_handle(),
            workspace: self.weak_self.clone(),
            workspace_id: Some(main_id),
        };
        let db = WorkspaceDb::global(cx);
        cx.spawn(async move |_, cx| {
            for (id, bounds, display) in db.tab_windows(main_id)? {
                let center_group = db.get_center_pane_group(id)?;
                let (window, workspace) = cx.update(|cx| {
                    open_tab_window(main.clone(), Some(id), bounds.map(|it| it.0), display, cx)
                })?;
                let serialized_workspace = SerializedWorkspace {
                    id,
                    location: SerializedWorkspaceLocation::Local,
                    paths: PathList::default(),
                    identity_paths: None,
                    center_group,
                    window_bounds: bounds,
                    centered_layout: false,
                    display,
                    docks: DockStructure::default(),
                    session_id: None,
                    bookmarks: Default::default(),
                    breakpoints: Default::default(),
                    user_toolchains: Default::default(),
                    window_id: None,
                    recent_navigation_history: Vec::new(),
                };
                window
                    .update(cx, |_, window, cx| {
                        workspace.update(cx, |_, cx| {
                            Self::load_workspace(serialized_workspace, Vec::new(), window, cx)
                        })
                    })?
                    .await
                    .log_err();
                window.update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        if workspace.items(cx).next().is_some() {
                            window.activate_window();
                        } else {
                            workspace.forget_tab_window(cx);
                            window.remove_window();
                        }
                    })
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

fn window_of(workspace: &WeakEntity<Workspace>, cx: &App) -> Option<AnyWindowHandle> {
    let app_state = workspace.upgrade()?.read(cx).app_state.clone();
    app_state
        .workspace_store
        .read(cx)
        .workspaces
        .iter()
        .find(|(_, other)| other == workspace)
        .map(|(window, _)| *window)
}

fn open_tab_window(
    main: MainWindow,
    id: Option<WorkspaceId>,
    bounds: Option<WindowBounds>,
    display: Option<uuid::Uuid>,
    cx: &mut App,
) -> Result<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    let main_workspace = main.workspace.upgrade().context("the project was closed")?;
    let (project, app_state) = {
        let workspace = main_workspace.read(cx);
        (workspace.project.clone(), workspace.app_state.clone())
    };
    let mut options = (app_state.build_window_options)(display, cx);
    options.window_bounds = bounds;
    let window = cx.open_window(options, |window, cx| {
        let workspace = cx.new(|cx| {
            cx.observe_release_in(&main_workspace, window, |_, _, window, _| {
                window.remove_window()
            })
            .detach();
            let mut workspace = Workspace::new(id, project, app_state, window, cx);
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
        let mut is_new = false;
        let (target_window, workspace, position): (AnyWindowHandle, _, _) = match destination {
            TabDestination::New { bounds } => {
                is_new = true;
                let (main, db) = cx.update(|_, cx| {
                    let workspace = pane
                        .read(cx)
                        .workspace
                        .upgrade()
                        .context("the project was closed")?;
                    let workspace = workspace.read(cx);
                    let main = workspace.main_window.clone().unwrap_or(MainWindow {
                        window: source_window,
                        workspace: workspace.weak_handle(),
                        workspace_id: workspace.database_id,
                    });
                    anyhow::Ok((main, WorkspaceDb::global(cx)))
                })??;
                let id = match main.workspace_id {
                    Some(_) => Some(db.next_id().await?),
                    None => None,
                };
                let bounds = Some(WindowBounds::Windowed(bounds));
                let (window, workspace) =
                    cx.update(|_, cx| open_tab_window(main, id, bounds, display, cx))??;
                (window.into(), workspace, None)
            }
            TabDestination::Existing {
                window,
                workspace,
                position,
            } => (
                window,
                workspace.upgrade().context("the project was closed")?,
                position,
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
                let Some(position) = position else {
                    workspace.add_item_to_active_pane(opened, None, true, window, cx);
                    return;
                };
                let pane = match position.split_direction {
                    Some(direction) => workspace.split_pane(position.pane, direction, window, cx),
                    None => position.pane,
                };
                pane.update(cx, |pane, cx| {
                    pane.add_item(opened, true, true, Some(position.index), window, cx)
                });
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

fn new_window_bounds(origin: Point<Pixels>, window: &Window) -> Bounds<Pixels> {
    let size = window.bounds().size;
    Bounds {
        origin,
        size: gpui::size(
            DEFAULT_SIZE.0.min(size.width),
            DEFAULT_SIZE.1.min(size.height),
        ),
    }
}

/// Follows tabs that are dragged out of the window. This is not a listener of the workspace,
/// because another window can't do anything with the workspace during an update of it.
pub(crate) fn tab_drag_listener(workspace: &WeakEntity<Workspace>) -> impl IntoElement {
    let workspace = workspace.clone();
    canvas(
        |_, _, _| (),
        move |_, _, window, _| {
            window.on_mouse_event({
                let workspace = workspace.clone();
                move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        tab_dragged(&workspace, event, window, cx);
                    }
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    tab_dropped(&workspace, event, window, cx);
                }
            });
        },
    )
    .absolute()
    .size_0()
}

fn tab_dragged(
    workspace: &WeakEntity<Workspace>,
    event: &MouseMoveEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let drag = cx.default_global::<TabDrag>();
    if drag.is_passing_on {
        return;
    }
    let previous_target = drag.target;
    let target = if cx.active_drag_value::<DraggedTab>().is_some() {
        window_under(workspace, event.position, window, cx)
    } else {
        None
    };
    cx.default_global::<TabDrag>().target = target.map(|(window, _)| window);
    if let Some(previous) = previous_target
        && target.is_none_or(|(window, _)| window != previous)
    {
        // Far enough for the tab to be out of sight too.
        let position = point(px(-10000.), px(-10000.));
        pass_on(
            previous,
            MouseMoveEvent {
                position,
                ..event.clone()
            },
            cx,
        );
    }
    if let Some((target, position)) = target {
        pass_on(
            target,
            MouseMoveEvent {
                position,
                ..event.clone()
            },
            cx,
        );
    }
}

fn tab_dropped(
    workspace: &WeakEntity<Workspace>,
    event: &MouseUpEvent,
    window: &mut Window,
    cx: &mut App,
) {
    let drag = cx.default_global::<TabDrag>();
    if drag.is_passing_on {
        return;
    }
    drag.target = None;
    let Some((pane, item_id)) = cx
        .active_drag_value::<DraggedTab>()
        .map(|tab| (tab.pane.clone(), tab.item.item_id()))
    else {
        return;
    };
    if is_inside(event.position, window) {
        return;
    }
    if let Some((target, position)) = window_under(workspace, event.position, window, cx) {
        pass_on(
            target,
            MouseUpEvent {
                position,
                ..event.clone()
            },
            cx,
        );
        return;
    }
    cx.stop_active_drag(window);
    let bounds = new_window_bounds(
        window.bounds().origin + event.position - POINTER_IN_NEW_WINDOW,
        window,
    );
    pane.update(cx, |pane, cx| {
        let keep_item = is_copying_drag(window);
        let destination = TabDestination::New { bounds };
        pane.send_item_to(Some(item_id), keep_item, destination, window, cx);
    });
}

fn is_copying_drag(window: &Window) -> bool {
    if cfg!(target_os = "macos") {
        window.modifiers().alt
    } else {
        window.modifiers().control
    }
}

fn is_inside(position: Point<Pixels>, window: &Window) -> bool {
    Bounds::new(Point::default(), window.viewport_size()).contains(&position)
}

/// Another window of the project under a position that is outside of `window`, and the position
/// in it.
fn window_under(
    workspace: &WeakEntity<Workspace>,
    position: Point<Pixels>,
    window: &Window,
    cx: &mut App,
) -> Option<(AnyWindowHandle, Point<Pixels>)> {
    // Wayland doesn't tell where windows are.
    if is_inside(position, window) || cx.compositor_name() == "Wayland" {
        return None;
    }
    let position = window.bounds().origin + position;
    let other_windows = workspace.upgrade()?.read(cx).other_windows(cx);
    let windows = cx
        .window_stack()
        .unwrap_or_else(|| other_windows.iter().map(|(window, _)| *window).collect());
    let (target, bounds) = windows
        .into_iter()
        .filter(|other| *other != window.window_handle())
        .find_map(|other| {
            let bounds = other.update(cx, |_, window, _| window.bounds()).ok()?;
            bounds.contains(&position).then_some((other, bounds))
        })?;
    other_windows
        .iter()
        .any(|(window, _)| *window == target)
        .then(|| (target, position - bounds.origin))
}

fn pass_on(window: AnyWindowHandle, event: impl InputEvent, cx: &mut App) {
    cx.default_global::<TabDrag>().is_passing_on = true;
    window
        .update(cx, |_, window, cx| {
            window.dispatch_event(event.to_platform_input(), cx);
        })
        .log_err();
    cx.default_global::<TabDrag>().is_passing_on = false;
}

impl Pane {
    /// Whether this is in the same window as `other`, so that tabs can just move between them.
    pub fn shares_window_with(&self, other: &Self) -> bool {
        self.workspace == other.workspace
    }

    pub(crate) fn receive_tab_from_other_window(
        &mut self,
        tab: &DraggedTab,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let destination = TabDestination::Existing {
            window: window.window_handle(),
            workspace: self.workspace.clone(),
            position: Some(TabPosition {
                pane: cx.entity(),
                split_direction: self.drag_split_direction(),
                index,
            }),
        };
        let keep_item = is_copying_drag(window);
        let source = tab.pane.clone();
        let item_id = tab.item.item_id();
        // The window that the tab is from is passing this on.
        cx.defer(move |cx| {
            let Some(source_window) = window_of(&source.read(cx).workspace, cx) else {
                return;
            };
            source_window
                .update(cx, |_, window, cx| {
                    source.update(cx, |source, cx| {
                        source.send_item_to(Some(item_id), keep_item, destination, window, cx)
                    })
                })
                .log_err();
        });
    }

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
        let origin = window.bounds().origin + point(OFFSET_FROM_WINDOW, OFFSET_FROM_WINDOW);
        let bounds = new_window_bounds(origin, window);
        let destination = TabDestination::New { bounds };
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
            let destination = TabDestination::Existing {
                window: main.window,
                workspace: main.workspace,
                position: None,
            };
            self.send_item_to(item_id, false, destination, window, cx);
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
