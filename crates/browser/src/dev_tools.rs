use futures::channel::mpsc;
use gpui::{Context, Pixels, Point, WeakEntity, Window};
use workspace::SplitDirection;

use crate::{BrowserView, BrowserViewEvent, ToggleDevTools};
use ui::prelude::*;

impl BrowserView {
    pub(crate) fn can_open_dev_tools(&self) -> bool {
        !self.is_dev_tools
            && self
                .engine
                .as_ref()
                .is_some_and(|engine| engine.can_open_dev_tools())
    }

    pub(crate) fn toggle_dev_tools(
        &mut self,
        _: &ToggleDevTools,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_dev_tools {
            cx.emit(BrowserViewEvent::Closed);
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
        let Some(tools) = self.dev_tools.as_ref().and_then(WeakEntity::upgrade) else {
            self.open_dev_tools(Some(position), window, cx);
            return;
        };
        if let Some(engine) = self.engine.as_mut() {
            engine.inspect(position);
        }
        if let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) {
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
        let Some(workspace) = self.workspace.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let (events, event_stream) = mpsc::unbounded();
        let Some(engine) = self
            .engine
            .as_mut()
            .and_then(|engine| engine.open_dev_tools(inspect_at, events))
        else {
            return;
        };
        let tools = cx.new(|cx| {
            let event_task = Self::listen(event_stream, window, cx);
            let mut tools = Self::with_engine(Some(engine), None, event_task, window, cx);
            tools.is_dev_tools = true;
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
