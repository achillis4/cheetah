//! Pages the user keeps at hand, in the `browser.favorites` setting.

use std::sync::Arc;

use fuzzy::{StringMatch, StringMatchCandidate};
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    Task, WeakEntity, Window,
};
use i18n::t;
use picker::{Picker, PickerDelegate};
use settings::{BrowserFavorite, Settings as _};
use ui::{HighlightedLabel, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::{BrowserSettings, history::open_in_active_tab};

pub(crate) fn favorites(cx: &App) -> &[BrowserFavorite] {
    &BrowserSettings::get_global(cx).favorites
}

pub(crate) fn is_favorite(url: &str, cx: &App) -> bool {
    favorites(cx).iter().any(|favorite| favorite.url == url)
}

/// What a favorite is listed as.
pub(crate) fn label(favorite: &BrowserFavorite) -> &str {
    favorite
        .name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&favorite.url)
}

/// Adds the page at `url` to the favorites, named `title`, or removes it when it's there.
/// Returns whether it's now a favorite.
pub(crate) fn toggle(url: String, title: String, cx: &mut App) -> bool {
    let add = !is_favorite(&url, cx);
    settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |content, _| {
        let favorites = content
            .browser
            .get_or_insert_default()
            .favorites
            .get_or_insert_default();
        if add {
            favorites.push(BrowserFavorite {
                url,
                name: (!title.is_empty()).then_some(title),
            });
        } else {
            favorites.retain(|favorite| favorite.url != url);
        }
    });
    add
}

pub(crate) fn toggle_modal(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let workspace_handle = cx.weak_entity();
    workspace.toggle_modal(window, cx, |window, cx| {
        let delegate = FavoritesDelegate {
            modal: cx.entity().downgrade(),
            workspace: workspace_handle,
            favorites: favorites(cx).to_vec(),
            matches: Vec::new(),
            selected_index: 0,
        };
        let picker = cx.new(|cx| {
            let mut picker = Picker::uniform_list(delegate, window, cx);
            picker.refresh(window, cx);
            picker
        });
        FavoritesModal { picker }
    });
}

pub(crate) struct FavoritesModal {
    picker: Entity<Picker<FavoritesDelegate>>,
}

impl Render for FavoritesModal {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(40.)).child(self.picker.clone())
    }
}

impl Focusable for FavoritesModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for FavoritesModal {}
impl ModalView for FavoritesModal {}

pub(crate) struct FavoritesDelegate {
    modal: WeakEntity<FavoritesModal>,
    workspace: WeakEntity<Workspace>,
    favorites: Vec<BrowserFavorite>,
    matches: Vec<StringMatch>,
    selected_index: usize,
}

impl PickerDelegate for FavoritesDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "browser favorites"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        t!("Search favorites…").as_ref().into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some(if self.favorites.is_empty() {
            t!("No favorites yet. “browser: toggle favorite” adds a tab's page.")
        } else {
            t!("No favorites match.")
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
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self
            .favorites
            .iter()
            .enumerate()
            .map(|(index, favorite)| {
                StringMatchCandidate::new(index, &format!("{} {}", label(favorite), favorite.url))
            })
            .collect::<Vec<_>>();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |picker, cx| {
            let matches = if query.is_empty() {
                candidates
                    .into_iter()
                    .map(|candidate| StringMatch {
                        candidate_id: candidate.id,
                        score: 0.,
                        positions: Vec::new(),
                        string: candidate.string,
                    })
                    .collect()
            } else {
                fuzzy::match_strings(
                    &candidates,
                    &query,
                    false,
                    true,
                    100,
                    &Default::default(),
                    executor,
                )
                .await
            };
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
        let Some(favorite) = self
            .matches
            .get(self.selected_index)
            .and_then(|found| self.favorites.get(found.candidate_id))
            .cloned()
        else {
            return;
        };
        self.workspace
            .update(cx, |workspace, cx| {
                open_in_active_tab(workspace, &favorite.url, secondary, window, cx)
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
        let found = self.matches.get(index)?;
        let favorite = self.favorites.get(found.candidate_id)?;
        let label = label(favorite);
        // The match positions count bytes of "label url"; those in the label highlight it.
        let positions = found
            .positions
            .iter()
            .copied()
            .filter(|position| *position < label.len())
            .collect::<Vec<_>>();
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::Star).color(Color::Muted))
                .child(
                    v_flex()
                        .w_full()
                        .overflow_hidden()
                        .child(HighlightedLabel::new(label.to_string(), positions).truncate())
                        .when(label != favorite.url, |this| {
                            this.child(
                                Label::new(favorite.url.clone())
                                    .color(Color::Muted)
                                    .size(LabelSize::Small)
                                    .truncate(),
                            )
                        }),
                ),
        )
    }
}
