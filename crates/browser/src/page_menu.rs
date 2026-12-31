use gpui::{ClipboardItem, Context, DismissEvent, Focusable as _, Pixels, Point, Window};
use i18n::t;
use ui::{ContextMenu, ContextMenuEntry, prelude::*};
use util::ResultExt as _;

use crate::BrowserView;

/// What a page has where the user opened its menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageMenu {
    /// In logical pixels from the top left of the content area.
    pub position: Point<Pixels>,
    pub link_url: Option<String>,
    pub image_url: Option<String>,
    pub misspelled_word: Option<String>,
    pub spelling_suggestions: Vec<String>,
    pub is_editable: bool,
    /// What can be done with the selection or the field.
    pub edits: Vec<PageEdit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageEdit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

impl PageEdit {
    fn label(self) -> SharedString {
        match self {
            Self::Undo => t!("Undo"),
            Self::Redo => t!("Redo"),
            Self::Cut => t!("Cut"),
            Self::Copy => t!("Copy"),
            Self::Paste => t!("Paste"),
            Self::SelectAll => t!("Select All"),
        }
    }
}

fn is_web_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

impl BrowserView {
    pub(crate) fn show_page_menu(
        &mut self,
        menu: PageMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.content_bounds.filter(|_| self.shown) else {
            return;
        };
        let position = bounds.origin + menu.position;
        let page_position = menu.position;
        let can_open_dev_tools = self.can_open_dev_tools();
        let inspect = {
            let view = cx.weak_entity();
            move |window: &mut Window, cx: &mut App| {
                view.update(cx, |view, cx| view.inspect(page_position, window, cx))
                    .log_err();
            }
        };
        let view = cx.weak_entity();
        // Menu items act on the page, which must have the keyboard again for the edits.
        let act = move |action: fn(&mut Self, &str, &mut Window, &mut Context<Self>),
                        argument: String| {
            let view = view.clone();
            move |window: &mut Window, cx: &mut App| {
                view.update(cx, |view, cx| {
                    view.focus_page(window, cx);
                    action(view, &argument, window, cx);
                })
                .log_err();
            }
        };
        let edit = {
            let view = cx.weak_entity();
            move |edit: PageEdit| {
                let view = view.clone();
                move |window: &mut Window, cx: &mut App| {
                    view.update(cx, |view, cx| {
                        view.focus_page(window, cx);
                        if let Some(engine) = view.engine.as_mut() {
                            engine.edit(edit);
                        }
                    })
                    .log_err();
                }
            }
        };
        let (can_go_back, can_go_forward) = (self.can_go_back, self.can_go_forward);

        let context_menu = ContextMenu::build(window, cx, move |mut context_menu, _, _| {
            if let Some(word) = menu.misspelled_word.clone() {
                for suggestion in menu.spelling_suggestions {
                    context_menu = context_menu.entry(
                        suggestion.clone(),
                        None,
                        act(
                            |view, suggestion, _, _| {
                                if let Some(engine) = view.engine.as_mut() {
                                    engine.replace_misspelling(suggestion);
                                }
                            },
                            suggestion,
                        ),
                    );
                }
                context_menu = context_menu.entry(
                    t!("Add to Dictionary"),
                    None,
                    act(
                        |view, word, _, _| {
                            if let Some(engine) = view.engine.as_mut() {
                                engine.add_to_dictionary(word);
                            }
                        },
                        word,
                    ),
                );
            }
            let mut has_items = menu.misspelled_word.is_some();
            let mut start_group = |context_menu: ContextMenu| {
                if std::mem::replace(&mut has_items, true) {
                    context_menu.separator()
                } else {
                    context_menu
                }
            };
            let has_target = menu.link_url.is_some() || menu.image_url.is_some();
            if let Some(url) = menu.link_url {
                context_menu = start_group(context_menu);
                if is_web_url(&url) || url.starts_with("file:") {
                    context_menu = context_menu.entry(
                        t!("Open Link in New Tab"),
                        None,
                        act(
                            |view, url, window, cx| {
                                view.open_tab(url.to_string(), false, window, cx)
                            },
                            url.clone(),
                        ),
                    );
                }
                if is_web_url(&url) {
                    let url = url.clone();
                    context_menu = context_menu.entry(
                        t!("Open Link in System Browser"),
                        None,
                        move |_, cx| cx.open_url(&url),
                    );
                }
                context_menu = context_menu.entry(t!("Copy Link"), None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
                });
            }
            if let Some(url) = menu.image_url {
                context_menu = start_group(context_menu);
                context_menu = context_menu
                    .entry(
                        t!("Save Image"),
                        None,
                        act(
                            |view, url, _, _| {
                                if let Some(engine) = view.engine.as_mut() {
                                    engine.download(url);
                                }
                            },
                            url.clone(),
                        ),
                    )
                    .entry(t!("Copy Image Address"), None, move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()))
                    });
            }
            if menu.is_editable {
                for group in [
                    &[PageEdit::Undo, PageEdit::Redo][..],
                    &[PageEdit::Cut, PageEdit::Copy, PageEdit::Paste],
                    &[PageEdit::SelectAll],
                ] {
                    context_menu = start_group(context_menu);
                    for &item in group {
                        context_menu = context_menu.item(
                            ContextMenuEntry::new(item.label())
                                .disabled(!menu.edits.contains(&item))
                                .handler(edit(item)),
                        );
                    }
                }
            } else if menu.edits.contains(&PageEdit::Copy) {
                context_menu = start_group(context_menu);
                context_menu =
                    context_menu.entry(PageEdit::Copy.label(), None, edit(PageEdit::Copy));
            } else if !has_target {
                context_menu = start_group(context_menu);
                context_menu = context_menu
                    .item(
                        ContextMenuEntry::new(t!("Back"))
                            .disabled(!can_go_back)
                            .handler(act(
                                |view, _, window, cx| view.go_back(&crate::GoBack, window, cx),
                                String::new(),
                            )),
                    )
                    .item(
                        ContextMenuEntry::new(t!("Forward"))
                            .disabled(!can_go_forward)
                            .handler(act(
                                |view, _, window, cx| {
                                    view.go_forward(&crate::GoForward, window, cx)
                                },
                                String::new(),
                            )),
                    )
                    .entry(
                        t!("Reload"),
                        None,
                        act(
                            |view, _, window, cx| view.reload(&crate::Reload, window, cx),
                            String::new(),
                        ),
                    );
            }
            if can_open_dev_tools {
                context_menu = start_group(context_menu).entry(t!("Inspect"), None, inspect);
            }
            context_menu
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                let focused = this
                    .page_menu
                    .take()
                    .is_some_and(|(menu, _, _)| menu.focus_handle(cx).contains_focused(window, cx));
                if focused {
                    this.focus_page(window, cx);
                }
                cx.notify();
            },
        );
        self.page_menu = Some((context_menu, position, subscription));
        cx.notify();
    }

    pub(crate) fn focus_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        if let Some(engine) = self.engine.as_mut() {
            engine.focus(window);
        }
    }
}
