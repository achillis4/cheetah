//! Extensions' walkthroughs: a page of steps, each ticked off once it has been done.

use std::sync::Arc;

use collections::HashSet;
use db::kvp::KeyValueStore;
use extension::{ExtensionManifest, WalkthroughDoneWhen, WalkthroughManifestEntry};
use gpui::{
    Action, App, Entity, EventEmitter, FocusHandle, Focusable, Subscription, TaskExt as _,
    prelude::*,
};
use i18n::t;
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::SettingsStore;
use ui::prelude::*;
use workspace::{Workspace, item::Item};

use crate::{ExtensionUi, RunCommand};

/// Shows a walkthrough that an extension declares.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = extension_ui)]
#[serde(deny_unknown_fields)]
pub struct OpenWalkthrough {
    /// The extension's id.
    pub extension: String,
    /// The walkthrough's id in the extension's manifest.
    pub walkthrough: String,
}

fn progress_key(extension: &str, walkthrough: &str) -> String {
    format!("extension_walkthrough:{extension}:{walkthrough}")
}

/// The steps of a walkthrough that have been done, by index.
pub(crate) fn done_steps(extension: &str, walkthrough: &str, cx: &App) -> HashSet<usize> {
    KeyValueStore::global(cx)
        .read_kvp(&progress_key(extension, walkthrough))
        .ok()
        .flatten()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default()
}

fn set_done_steps(extension: &str, walkthrough: &str, done: HashSet<usize>, cx: &mut App) {
    let key = progress_key(extension, walkthrough);
    let store = KeyValueStore::global(cx);
    let mut done = done.into_iter().collect::<Vec<_>>();
    done.sort_unstable();
    cx.background_spawn(async move { store.write_kvp(key, serde_json::to_string(&done)?).await })
        .detach_and_log_err(cx);
    // Open walkthrough pages observe this and read the progress again.
    cx.update_global::<ExtensionUi, _>(|ui, _| {
        ui.walkthrough_progress += 1;
    });
}

/// Ticks off the steps that wait for the command that just ran.
pub(crate) fn command_ran(extension: &str, command: &str, cx: &mut App) {
    let Some(manifest) = cx
        .global::<ExtensionUi>()
        .extensions
        .get(extension)
        .map(|extension| extension.manifest.clone())
    else {
        return;
    };
    for (id, walkthrough) in &manifest.walkthroughs {
        let mut done = done_steps(extension, id, cx);
        let before = done.len();
        done.extend(
            walkthrough
                .steps
                .iter()
                .enumerate()
                .filter_map(|(index, step)| match &step.done_when {
                    Some(WalkthroughDoneWhen::Command(waits_for)) if waits_for == command => {
                        Some(index)
                    }
                    _ => None,
                }),
        );
        if done.len() != before {
            set_done_steps(extension, id, done, cx);
        }
    }
}

/// Whether the user's settings set the setting at a dotted path, such as `vim_mode`.
fn setting_is_set(path: &str, cx: &App) -> bool {
    let Some(settings) = cx
        .global::<SettingsStore>()
        .raw_user_settings()
        .and_then(|settings| serde_json::to_value(settings).ok())
    else {
        return false;
    };
    path.split('.')
        .try_fold(&settings, |value, key| value.get(key))
        .is_some_and(|value| !value.is_null() && *value != serde_json::Value::Bool(false))
}

pub(crate) fn open(
    workspace: &mut Workspace,
    action: &OpenWalkthrough,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let existing = workspace
        .items_of_type::<WalkthroughPage>(cx)
        .find(|page| page.read(cx).action == *action);
    if let Some(page) = existing {
        workspace.activate_item(&page, true, true, window, cx);
        return;
    }
    let Some(manifest) = cx
        .global::<ExtensionUi>()
        .extensions
        .get(action.extension.as_str())
        .map(|extension| extension.manifest.clone())
    else {
        return;
    };
    let Some(walkthrough) = manifest.walkthroughs.get(action.walkthrough.as_str()) else {
        return;
    };
    let page = cx.new(|cx| WalkthroughPage::new(action.clone(), &manifest, walkthrough, cx));
    workspace.add_item_to_active_pane(Box::new(page), None, true, window, cx);
}

/// The links the welcome page shows for the installed extensions' walkthroughs.
pub(crate) fn welcome_links<'a>(
    manifests: impl Iterator<Item = &'a Arc<ExtensionManifest>>,
) -> Vec<(SharedString, Box<dyn Action>)> {
    let mut links = manifests
        .flat_map(|manifest| {
            manifest.walkthroughs.iter().map(|(id, walkthrough)| {
                let title: SharedString =
                    format!("{}: {}", manifest.name, walkthrough.title).into();
                let action: Box<dyn Action> = Box::new(OpenWalkthrough {
                    extension: manifest.id.to_string(),
                    walkthrough: id.to_string(),
                });
                (title, action)
            })
        })
        .collect::<Vec<_>>();
    links.sort_by(|(left, _), (right, _)| left.cmp(right));
    links
}

pub(crate) struct WalkthroughPage {
    action: OpenWalkthrough,
    title: SharedString,
    description: Option<SharedString>,
    steps: Vec<Step>,
    focus_handle: FocusHandle,
    _subscriptions: [Subscription; 2],
}

struct Step {
    title: SharedString,
    description: Option<Entity<Markdown>>,
    done_when: Option<WalkthroughDoneWhen>,
}

impl WalkthroughPage {
    fn new(
        action: OpenWalkthrough,
        manifest: &ExtensionManifest,
        walkthrough: &WalkthroughManifestEntry,
        cx: &mut Context<Self>,
    ) -> Self {
        let steps = walkthrough
            .steps
            .iter()
            .map(|step| Step {
                title: step.title.clone().into(),
                description: step.description.clone().map(|description| {
                    cx.new(|cx| Markdown::new(description.into(), None, None, cx))
                }),
                done_when: step.done_when.clone(),
            })
            .collect();
        Self {
            action,
            title: format!("{}: {}", manifest.name, walkthrough.title).into(),
            description: walkthrough.description.clone().map(Into::into),
            steps,
            focus_handle: cx.focus_handle(),
            _subscriptions: [
                cx.observe_global::<ExtensionUi>(|_, cx| cx.notify()),
                cx.observe_global::<SettingsStore>(|_, cx| cx.notify()),
            ],
        }
    }

    fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut done = done_steps(&self.action.extension, &self.action.walkthrough, cx);
        if !done.remove(&index) {
            done.insert(index);
        }
        set_done_steps(&self.action.extension, &self.action.walkthrough, done, cx);
    }
}

impl Render for WalkthroughPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let done = done_steps(&self.action.extension, &self.action.walkthrough, cx);
        let style = MarkdownStyle::themed(markdown::MarkdownFont::Editor, window, cx);
        let steps = self
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let is_done = done.contains(&index)
                    || matches!(&step.done_when, Some(WalkthroughDoneWhen::Setting(path))
                        if setting_is_set(path, cx));
                let run = match &step.done_when {
                    Some(WalkthroughDoneWhen::Command(command)) => Some(
                        Button::new(("walkthrough-run", index), t!("Run"))
                            .style(ButtonStyle::Filled)
                            .on_click({
                                let command = RunCommand {
                                    extension: self.action.extension.clone(),
                                    command: command.clone(),
                                    args: None,
                                };
                                move |_, window, cx| {
                                    window.dispatch_action(Box::new(command.clone()), cx)
                                }
                            }),
                    ),
                    Some(WalkthroughDoneWhen::Setting(_)) => Some(
                        Button::new(("walkthrough-settings", index), t!("Open Settings"))
                            .style(ButtonStyle::Filled)
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(wu_actions::OpenSettings), cx)
                            }),
                    ),
                    None => None,
                };
                h_flex()
                    .items_start()
                    .gap_3()
                    .child(
                        IconButton::new(
                            ("walkthrough-done", index),
                            if is_done {
                                IconName::Check
                            } else {
                                IconName::Circle
                            },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(index, cx))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .gap_1()
                            .child(Label::new(step.title.clone()))
                            .children(step.description.clone().map(|description| {
                                MarkdownElement::new(description, style.clone())
                            }))
                            .children(run.map(|run| h_flex().child(run))),
                    )
            })
            .collect::<Vec<_>>();
        v_flex()
            .id("extension-walkthrough")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_y_scroll()
            .bg(cx.theme().colors().editor_background)
            .p_8()
            .items_center()
            .child(
                v_flex()
                    .w_full()
                    .max_w(rems(40.))
                    .gap_4()
                    .child(Headline::new(self.title.clone()))
                    .children(
                        self.description
                            .clone()
                            .map(|description| Label::new(description).color(Color::Muted)),
                    )
                    .children(steps),
            )
    }
}

impl EventEmitter<()> for WalkthroughPage {}

impl Focusable for WalkthroughPage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for WalkthroughPage {
    type Event = ();

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title.clone()
    }
}
