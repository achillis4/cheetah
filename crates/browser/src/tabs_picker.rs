//! A picker of the open browser tabs, like VS Code's "Quick Open Browser Tab".

use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Task, WeakEntity, Window,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace, item::Item as _};

use crate::BrowserView;

pub(crate) fn toggle_modal(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    let tabs = open_tabs(workspace, cx);
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = TabsDelegate {
            modal: cx.entity().downgrade(),
            workspace: workspace_handle,
            tabs,
            matches: Vec::new(),
            query: String::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.refresh(window, cx);
            picker
        });
        TabsModal { picker }
    });
}

#[derive(Clone)]
pub(crate) struct OpenTab {
    view: WeakEntity<BrowserView>,
    title: SharedString,
    pub(crate) url: SharedString,
    pub(crate) agent: bool,
}

/// The browser tabs of every pane, the active pane's first: those that browse the web and
/// agents' tabs, not web views or developer tools.
pub(crate) fn open_tabs(workspace: &Workspace, cx: &App) -> Vec<OpenTab> {
    let active_pane = workspace.active_pane();
    std::iter::once(active_pane)
        .chain(workspace.panes().iter().filter(|pane| *pane != active_pane))
        .flat_map(|pane| pane.read(cx).items_of_type::<BrowserView>())
        .filter_map(|view| {
            let tab = view.read(cx);
            let agent = tab.agent.is_some();
            (!tab.is_dev_tools && (tab.is_browsing_tab() || agent)).then(|| OpenTab {
                view: view.downgrade(),
                title: tab.tab_content_text(0, cx),
                url: tab.url.clone(),
                agent,
            })
        })
        .collect()
}

pub(crate) struct TabsModal {
    picker: Entity<Picker<TabsDelegate>>,
}

impl Render for TabsModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(40.)).child(self.picker.clone())
    }
}

impl Focusable for TabsModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for TabsModal {}
impl ModalView for TabsModal {}

pub(crate) struct TabsDelegate {
    modal: WeakEntity<TabsModal>,
    workspace: WeakEntity<Workspace>,
    tabs: Vec<OpenTab>,
    matches: Vec<OpenTab>,
    query: String,
    selected_index: usize,
}

impl PickerDelegate for TabsDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "browser tabs"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Select a browser tab").as_ref().into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(if self.query.trim().is_empty() {
            t!("No browser tabs are open. Type an address and press Enter to open it.")
        } else {
            t!("No browser tabs match. Press Enter to open it as an address.")
        })
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let needle = query.trim().to_lowercase();
        self.matches = self
            .tabs
            .iter()
            .filter(|tab| {
                needle.is_empty()
                    || tab.title.to_lowercase().contains(&needle)
                    || tab.url.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();
        self.query = query;
        self.selected_index = 0;
        cx.notify();
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(tab) = self.matches.get(self.selected_index).cloned() else {
            let address = self.query.trim().to_string();
            if !address.is_empty() {
                self.workspace
                    .update(cx, |workspace, cx| {
                        crate::open(workspace, Some(address), window, cx)
                    })
                    .log_err();
                self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
            }
            return;
        };
        let Some(view) = tab.view.upgrade() else {
            return;
        };
        if secondary {
            let pane = self
                .workspace
                .read_with(cx, |workspace, _| workspace.pane_for(&view))
                .ok()
                .flatten();
            if let Some(pane) = pane {
                let item_id = view.entity_id();
                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(item_id, workspace::SaveIntent::Close, window, cx)
                        .detach_and_log_err(cx);
                });
            }
            self.tabs.retain(|open| open.view != tab.view);
            self.matches.retain(|open| open.view != tab.view);
            self.selected_index = self
                .selected_index
                .min(self.matches.len().saturating_sub(1));
            cx.notify();
            return;
        }
        self.workspace
            .update(cx, |workspace, cx| {
                workspace.activate_item(&view, true, true, window, cx);
            })
            .log_err();
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let tab = self.matches.get(index)?;
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(if tab.agent {
                        IconName::Sparkle
                    } else {
                        IconName::Public
                    })
                    .color(Color::Muted),
                )
                .child(
                    v_flex()
                        .w_full()
                        .overflow_hidden()
                        .child(Label::new(tab.title.clone()).truncate())
                        .child(
                            Label::new(tab.url.clone())
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                ),
        )
    }
}
