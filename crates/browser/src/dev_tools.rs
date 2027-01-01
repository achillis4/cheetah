use gpui::{Context, Pixels, Point, WeakEntity, Window};
use workspace::SplitDirection;

use crate::{BrowserView, BrowserViewEvent, ToggleDevTools, engine_channels};
use ui::prelude::*;

impl BrowserView {
    pub(crate) fn can_open_dev_tools(&self) -> bool {
        !self.is_dev_tools
            && self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.can_open_dev_tools() || engine.has_inspector_window())
    }

    fn inspector_window_engine(&mut self) -> Option<&mut Box<dyn crate::BrowserEngine>> {
        self.engine
            .as_mut()
            .filter(|engine| engine.has_inspector_window())
    }

    pub(crate) fn toggle_dev_tools(
        &mut self,
        _: &ToggleDevTools,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_dev_tools {
            cx.emit(BrowserViewEvent::Closed);
        } else if let Some(engine) = self.inspector_window_engine() {
            engine.toggle_inspector_window();
        } else if let Some(tools) = self.dev_tools.as_ref().and_then(WeakEntity::upgrade) {
            tools.update(cx, |_, cx| cx.emit(BrowserViewEvent::Closed));
        } else if self.can_open_dev_tools() {
            self.open_dev_tools(None, window, cx);
        } else {
            cx.propagate();
        }
    }

    /// Shows what is at a position in the page in its developer tools.
    pub(crate) fn inspect(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(engine) = self.inspector_window_engine() {
            engine.inspect_in_window();
            return;
        }
        let Some(tools) = self.dev_tools.as_ref().and_then(WeakEntity::upgrade) else {
            self.open_dev_tools(Some(position), window, cx);
            return;
        };
        if let Some(engine) = self.engine.as_mut() {
            engine.inspect(position);
        }
        if let Some(workspace) = self.workspace.upgrade() {
            window.defer(cx, move |window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&tools, true, true, window, cx);
                });
            });
        }
    }

    fn open_dev_tools(
        &mut self,
        inspect_at: Option<Point<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let (channels, streams) = engine_channels();
        let Some(engine) = self
            .engine
            .as_mut()
            .and_then(|engine| engine.open_dev_tools(inspect_at, channels))
        else {
            return;
        };
        let weak_workspace = self.workspace.clone();
        let page = cx.weak_entity();
        let tools = cx.new(|cx| {
            let mut tools = Self::with_engine(Ok(engine), streams, weak_workspace, window, cx);
            tools.is_dev_tools = true;
            tools.inspected_page = Some(page);
            tools
        });
        self.dev_tools = Some(tools.downgrade());
        // Splitting the pane looks at this tab, which is being updated here.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.split_item(SplitDirection::Right, Box::new(tools), window, cx);
            });
        });
    }
}
