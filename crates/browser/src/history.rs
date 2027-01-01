//! The pages browser tabs visited, kept in SQLite for the History picker and the address bar's
//! suggestions.

use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Task, WeakEntity, Window,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use settings::Settings as _;
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{BrowserSettings, BrowserView, persistence::BrowserDb};

/// How many entries a search returns.
const SEARCH_LIMIT: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HistoryEntry {
    pub url: String,
    pub title: String,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

fn database(cx: &App) -> Option<BrowserDb> {
    cx.has_global::<db::AppDatabase>()
        .then(|| BrowserDb::global(cx))
}

/// Whether a visit to `url` belongs in the history: pages on the web or on disk, not blank or
/// generated pages.
fn is_recorded(url: &str) -> bool {
    ["https://", "http://", "file://"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

pub(crate) fn record_visit(url: &str, title: &str, cx: &App) {
    let max_entries = BrowserSettings::get_global(cx).max_history_entries;
    if max_entries == 0 || !is_recorded(url) {
        return;
    }
    let Some(db) = database(cx) else {
        return;
    };
    let url = url.to_string();
    let title = title.to_string();
    cx.background_spawn(async move {
        db.record_visit(url, title, now()).await?;
        db.trim_history(max_entries as i64).await
    })
    .detach_and_log_err(cx);
}

/// Sets the title of the visit to `url`. The visit and its title are written separately and
/// either may reach the database first, so this adds the entry when it isn't there yet, and
/// the visit then counts it.
pub(crate) fn set_title(url: &str, title: &str, cx: &App) {
    if title.is_empty()
        || BrowserSettings::get_global(cx).max_history_entries == 0
        || !is_recorded(url)
    {
        return;
    }
    let Some(db) = database(cx) else {
        return;
    };
    let url = url.to_string();
    let title = title.to_string();
    cx.background_spawn(async move { db.set_history_title(url, title, now()).await })
        .detach_and_log_err(cx);
}

/// The visited pages whose address or title contains `query`, most recent first.
pub(crate) fn search(query: &str, cx: &App) -> Task<Vec<HistoryEntry>> {
    let Some(db) = database(cx) else {
        return Task::ready(Vec::new());
    };
    let pattern = like_pattern(query);
    cx.background_spawn(async move {
        db.search_history(pattern, SEARCH_LIMIT as i64)
            .log_err()
            .unwrap_or_default()
            .into_iter()
            .map(|(url, title)| HistoryEntry { url, title })
            .collect()
    })
}

/// A page the address bar offers for what's typed in it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Suggestion {
    pub url: String,
    pub title: String,
    pub favorite: bool,
}

/// How many pages the address bar offers.
const SUGGESTION_LIMIT: usize = 8;

/// The favorites, then the most visited pages, whose address or title contains `query`.
pub(crate) fn suggestions(query: &str, cx: &App) -> Task<Vec<Suggestion>> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Task::ready(Vec::new());
    }
    let favorites = crate::favorites::favorites(cx)
        .iter()
        .filter(|favorite| {
            favorite.url.to_lowercase().contains(&needle)
                || crate::favorites::label(favorite)
                    .to_lowercase()
                    .contains(&needle)
        })
        .map(|favorite| Suggestion {
            url: favorite.url.clone(),
            title: crate::favorites::label(favorite).to_string(),
            favorite: true,
        })
        .take(SUGGESTION_LIMIT)
        .collect::<Vec<_>>();
    let Some(db) = database(cx) else {
        return Task::ready(favorites);
    };
    let pattern = like_pattern(query);
    cx.background_spawn(async move {
        let visited = db
            .frequent_history(pattern, SUGGESTION_LIMIT as i64)
            .log_err()
            .unwrap_or_default();
        let mut suggestions = favorites;
        for (url, title) in visited {
            if suggestions.len() >= SUGGESTION_LIMIT {
                break;
            }
            if !suggestions.iter().any(|suggestion| suggestion.url == url) {
                suggestions.push(Suggestion {
                    url,
                    title,
                    favorite: false,
                });
            }
        }
        suggestions
    })
}

/// A `LIKE` pattern matching text that contains `query`, escaped with `!`.
fn like_pattern(query: &str) -> String {
    let mut pattern = String::from("%");
    // The database matches case-sensitively; the queries compare lower case.
    for character in query.trim().to_lowercase().chars() {
        if matches!(character, '%' | '_' | '!') {
            pattern.push('!');
        }
        pattern.push(character);
    }
    pattern.push('%');
    pattern
}

pub(crate) fn clear(cx: &App) {
    if let Some(db) = database(cx) {
        cx.background_spawn(async move { db.clear_history().await })
            .detach_and_log_err(cx);
    }
}

pub(crate) fn toggle_modal(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = HistoryDelegate {
            modal: cx.entity().downgrade(),
            workspace: workspace_handle,
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.refresh(window, cx);
            picker
        });
        HistoryModal { picker }
    });
}

pub(crate) struct HistoryModal {
    picker: Entity<Picker<HistoryDelegate>>,
}

impl Render for HistoryModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(40.)).child(self.picker.clone())
    }
}

impl Focusable for HistoryModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for HistoryModal {}
impl ModalView for HistoryModal {}

pub(crate) struct HistoryDelegate {
    modal: WeakEntity<HistoryModal>,
    workspace: WeakEntity<Workspace>,
    matches: Vec<HistoryEntry>,
    selected_index: usize,
}

impl PickerDelegate for HistoryDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "browser history"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Search history…").as_ref().into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(t!("No visited pages match."))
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
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let search = search(&query, cx);
        cx.spawn_in(window, async move |picker, cx| {
            let matches = search.await;
            picker
                .update(cx, |picker, cx| {
                    picker.delegate.matches = matches;
                    picker.delegate.selected_index = 0;
                    cx.notify();
                })
                .log_err();
        })
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(entry) = self.matches.get(self.selected_index).cloned() else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                open_in_active_tab(workspace, &entry.url, secondary, window, cx)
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
        let entry = self.matches.get(index)?;
        let title = if entry.title.is_empty() {
            entry.url.clone()
        } else {
            entry.title.clone()
        };
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    v_flex()
                        .w_full()
                        .overflow_hidden()
                        .child(Label::new(title).truncate())
                        .child(
                            Label::new(entry.url.clone())
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                ),
        )
    }
}

/// Opens `url` in the active browser tab, or in a new one when the active item isn't a
/// browsing tab or `new_tab` is set.
pub(crate) fn open_in_active_tab(
    workspace: &mut Workspace,
    url: &str,
    new_tab: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let active = workspace
        .active_item_as::<BrowserView>(cx)
        .filter(|view| !new_tab && view.read(cx).is_browsing_tab());
    match active {
        Some(view) => view.update(cx, |view, cx| view.navigate(url, window, cx)),
        None => crate::open(workspace, Some(url.to_string()), window, cx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_like_pattern_escapes() {
        assert_eq!(like_pattern(" Rust "), "%rust%");
        assert_eq!(like_pattern("100%_a!b"), "%100!%!_a!!b%");
    }
}
