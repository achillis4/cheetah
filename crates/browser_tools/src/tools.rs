use crate::{
    ToolCall, ToolHandler,
    mcp::{Content, Tool, ToolResult},
};
use agent_chat::ChatLocation;
use browser::BrowserView;
use collections::{HashMap, HashSet};
use futures::{FutureExt as _, future::LocalBoxFuture};
use gpui::{App, AppContext as _, AsyncApp, Entity, PromptLevel, WeakEntity};
use i18n::t;
use serde_json::{Value, json};
use settings::Settings as _;
use std::{cell::RefCell, rc::Rc, time::Duration};
use workspace::{Pane, SaveIntent, Workspace};

const PAGE_TOOLS: &str = include_str!("page_tools.js");
const CONSOLE_RECORDER: &str = include_str!("console.js");
pub(crate) const CONSOLE_READER: &str =
    "return window[Symbol.for(\"cheetah.console\")]?.take() ?? null;";
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(40);

pub struct BrowserTools {
    tools: Vec<Tool>,
    state: Rc<RefCell<State>>,
}

#[derive(Default)]
struct State {
    /// Sites the user let each chat's agent open, besides local ones.
    allowed_hosts: HashMap<String, HashSet<String>>,
    /// Each chat's page that tools act on when they name none.
    current_page: HashMap<String, WeakEntity<BrowserView>>,
}

impl BrowserTools {
    pub fn new() -> Self {
        Self {
            tools: tools(),
            state: Rc::default(),
        }
    }
}

impl ToolHandler for BrowserTools {
    fn tools(&self) -> &[Tool] {
        &self.tools
    }

    fn call(&self, call: ToolCall, cx: AsyncApp) -> LocalBoxFuture<'static, ToolResult> {
        let state = self.state.clone();
        Box::pin(async move { run(state, call, cx).await })
    }
}

fn tools() -> Vec<Tool> {
    let page = json!({
        "type": "integer",
        "description": "The page's number from browser_list_pages or browser_open. Defaults to the page used last."
    });
    let reference = json!({
        "type": "integer",
        "description": "The element's number from browser_read."
    });
    vec![
        Tool {
            name: "browser_open",
            description: "Opens a web page in a new tab of Cheetah's built-in browser, next to this chat, and waits for it to load. Local addresses open at once; the user is asked before other sites. The page's cookies and storage are kept apart from the user's own.",
            input_schema: json!({
                "type": "object",
                "properties": { "url": { "type": "string", "description": "The address, such as http://localhost:3000" } },
                "required": ["url"],
            }),
        },
        Tool {
            name: "browser_navigate",
            description: "Loads an address in a page, or goes back, forward or reloads, and waits for the page to load.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "url": { "type": "string", "description": "An address, or one of back, forward and reload." },
                },
                "required": ["url"],
            }),
        },
        Tool {
            name: "browser_list_pages",
            description: "Lists the pages this chat has open, with their numbers, titles and addresses.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        Tool {
            name: "browser_read",
            description: "Reads a page: its title, address and visible text, with links, buttons and form fields numbered as [n] for the other tools. Numbers last until the next read. Long pages come in parts.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "start": { "type": "integer", "description": "Where to continue a long page, as the previous part says." },
                },
            }),
        },
        Tool {
            name: "browser_click",
            description: "Clicks an element of the page, then waits for any page it opens to load.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page, "ref": reference },
                "required": ["ref"],
            }),
        },
        Tool {
            name: "browser_drag",
            description: "Drags one element of the page onto another, with pointer moves and HTML drag and drop events.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "ref": reference,
                    "to": {
                        "type": ["integer", "string"],
                        "description": "Where to drop: an element's number from browser_read, or a CSS selector for targets without one.",
                    },
                },
                "required": ["ref", "to"],
            }),
        },
        Tool {
            name: "browser_hover",
            description: "Moves the pointer over an element of the page, to show menus or tooltips.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page, "ref": reference },
                "required": ["ref"],
            }),
        },
        Tool {
            name: "browser_type",
            description: "Types text into a field of the page, replacing what it holds unless append is set, and can submit its form.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "ref": reference,
                    "text": { "type": "string" },
                    "append": { "type": "boolean", "description": "Adds to the field's text instead of replacing it." },
                    "submit": { "type": "boolean", "description": "Presses Enter afterwards, submitting the form." },
                },
                "required": ["ref", "text"],
            }),
        },
        Tool {
            name: "browser_select",
            description: "Chooses an option of a select element, by its value or label.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page, "ref": reference, "value": { "type": "string" } },
                "required": ["ref", "value"],
            }),
        },
        Tool {
            name: "browser_press",
            description: "Presses a key in the focused element of the page, such as Enter, Escape, Tab, ArrowDown or a character.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page, "key": { "type": "string" } },
                "required": ["key"],
            }),
        },
        Tool {
            name: "browser_wait",
            description: "Waits until text shows on the page, or an element matching a CSS selector does.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "text": { "type": "string" },
                    "selector": { "type": "string" },
                    "timeout_ms": { "type": "integer", "description": "At most 30000. Defaults to 5000." },
                },
            }),
        },
        Tool {
            name: "browser_screenshot",
            description: "Takes a screenshot of the visible part of a page, or of one element. It is also shown in the chat.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "ref": { "type": "integer", "description": "An element's number from browser_read, to take only that element." },
                },
            }),
        },
        Tool {
            name: "browser_console",
            description: "Gives the console messages and errors a page has logged since the last call.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page },
            }),
        },
        Tool {
            name: "browser_dialog",
            description: "Answers the alert, confirm or prompt dialog a page has open.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "accept": { "type": "boolean", "description": "OK rather than Cancel." },
                    "text": { "type": "string", "description": "The answer to a prompt." },
                },
                "required": ["accept"],
            }),
        },
        Tool {
            name: "browser_evaluate",
            description: "Runs JavaScript in a page, as the body of an async function, and gives back what it returns as JSON. Only works when the user has turned on agent_chat.browser_tools_scripts.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": page,
                    "script": { "type": "string", "description": "Statements ending in a return, such as: return document.title;" },
                },
                "required": ["script"],
            }),
        },
        Tool {
            name: "browser_close",
            description: "Closes a page this chat opened.",
            input_schema: json!({
                "type": "object",
                "properties": { "page": page },
            }),
        },
    ]
}

async fn run(state: Rc<RefCell<State>>, call: ToolCall, mut cx: AsyncApp) -> ToolResult {
    let cx = &mut cx;
    let chat = call.chat.as_str();
    let arguments = &call.arguments;
    let location = cx
        .update(|cx| agent_chat::chat_location(chat, cx))
        .ok_or_else(|| {
            "This chat isn't open in a Cheetah window, so it has no browser. Ask the user to open it."
                .to_string()
        })?;
    match call.name.as_str() {
        "browser_open" => {
            let url = normalize_url(string_argument(arguments, "url")?)?;
            allow(&state, chat, &url, &location, cx).await?;
            let view = cx
                .update(|cx| open_page(&location, chat, &url, cx))
                .map_err(|error| format!("{error:#}"))?;
            state
                .borrow_mut()
                .current_page
                .insert(chat.to_string(), view.downgrade());
            wait_for_load(&view, cx).await;
            Ok(text(cx.update(|cx| describe_page(&view, cx))))
        }
        "browser_list_pages" => {
            let pages = cx.update(|cx| {
                agent_pages(&location, chat, cx)
                    .iter()
                    .map(|view| describe_page(view, cx))
                    .collect::<Vec<_>>()
            });
            if pages.is_empty() {
                Ok(text("No pages are open. Open one with browser_open."))
            } else {
                Ok(text(pages.join("\n")))
            }
        }
        name => {
            let view = page(&state, chat, arguments, &location, cx)?;
            match name {
                "browser_navigate" => {
                    let target = string_argument(arguments, "url")?;
                    match target {
                        "back" => view.update(cx, |view, _| view.history_back()),
                        "forward" => view.update(cx, |view, _| view.history_forward()),
                        "reload" => {
                            location
                                .window
                                .update(cx, |_, window, cx| {
                                    view.update(cx, |view, cx| view.reload_page(window, cx))
                                })
                                .map_err(|error| format!("{error:#}"))?;
                        }
                        url => {
                            let url = normalize_url(url)?;
                            allow(&state, chat, &url, &location, cx).await?;
                            location
                                .window
                                .update(cx, |_, window, cx| {
                                    view.update(cx, |view, cx| view.navigate(&url, window, cx))
                                })
                                .map_err(|error| format!("{error:#}"))?;
                        }
                    }
                    wait_for_load(&view, cx).await;
                    Ok(text(cx.update(|cx| describe_page(&view, cx))))
                }
                "browser_read" => {
                    let start = arguments.get("start").and_then(Value::as_u64).unwrap_or(0);
                    let result =
                        run_script(&view, json!({ "kind": "read", "start": start }), cx).await?;
                    let page = cx.update(|cx| page_id(&view, cx));
                    Ok(text(format!(
                        "Page {page}: {}\n{}\n\n{}",
                        result["title"].as_str().unwrap_or_default(),
                        result["url"].as_str().unwrap_or_default(),
                        result["text"].as_str().unwrap_or_default()
                    )))
                }
                "browser_click" | "browser_drag" | "browser_hover" | "browser_type"
                | "browser_select" | "browser_press" => {
                    let action = name.trim_start_matches("browser_");
                    let mut request = json!({ "kind": "act", "action": action });
                    for key in ["ref", "to", "text", "append", "submit", "value", "key"] {
                        if let Some(value) = arguments.get(key) {
                            request[key] = value.clone();
                        }
                    }
                    let done = run_script(&view, request, cx).await?;
                    // A click or a key may start loading another page.
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    wait_for_load(&view, cx).await;
                    Ok(text(format!(
                        "{}\n{}",
                        done.as_str().unwrap_or_default(),
                        cx.update(|cx| describe_page(&view, cx))
                    )))
                }
                "browser_wait" => {
                    let mut request = json!({ "kind": "wait" });
                    for (key, name) in [
                        ("text", "text"),
                        ("selector", "selector"),
                        ("timeout_ms", "timeout"),
                    ] {
                        if let Some(value) = arguments.get(key) {
                            request[name] = value.clone();
                        }
                    }
                    if request.get("text").is_none() && request.get("selector").is_none() {
                        return Err("Give text or a selector to wait for.".into());
                    }
                    if run_script(&view, request, cx).await?.as_bool() == Some(true) {
                        Ok(text("It is on the page."))
                    } else {
                        Err("It didn't show up in time.".into())
                    }
                }
                "browser_screenshot" => {
                    let area = match arguments.get("ref") {
                        Some(reference) => {
                            let request = json!({ "kind": "area", "ref": reference });
                            let area = run_script(&view, request, cx).await?;
                            let number = |key: &str| area[key].as_f64().unwrap_or_default() as f32;
                            Some(gpui::Bounds::new(
                                gpui::point(number("x"), number("y")),
                                gpui::size(number("width"), number("height")),
                            ))
                        }
                        None => None,
                    };
                    let snapshot = view
                        .update(cx, |view, _| view.snapshot(area))
                        .ok_or_else(|| "The page couldn't start.".to_string())?;
                    let png = snapshot
                        .await
                        .map_err(|_| "The page closed.".to_string())?
                        .map_err(|error| format!("The screenshot failed: {error:#}"))?;
                    let page = cx.update(|cx| page_id(&view, cx));
                    let shown = cx
                        .update(|cx| agent_chat::add_chat_image(chat, png.clone(), cx))
                        .await;
                    let note = match shown {
                        Ok(path) => format!(
                            "Screenshot of page {page}, also shown in the chat and saved at {}.",
                            path.display()
                        ),
                        Err(error) => format!("Screenshot of page {page}. ({error:#})"),
                    };
                    Ok(vec![Content::Image { png }, Content::Text(note)])
                }
                "browser_console" => {
                    let result = view
                        .update(cx, |view, _| view.evaluate_in_page(CONSOLE_READER))
                        .ok_or_else(|| "The page couldn't start.".to_string())?;
                    let value = with_timeout(result, cx).await?;
                    if value.is_null() {
                        return Ok(text(
                            "This page keeps no console messages: it was open before it was the agent's. Reload it to start.",
                        ));
                    }
                    let lines = console_lines(&value);
                    if lines.is_empty() {
                        Ok(text("No new console messages."))
                    } else {
                        Ok(text(lines.join("\n")))
                    }
                }
                "browser_dialog" => {
                    let accept = arguments
                        .get("accept")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| "Give accept.".to_string())?;
                    let answer = arguments.get("text").and_then(Value::as_str);
                    let answered = location
                        .window
                        .update(cx, |_, window, cx| {
                            view.update(cx, |view, cx| {
                                view.answer_agent_dialog(accept, answer, window, cx)
                            })
                        })
                        .map_err(|error| format!("{error:#}"))?;
                    if !answered {
                        return Err("The page has no open dialog.".into());
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    wait_for_load(&view, cx).await;
                    Ok(text(format!(
                        "Answered the dialog.\n{}",
                        cx.update(|cx| describe_page(&view, cx))
                    )))
                }
                "browser_evaluate" => {
                    let allowed = cx.update(|cx| {
                        agent_chat::AgentChatSettings::get_global(cx).browser_tools_scripts
                    });
                    if !allowed {
                        return Err("Running scripts in pages is off. The user can turn it on with the agent_chat.browser_tools_scripts setting.".into());
                    }
                    let script = string_argument(arguments, "script")?;
                    let result = view
                        .update(cx, |view, _| view.evaluate_in_page(script))
                        .ok_or_else(|| "The page couldn't start.".to_string())?;
                    let value = with_timeout(result, cx).await?;
                    Ok(text(value.to_string()))
                }
                "browser_close" => {
                    location
                        .window
                        .update(cx, |_, window, cx| {
                            let pane = location.workspace.read(cx).pane_for(&view);
                            if let Some(pane) = pane {
                                pane.update(cx, |pane, cx| {
                                    pane.close_item_by_id(
                                        view.entity_id(),
                                        SaveIntent::Skip,
                                        window,
                                        cx,
                                    )
                                })
                                .detach();
                            }
                        })
                        .map_err(|error| format!("{error:#}"))?;
                    Ok(text("Closed the page."))
                }
                name => Err(format!("Unknown tool {name}.")),
            }
        }
    }
}

fn text(text: impl Into<String>) -> Vec<Content> {
    vec![Content::Text(text.into())]
}

fn string_argument<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, String> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("Give {name}."))
}

/// An address with a scheme: local hosts default to http, others to https.
fn normalize_url(input: &str) -> Result<String, String> {
    let input = input.trim();
    let url = match url::Url::parse(input) {
        Ok(url) if url.has_host() || url.scheme() == "file" || url.scheme() == "about" => url,
        _ => {
            let local = input.starts_with("localhost")
                || input.starts_with("127.")
                || input.starts_with("[::1]");
            let scheme = if local { "http" } else { "https" };
            url::Url::parse(&format!("{scheme}://{input}"))
                .map_err(|_| format!("{input} is not a web address."))?
        }
    };
    match url.scheme() {
        "http" | "https" | "file" | "about" => Ok(url.to_string()),
        scheme => Err(format!("The browser tools don't open {scheme}: addresses.")),
    }
}

fn is_local(url: &url::Url) -> bool {
    match url.scheme() {
        "file" | "about" => true,
        _ => match url.host() {
            Some(url::Host::Domain(domain)) => {
                domain == "localhost" || domain.ends_with(".localhost")
            }
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        },
    }
}

/// Lets local addresses through, and asks the user once per chat about each other site.
async fn allow(
    state: &Rc<RefCell<State>>,
    chat: &str,
    url: &str,
    location: &ChatLocation,
    cx: &mut AsyncApp,
) -> Result<(), String> {
    let parsed = url::Url::parse(url).map_err(|_| format!("{url} is not a web address."))?;
    if is_local(&parsed) {
        return Ok(());
    }
    let host = parsed.host_str().unwrap_or_default().to_string();
    if state
        .borrow()
        .allowed_hosts
        .get(chat)
        .is_some_and(|hosts| hosts.contains(&host))
    {
        return Ok(());
    }
    let answer = location
        .window
        .update(cx, |_, window, cx| {
            window.prompt(
                PromptLevel::Info,
                &t!("Let the agent open {host}?", host = host),
                Some(&t!(
                    "It opens in a tab of its own, with storage apart from your logins."
                )),
                &[t!("Allow").as_ref(), t!("Deny").as_ref()],
                cx,
            )
        })
        .map_err(|error| format!("{error:#}"))?;
    if answer.await == Ok(0) {
        state
            .borrow_mut()
            .allowed_hosts
            .entry(chat.to_string())
            .or_default()
            .insert(host);
        Ok(())
    } else {
        Err(format!("The user didn't let you open {host}."))
    }
}

fn open_page(
    location: &ChatLocation,
    chat: &str,
    url: &str,
    cx: &mut App,
) -> anyhow::Result<Entity<BrowserView>> {
    let existing = agent_pages(location, chat, cx).into_iter().last();
    location.window.update(cx, |_, window, cx| {
        location.workspace.update(cx, |workspace, cx| {
            let pane = target_pane(workspace, existing.as_ref(), location, window, cx);
            let weak_workspace = cx.weak_entity();
            let view = cx.new(|cx| {
                let mut view = BrowserView::for_agent(
                    None,
                    chat.to_string().into(),
                    weak_workspace,
                    window,
                    cx,
                );
                view.add_startup_script(CONSOLE_RECORDER);
                view.navigate(url, window, cx);
                view
            });
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view.clone()), true, false, None, window, cx)
            });
            view
        })
    })
}

/// Next to the chat's other pages, or beside the chat when it is a tab, so that the page
/// doesn't hide it.
fn target_pane(
    workspace: &mut Workspace,
    existing: Option<&Entity<BrowserView>>,
    location: &ChatLocation,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<Workspace>,
) -> Entity<Pane> {
    if let Some(pane) = existing.and_then(|view| workspace.pane_for(view)) {
        return pane;
    }
    if let Some(pane) = location
        .view
        .as_ref()
        .and_then(|view| workspace.pane_for(view))
    {
        return workspace.adjacent_pane_of(&pane, window, cx);
    }
    workspace.active_pane().clone()
}

fn agent_pages(location: &ChatLocation, chat: &str, cx: &App) -> Vec<Entity<BrowserView>> {
    location
        .workspace
        .read(cx)
        .items_of_type::<BrowserView>(cx)
        .filter(|view| {
            view.read(cx)
                .agent_chat()
                .is_some_and(|owner| owner.as_ref() == chat)
        })
        .collect()
}

fn page(
    state: &Rc<RefCell<State>>,
    chat: &str,
    arguments: &Value,
    location: &ChatLocation,
    cx: &mut AsyncApp,
) -> Result<Entity<BrowserView>, String> {
    let pages = cx.update(|cx| agent_pages(location, chat, cx));
    let view = match arguments.get("page").and_then(Value::as_u64) {
        Some(id) => pages
            .into_iter()
            .find(|view| view.entity_id().as_u64() == id)
            .ok_or_else(|| {
                format!("There is no page {id} of this chat. browser_list_pages lists them.")
            })?,
        None => {
            let current = state
                .borrow()
                .current_page
                .get(chat)
                .and_then(WeakEntity::upgrade)
                .filter(|current| pages.contains(current));
            current
                .or_else(|| pages.last().cloned())
                .ok_or_else(|| "No page is open. Open one with browser_open.".to_string())?
        }
    };
    state
        .borrow_mut()
        .current_page
        .insert(chat.to_string(), view.downgrade());
    Ok(view)
}

fn page_id(view: &Entity<BrowserView>, _: &App) -> u64 {
    view.entity_id().as_u64()
}

fn describe_page(view: &Entity<BrowserView>, cx: &App) -> String {
    let page = view.read(cx);
    let loading = if page.is_loading() { " (loading)" } else { "" };
    let mut description = format!(
        "Page {}: {} - {}{loading}",
        page_id(view, cx),
        page.title(),
        page.url()
    );
    if let Some((kind, message)) = page.agent_dialog() {
        description.push_str(&format!(
            "\nThe page has a {kind} dialog open: {message:?}. Answer it with browser_dialog."
        ));
    }
    description
}

async fn wait_for_load(view: &Entity<BrowserView>, cx: &mut AsyncApp) {
    let executor = cx.background_executor().clone();
    executor.timer(Duration::from_millis(150)).await;
    let deadline = std::time::Instant::now() + LOAD_TIMEOUT;
    while view.read_with(cx, |view, _| view.is_loading()) && std::time::Instant::now() < deadline {
        executor.timer(Duration::from_millis(100)).await;
    }
}

async fn run_script(
    view: &Entity<BrowserView>,
    request: Value,
    cx: &mut AsyncApp,
) -> Result<Value, String> {
    let script = format!("const request = {request};\n{PAGE_TOOLS}");
    let result = view
        .update(cx, |view, _| view.evaluate_isolated(&script))
        .ok_or_else(|| "The page couldn't start.".to_string())?;
    let value = with_timeout(result, cx).await?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(error.to_string());
    }
    Ok(value.get("ok").cloned().unwrap_or(Value::Null))
}

/// The messages that `CONSOLE_READER` took, one per line.
pub(crate) fn console_lines(taken: &Value) -> Vec<String> {
    let mut lines = taken["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            format!(
                "[{}] {}",
                entry["level"].as_str().unwrap_or("log"),
                entry["text"].as_str().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>();
    if let Some(dropped) = taken["dropped"].as_u64().filter(|dropped| *dropped > 0) {
        lines.insert(0, format!("({dropped} older messages were dropped.)"));
    }
    lines
}

async fn with_timeout(result: browser::ScriptResult, cx: &mut AsyncApp) -> Result<Value, String> {
    let timeout = cx.background_executor().timer(SCRIPT_TIMEOUT);
    futures::select_biased! {
        value = result.fuse() => value
            .map_err(|_| "The page closed.".to_string())?
            .map_err(|error| format!("The page didn't answer: {error:#}")),
        _ = timeout.fuse() => Err("The page didn't answer in time.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_a_scheme_and_local_ones_are_known() {
        assert_eq!(
            normalize_url("localhost:3000").unwrap(),
            "http://localhost:3000/"
        );
        assert_eq!(
            normalize_url("example.com/a").unwrap(),
            "https://example.com/a"
        );
        assert_eq!(
            normalize_url("https://example.com").unwrap(),
            "https://example.com/"
        );
        assert!(normalize_url("javascript:alert(1)").is_err());

        let local = |url: &str| is_local(&url::Url::parse(url).unwrap());
        assert!(local("http://localhost:3000/"));
        assert!(local("http://app.localhost/"));
        assert!(local("http://127.0.0.1:8080/"));
        assert!(local("http://[::1]/"));
        assert!(local("file:///tmp/index.html"));
        assert!(!local("https://example.com/"));
        assert!(!local("http://localhost.example.com/"));
    }

    #[test]
    fn every_tool_has_an_object_schema() {
        for tool in tools() {
            assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
            assert!(tool.name.starts_with("browser_"));
        }
    }
}
