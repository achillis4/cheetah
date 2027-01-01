//! The browser's page menu actions that add a page to a chat.

use browser::{
    AddAreaScreenshotToChat, AddCommentsToChat, AddConsoleLogsToChat, AddElementToChat,
    AddScreenshotToChat, BrowserView,
};
use gpui::{App, AsyncWindowContext, Entity, Focusable as _, WeakEntity};
use i18n::t;
use serde_json::Value;
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

pub(crate) fn init(cx: &mut App) {
    browser::enable_chat_actions(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &AddScreenshotToChat, window, cx| {
            let Some(view) = workspace.active_item_as::<BrowserView>(cx) else {
                return;
            };
            let Some(snapshot) = view.update(cx, |view, _| view.snapshot(None)) else {
                return;
            };
            cx.spawn_in(window, async move |workspace, cx| match snapshot.await {
                Ok(Ok(png)) => add(&workspace, vec![png], None, cx),
                Ok(Err(error)) => {
                    let message = format!("{error:#}");
                    show_problem(&workspace, message, cx);
                }
                Err(_) => {}
            })
            .detach();
        });
        workspace.register_action(|workspace, _: &AddAreaScreenshotToChat, window, cx| {
            let Some(view) = workspace.active_item_as::<BrowserView>(cx) else {
                return;
            };
            let selected = view.update(cx, |view, cx| view.select_area(window, cx));
            cx.spawn_in(window, async move |workspace, cx| {
                let Ok(Some(area)) = selected.await else {
                    return;
                };
                let Some(snapshot) = view.update(cx, |view, _| view.snapshot(Some(area))) else {
                    return;
                };
                match snapshot.await {
                    Ok(Ok(png)) => add(&workspace, vec![png], None, cx),
                    Ok(Err(error)) => show_problem(&workspace, format!("{error:#}"), cx),
                    Err(_) => {}
                }
            })
            .detach();
        });
        workspace.register_action(|workspace, _: &AddElementToChat, window, cx| {
            let Some(view) = workspace.active_item_as::<BrowserView>(cx) else {
                return;
            };
            view.read(cx).focus_handle(cx).focus(window, cx);
            let Some(picked) = view.update(cx, |view, _| {
                view.evaluate_isolated(browser::ELEMENT_PICKER)
            }) else {
                return;
            };
            cx.spawn_in(window, async move |workspace, cx| {
                let Ok(Ok(element)) = picked.await else {
                    return;
                };
                if element.is_null() {
                    return;
                }
                add(&workspace, Vec::new(), Some(element_text(&element)), cx);
            })
            .detach();
        });
        workspace.register_action(|workspace, _: &AddCommentsToChat, window, cx| {
            let Some(view) = workspace.active_item_as::<BrowserView>(cx) else {
                return;
            };
            let comments = view.update(cx, |view, cx| view.take_element_comments(cx));
            if comments.is_empty() {
                return;
            }
            let text = comments
                .iter()
                .map(|comment| {
                    format!(
                        "{}\n{}",
                        t!(
                            "Comment {number}: {comment}",
                            number = comment.number,
                            comment = comment.text
                        ),
                        element_text(&comment.element)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !agent_chat::add_to_chat(workspace, Vec::new(), Some(text), window, cx) {
                show_toast(workspace, t!("Open a chat first.").to_string(), cx);
            }
        });
        workspace.register_action(|workspace, _: &AddConsoleLogsToChat, window, cx| {
            let Some(view) = workspace.active_item_as::<BrowserView>(cx) else {
                return;
            };
            let Some(logs) = read_console(&view, cx) else {
                return;
            };
            let url = view.read(cx).url().to_string();
            cx.spawn_in(window, async move |workspace, cx| {
                let Ok(Ok(logs)) = logs.await else {
                    return;
                };
                let lines = crate::tools::console_lines(&logs);
                let text = if lines.is_empty() {
                    t!("No new console messages from {url}.", url = url).to_string()
                } else {
                    format!(
                        "{}\n```\n{}\n```\n",
                        t!("Console messages from {url}:", url = url),
                        lines.join("\n")
                    )
                };
                add(&workspace, Vec::new(), Some(text), cx);
            })
            .detach();
        });
    })
    .detach();
}

fn read_console(view: &Entity<BrowserView>, cx: &mut App) -> Option<browser::ScriptResult> {
    view.update(cx, |view, _| {
        view.evaluate_in_page(crate::tools::CONSOLE_READER)
    })
}

fn element_text(element: &Value) -> String {
    let field = |name: &str| element[name].as_str().unwrap_or_default().to_string();
    let styles = element["styles"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, value)| format!("{name}: {};", value.as_str().unwrap_or_default()))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{}\n```html\n{}\n```\n{}\n",
        t!(
            "Element `{selector}` from {url}:",
            selector = field("selector"),
            url = field("url")
        ),
        field("markup"),
        t!("Computed style: {styles}", styles = styles),
    )
}

fn add(
    workspace: &WeakEntity<Workspace>,
    pngs: Vec<Vec<u8>>,
    text: Option<String>,
    cx: &mut AsyncWindowContext,
) {
    workspace
        .update_in(cx, |workspace, window, cx| {
            if !agent_chat::add_to_chat(workspace, pngs, text, window, cx) {
                show_toast(workspace, t!("Open a chat first.").to_string(), cx);
            }
        })
        .log_err();
}

fn show_problem(workspace: &WeakEntity<Workspace>, message: String, cx: &mut AsyncWindowContext) {
    workspace
        .update(cx, |workspace, cx| show_toast(workspace, message, cx))
        .log_err();
}

fn show_toast(workspace: &mut Workspace, message: String, cx: &mut gpui::Context<Workspace>) {
    struct ChatActionProblem;
    workspace.show_toast(
        Toast::new(NotificationId::unique::<ChatActionProblem>(), message).autohide(),
        cx,
    );
}
