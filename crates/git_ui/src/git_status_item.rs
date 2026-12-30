use git::repository::{UpstreamTracking, UpstreamTrackingStatus};
use gpui::{App, Context, Entity, Subscription, WeakEntity, Window};
use i18n::t;
use project::{Project, git_store::GitStoreEvent};
use settings::Settings as _;
use ui::{PopoverMenu, Tooltip, prelude::*};
use workspace::{HideStatusItem, StatusBarSettings, StatusItemView, Workspace, item::ItemHandle};

/// Shows the current branch in the status bar, and how far it is from its upstream.
pub struct GitStatusItem {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    _git_store_subscription: Subscription,
}

impl GitStatusItem {
    pub fn new(workspace: &Workspace, cx: &mut Context<Self>) -> Self {
        let project = workspace.project().clone();
        let git_store = project.read(cx).git_store().clone();
        Self {
            workspace: workspace.weak_handle(),
            project,
            _git_store_subscription: cx.subscribe(&git_store, |_, _, event, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryUpdated(_, _, true)
                | GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryRemoved(_) => cx.notify(),
                _ => {}
            }),
        }
    }
}

impl Render for GitStatusItem {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).git_branch_button {
            return div().hidden();
        }
        let project = self.project.read(cx);
        let Some(repository) = project.active_repository(cx) else {
            return div().hidden();
        };
        let can_sync = !project.is_read_only(cx);

        let snapshot = repository.read(cx);
        let branch = snapshot.branch.as_ref();
        let (icon, name) = match (branch, &snapshot.head_commit) {
            (Some(branch), _) => (IconName::GitBranch, branch.name().to_string()),
            (None, Some(commit)) => (IconName::GitCommit, commit.short_sha().to_string()),
            (None, None) => return div().hidden(),
        };
        let tracking = branch.map(|branch| {
            branch
                .upstream
                .as_ref()
                .map_or(UpstreamTracking::Gone, |upstream| upstream.tracking)
        });

        let workspace = self.workspace.clone();
        h_flex()
            .child(
                PopoverMenu::new("status-bar-branch-menu")
                    .menu(move |window, cx| {
                        git_ui_core::build_branch_picker(
                            workspace.clone(),
                            Some(repository.clone()),
                            window,
                            cx,
                        )
                    })
                    .trigger_with_tooltip(
                        Button::new("status-bar-branch", name)
                            .label_size(LabelSize::Small)
                            .truncate(true)
                            .tab_index(0isize)
                            .start_icon(Icon::new(icon).size(IconSize::Small).color(Color::Muted)),
                        |_window, cx| {
                            Tooltip::for_action(t!("Branch & Stash"), &wu_actions::git::Branch, cx)
                        },
                    )
                    .anchor(gpui::Anchor::BottomLeft),
            )
            .children(
                tracking
                    .filter(|_| can_sync)
                    .map(|tracking| div().flex_none().child(render_sync_button(tracking))),
            )
    }
}

fn render_sync_button(tracking: UpstreamTracking) -> AnyElement {
    match tracking {
        UpstreamTracking::Gone => IconButton::new("status-bar-publish", IconName::ArrowUp)
            .icon_size(IconSize::Small)
            .tab_index(0isize)
            .tooltip(|_window, cx| {
                Tooltip::for_action(t!("Publish branch to remote"), &git::Push, cx)
            })
            .on_click(|_, window, cx| window.dispatch_action(Box::new(git::Push), cx))
            .into_any_element(),
        UpstreamTracking::Tracked(UpstreamTrackingStatus { ahead, behind }) => {
            let label = if ahead == 0 && behind == 0 {
                String::new()
            } else {
                format!("{behind}↓ {ahead}↑")
            };
            Button::new("status-bar-sync", label)
                .label_size(LabelSize::Small)
                .tab_index(0isize)
                .start_icon(
                    Icon::new(IconName::ArrowCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .tooltip(move |_window, cx| {
                    Tooltip::with_meta(
                        t!("Pull, then Push"),
                        Some(&git::Sync),
                        t!(
                            "{behind} to pull, {ahead} to push",
                            behind = behind,
                            ahead = ahead
                        ),
                        cx,
                    )
                })
                .on_click(|_, window, cx| window.dispatch_action(Box::new(git::Sync), cx))
                .into_any_element()
        }
    }
}

impl StatusItemView for GitStatusItem {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .git_branch_button = Some(false);
        }))
    }
}
