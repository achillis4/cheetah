use std::process::ExitStatus;

use anyhow::{Context as _, Result};
use collections::HashSet;
use futures::{FutureExt as _, future::LocalBoxFuture};
use gpui::{AppContext, AsyncWindowContext, Context, Entity, Task, TaskExt, WeakEntity};
use i18n::t;
use language::Buffer;
use project::{TaskSourceKind, WorktreeId};
use remote::ConnectionState;
use task::{
    DebugScenario, DependsOrder, ResolvedTask, SaveStrategy, SharedTaskContext, SpawnInTerminal,
    TaskContext, TaskHook, TaskTemplate, TaskVariables, VariableName,
};
use ui::Window;
use util::{ResultExt as _, TryFutureExt};

use crate::{SaveIntent, Toast, Workspace, notifications::NotificationId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledTaskResult {
    Success,
    Failure,
    SpawnFailed,
    Cancelled,
}

type TaskCompletionHandler = Box<dyn FnOnce(ScheduledTaskResult, &mut AsyncWindowContext)>;

impl Workspace {
    pub fn schedule_task(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        task_to_resolve: &TaskTemplate,
        task_cx: &TaskContext,
        omit_history: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.project.read(cx).remote_connection_state(cx) {
            None | Some(ConnectionState::Connected) => {}
            Some(
                ConnectionState::Connecting
                | ConnectionState::Disconnected
                | ConnectionState::HeartbeatMissed
                | ConnectionState::Reconnecting,
            ) => {
                log::warn!("Cannot schedule tasks when disconnected from a remote host");
                return;
            }
        }

        if let Some(spawn_in_terminal) =
            task_to_resolve.resolve_task(&task_source_kind.to_id_base(), task_cx)
        {
            self.schedule_resolved_task(
                task_source_kind,
                spawn_in_terminal,
                omit_history,
                window,
                cx,
            );
        }
    }

    pub fn schedule_resolved_task(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        self.schedule_resolved_task_internal(
            task_source_kind,
            resolved_task,
            omit_history,
            None,
            window,
            cx,
        );
    }

    pub fn schedule_resolved_task_with_completion(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        on_complete: impl FnOnce(ScheduledTaskResult, &mut AsyncWindowContext) + 'static,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        self.schedule_resolved_task_internal(
            task_source_kind,
            resolved_task,
            omit_history,
            Some(Box::new(on_complete)),
            window,
            cx,
        );
    }

    fn schedule_resolved_task_internal(
        self: &mut Workspace,
        task_source_kind: TaskSourceKind,
        resolved_task: ResolvedTask,
        omit_history: bool,
        on_complete: Option<TaskCompletionHandler>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let spawn_in_terminal = resolved_task.resolved.clone();
        let template = resolved_task.original_task().clone();
        let task_context = resolved_task.context().clone();
        let worktree_id = match &task_source_kind {
            TaskSourceKind::Worktree { id, .. } => Some(*id),
            _ => None,
        };
        if !omit_history {
            if let Some(debugger_provider) = self.debugger_provider.as_ref() {
                debugger_provider.task_scheduled(cx);
            }

            self.project().update(cx, |project, cx| {
                if let Some(task_inventory) =
                    project.task_store().read(cx).task_inventory().cloned()
                {
                    task_inventory.update(cx, |inventory, _| {
                        inventory.task_scheduled(task_source_kind, resolved_task);
                    })
                }
            });
        }

        if self.terminal_provider.is_some() {
            let task = cx.spawn_in(window, async move |workspace, cx| {
                if !template.depends_on.is_empty() {
                    let dependencies = Self::run_task_dependencies(
                        workspace.clone(),
                        template.clone(),
                        task_context,
                        worktree_id,
                        vec![template.label.clone()],
                        cx.clone(),
                    )
                    .await;
                    // A task without a command only groups the tasks it depends on.
                    let only_dependencies = template.command.trim().is_empty();
                    let result = match dependencies {
                        Ok(()) if only_dependencies => Some(ScheduledTaskResult::Success),
                        Ok(()) => None,
                        Err(error) => {
                            Self::show_task_error(&workspace, &error, cx);
                            Some(ScheduledTaskResult::SpawnFailed)
                        }
                    };
                    if let Some(result) = result {
                        if let Some(on_complete) = on_complete {
                            on_complete(result, cx);
                        }
                        return;
                    }
                }

                Self::save_for_task(&workspace, spawn_in_terminal.save, cx).await;

                let spawn_task = workspace.update_in(cx, |workspace, window, cx| {
                    workspace
                        .terminal_provider
                        .as_ref()
                        .map(|terminal_provider| {
                            terminal_provider.spawn(spawn_in_terminal, window, cx)
                        })
                });
                if let Some(spawn_task) = spawn_task.ok().flatten() {
                    let res = cx.background_spawn(spawn_task).await;
                    let result = match res {
                        Some(Ok(status)) => {
                            if status.success() {
                                log::debug!("Task spawn succeeded");
                                ScheduledTaskResult::Success
                            } else {
                                log::debug!("Task spawn failed, code: {:?}", status.code());
                                ScheduledTaskResult::Failure
                            }
                        }
                        Some(Err(e)) => {
                            log::error!("Task spawn failed: {e:#}");
                            Self::show_task_error(&workspace, &e, cx);
                            ScheduledTaskResult::SpawnFailed
                        }
                        None => {
                            log::debug!("Task spawn got cancelled");
                            ScheduledTaskResult::Cancelled
                        }
                    };
                    if let Some(on_complete) = on_complete {
                        on_complete(result, cx);
                    }
                } else if let Some(on_complete) = on_complete {
                    on_complete(ScheduledTaskResult::Cancelled, cx);
                }
            });
            self.scheduled_tasks.push(task);
        }
    }

    fn show_task_error(
        workspace: &WeakEntity<Self>,
        error: &anyhow::Error,
        cx: &mut AsyncWindowContext,
    ) {
        workspace
            .update(cx, |workspace, cx| {
                let id = NotificationId::unique::<ResolvedTask>();
                let message = t!("Task spawn failed: {error}", error = format!("{error:#}"));
                workspace.show_toast(Toast::new(id, message.to_string()), cx);
            })
            .log_err();
    }

    /// Runs the tasks that `template` depends on, then `template` itself, and returns once
    /// they have succeeded or, for background tasks, are ready.
    pub fn run_task_and_dependencies(
        workspace: WeakEntity<Self>,
        template: TaskTemplate,
        task_context: TaskContext,
        worktree_id: Option<WorktreeId>,
        ancestors: Vec<String>,
        mut cx: AsyncWindowContext,
    ) -> LocalBoxFuture<'static, anyhow::Result<()>> {
        async move {
            if !template.depends_on.is_empty() {
                Self::run_task_dependencies(
                    workspace.clone(),
                    template.clone(),
                    task_context.clone(),
                    worktree_id,
                    ancestors,
                    cx.clone(),
                )
                .await?;
            }
            if template.command.trim().is_empty() {
                return Ok(());
            }
            let task = template
                .resolve_task("dependency", &task_context)
                .with_context(|| {
                    t!(
                        "Couldn't resolve the variables of the task “{label}”",
                        label = template.label
                    )
                })?;
            Self::save_for_task(&workspace, task.resolved.save, &mut cx).await;
            let status = workspace.update_in(&mut cx, |workspace, window, cx| {
                workspace.spawn_in_terminal(task.resolved, window, cx)
            })?;
            let status = status.await.transpose()?;
            anyhow::ensure!(
                status.is_some_and(|status| status.success()),
                "{}",
                t!("The task “{label}” failed", label = template.label)
            );
            Ok(())
        }
        .boxed_local()
    }

    /// Runs the task of `label`, as `preLaunchTask` and `postDebugTask` name one.
    pub fn run_task_by_label(
        workspace: WeakEntity<Self>,
        label: String,
        task_context: TaskContext,
        worktree_id: Option<WorktreeId>,
        cx: AsyncWindowContext,
    ) -> LocalBoxFuture<'static, anyhow::Result<()>> {
        let template = TaskTemplate {
            label: String::new(),
            depends_on: vec![label],
            ..TaskTemplate::default()
        };
        Self::run_task_and_dependencies(
            workspace,
            template,
            task_context,
            worktree_id,
            Vec::new(),
            cx,
        )
    }

    async fn run_task_dependencies(
        workspace: WeakEntity<Self>,
        template: TaskTemplate,
        task_context: TaskContext,
        worktree_id: Option<WorktreeId>,
        ancestors: Vec<String>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<()> {
        let mut dependencies = Vec::new();
        for label in &template.depends_on {
            anyhow::ensure!(
                !ancestors.contains(label),
                "{}",
                t!("The task “{label}” depends on itself", label = label)
            );
            let dependency = workspace
                .update(&mut cx, |workspace, cx| {
                    let inventory = workspace
                        .project()
                        .read(cx)
                        .task_store()
                        .read(cx)
                        .task_inventory()?;
                    Some(
                        inventory
                            .read(cx)
                            .task_template_by_label(None, worktree_id, label, cx),
                    )
                })?
                .with_context(|| t!("Couldn't find the task “{label}”", label = label))?
                .await
                .with_context(|| t!("Couldn't find the task “{label}”", label = label))?;
            let mut ancestors = ancestors.clone();
            ancestors.push(label.clone());
            dependencies.push(Self::run_task_and_dependencies(
                workspace.clone(),
                dependency,
                task_context.clone(),
                worktree_id,
                ancestors,
                cx.clone(),
            ));
        }
        match template.depends_order {
            DependsOrder::Parallel => {
                futures::future::try_join_all(dependencies).await?;
            }
            DependsOrder::Sequence => {
                for dependency in dependencies {
                    dependency.await?;
                }
            }
        }
        Ok(())
    }

    pub async fn save_for_task(
        workspace: &WeakEntity<Self>,
        save_strategy: SaveStrategy,
        cx: &mut AsyncWindowContext,
    ) {
        let save_action = match save_strategy {
            SaveStrategy::All => {
                let save_all = workspace.update_in(cx, |workspace, window, cx| {
                    let task = workspace.save_all_internal(
                        SaveIntent::SaveAll,
                        true,
                        Vec::new(),
                        window,
                        cx,
                    );
                    cx.background_spawn(async { task.await.map(|_| ()) })
                });
                save_all.ok()
            }
            SaveStrategy::Current => {
                let save_current = workspace.update_in(cx, |workspace, window, cx| {
                    workspace.save_active_item(SaveIntent::SaveAll, window, cx)
                });
                save_current.ok()
            }
            SaveStrategy::None => None,
        };
        if let Some(save_action) = save_action {
            save_action.log_err().await;
        }
    }

    pub fn start_debug_session(
        &mut self,
        scenario: DebugScenario,
        task_context: SharedTaskContext,
        active_buffer: Option<Entity<Buffer>>,
        worktree_id: Option<WorktreeId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_tab_window() {
            self.run_in_main_window(cx, move |main, window, cx| {
                main.start_debug_session(
                    scenario,
                    task_context,
                    active_buffer,
                    worktree_id,
                    window,
                    cx,
                )
            });
            return;
        }
        if let Some(provider) = self.debugger_provider.as_mut() {
            provider.start_session(
                scenario,
                task_context,
                active_buffer,
                worktree_id,
                window,
                cx,
            )
        }
    }

    pub fn spawn_in_terminal(
        self: &mut Workspace,
        spawn_in_terminal: SpawnInTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Task<Option<Result<ExitStatus>>> {
        if self.is_tab_window() {
            let (spawned, task) = futures::channel::oneshot::channel();
            self.run_in_main_window(cx, move |main, window, cx| {
                spawned
                    .send(main.spawn_in_terminal(spawn_in_terminal, window, cx))
                    .ok();
            });
            return cx.spawn(async move |_, _| task.await.ok()?.await);
        }
        if let Some(terminal_provider) = self.terminal_provider.as_ref() {
            terminal_provider.spawn(spawn_in_terminal, window, cx)
        } else {
            Task::ready(None)
        }
    }

    pub fn run_create_worktree_tasks(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project().clone();
        let hooks = HashSet::from_iter([TaskHook::CreateWorktree]);

        let worktree_tasks: Vec<(WorktreeId, TaskContext, Vec<TaskTemplate>)> = {
            let project = project.read(cx);
            let task_store = project.task_store();
            let Some(inventory) = task_store.read(cx).task_inventory().cloned() else {
                return;
            };

            let git_store = project.git_store().read(cx);

            let mut worktree_tasks = Vec::new();
            for worktree in project.worktrees(cx) {
                let worktree = worktree.read(cx);
                let worktree_id = worktree.id();
                let worktree_abs_path = worktree.abs_path();

                let templates: Vec<TaskTemplate> = inventory
                    .read(cx)
                    .templates_with_hooks(&hooks, worktree_id)
                    .into_iter()
                    .map(|(_, template)| template)
                    .collect();

                if templates.is_empty() {
                    continue;
                }

                let mut task_variables = TaskVariables::default();
                task_variables.insert(
                    VariableName::WorktreeRoot,
                    worktree_abs_path.to_string_lossy().into_owned(),
                );

                if let Some(path) = git_store.original_repo_path_for_worktree(worktree_id, cx) {
                    task_variables.insert(
                        VariableName::MainGitWorktree,
                        path.to_string_lossy().into_owned(),
                    );
                }

                let task_context = TaskContext {
                    cwd: Some(worktree_abs_path.to_path_buf()),
                    task_variables,
                    project_env: Default::default(),
                };

                worktree_tasks.push((worktree_id, task_context, templates));
            }
            worktree_tasks
        };

        if worktree_tasks.is_empty() {
            return;
        }

        let task = cx.spawn_in(window, async move |workspace, cx| {
            let mut tasks = Vec::new();
            for (worktree_id, task_context, templates) in worktree_tasks {
                let id_base = format!("worktree_setup_{worktree_id}");

                tasks.push(cx.spawn({
                    let workspace = workspace.clone();
                    async move |cx| {
                        for task_template in templates {
                            let Some(resolved) =
                                task_template.resolve_task(&id_base, &task_context)
                            else {
                                continue;
                            };

                            let status = workspace.update_in(cx, |workspace, window, cx| {
                                workspace.spawn_in_terminal(resolved.resolved, window, cx)
                            })?;

                            if let Some(result) = status.await {
                                match result {
                                    Ok(exit_status) if !exit_status.success() => {
                                        log::error!(
                                            "Git worktree setup task failed with status: {:?}",
                                            exit_status.code()
                                        );
                                        break;
                                    }
                                    Err(error) => {
                                        log::error!("Git worktree setup task error: {error:#}");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        anyhow::Ok(())
                    }
                }));
            }

            futures::future::join_all(tasks).await;
            anyhow::Ok(())
        });
        task.detach_and_log_err(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TerminalProvider,
        item::test::{TestItem, TestProjectItem},
        register_serializable_item,
    };
    use gpui::{App, TestAppContext};
    use parking_lot::Mutex;
    use project::{FakeFs, Project, TaskSourceKind};
    use serde_json::json;
    use std::sync::Arc;
    use task::TaskTemplate;

    /// The status of a process that exited with code 1.
    fn failed_status() -> ExitStatus {
        #[cfg(unix)]
        // A Unix wait status holds the exit code in its second byte.
        return std::os::unix::process::ExitStatusExt::from_raw(1 << 8);
        #[cfg(windows)]
        return std::os::windows::process::ExitStatusExt::from_raw(1);
    }

    /// Records the commands it is asked to run; the command `fail` fails.
    struct RecordingTerminalProvider {
        commands: Arc<Mutex<Vec<String>>>,
    }

    impl TerminalProvider for RecordingTerminalProvider {
        fn spawn(
            &self,
            task: SpawnInTerminal,
            _window: &mut Window,
            cx: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            let command = task.command.unwrap_or_default();
            self.commands.lock().push(command.clone());
            cx.spawn(async move |_| {
                let status = if command == "fail" {
                    failed_status()
                } else {
                    ExitStatus::default()
                };
                Some(Ok(status))
            })
        }
    }

    async fn run_task_with_dependencies(
        label: &str,
        cx: &mut TestAppContext,
    ) -> (Vec<String>, Option<ScheduledTaskResult>) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let tasks = json!([
            { "label": "install", "command": "install" },
            { "label": "build", "command": "build", "depends_on": ["install"] },
            { "label": "lint", "command": "lint" },
            { "label": "all", "depends_on": ["build", "lint"], "depends_order": "sequence" },
            { "label": "serve", "command": "serve", "depends_on": ["all"] },
            { "label": "broken", "command": "fail" },
            { "label": "after broken", "command": "never", "depends_on": ["broken"] },
            { "label": "cycle a", "command": "never", "depends_on": ["cycle b"] },
            { "label": "cycle b", "command": "never", "depends_on": ["cycle a"] },
        ]);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({ ".cheetah": { "tasks.json": tasks.to_string() } }),
        )
        .await;
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        cx.run_until_parked();

        let commands = Arc::new(Mutex::new(Vec::new()));
        let result = Arc::new(Mutex::new(None));
        let worktree_id = project
            .read_with(cx, |project, cx| {
                project
                    .worktrees(cx)
                    .next()
                    .map(|worktree| worktree.read(cx).id())
            })
            .expect("the project has a worktree");
        let template = workspace.update(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .task_store()
                .read(cx)
                .task_inventory()
                .expect("a local project has a task inventory")
                .read(cx)
                .task_template_by_label(None, Some(worktree_id), label, cx)
        });
        let task = template
            .await
            .expect("the task is in tasks.json")
            .resolve_task("test", &TaskContext::default())
            .expect("the task resolves");
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.set_terminal_provider(RecordingTerminalProvider {
                commands: commands.clone(),
            });
            workspace.schedule_resolved_task_with_completion(
                TaskSourceKind::Worktree {
                    id: worktree_id,
                    directory_in_worktree: util::rel_path::rel_path(".cheetah").into(),
                    id_base: "test".into(),
                },
                task,
                false,
                {
                    let result = result.clone();
                    move |outcome, _| *result.lock() = Some(outcome)
                },
                window,
                cx,
            );
        });
        cx.run_until_parked();
        let commands = commands.lock().clone();
        let result = *result.lock();
        (commands, result)
    }

    #[gpui::test]
    async fn test_dependencies_run_first_and_in_order(cx: &mut TestAppContext) {
        let (commands, result) = run_task_with_dependencies("serve", cx).await;
        assert_eq!(commands, ["install", "build", "lint", "serve"]);
        assert_eq!(result, Some(ScheduledTaskResult::Success));
    }

    #[gpui::test]
    async fn test_a_task_of_only_dependencies_runs_no_command(cx: &mut TestAppContext) {
        let (commands, result) = run_task_with_dependencies("all", cx).await;
        assert_eq!(commands, ["install", "build", "lint"]);
        assert_eq!(result, Some(ScheduledTaskResult::Success));
    }

    #[gpui::test]
    async fn test_a_failed_dependency_stops_the_task(cx: &mut TestAppContext) {
        let (commands, result) = run_task_with_dependencies("after broken", cx).await;
        assert_eq!(commands, ["fail"]);
        assert_eq!(result, Some(ScheduledTaskResult::SpawnFailed));
    }

    #[gpui::test]
    async fn test_tasks_that_depend_on_each_other_do_not_run(cx: &mut TestAppContext) {
        let (commands, result) = run_task_with_dependencies("cycle a", cx).await;
        assert!(commands.is_empty(), "ran {commands:?}");
        assert_eq!(result, Some(ScheduledTaskResult::SpawnFailed));
    }

    struct Fixture {
        workspace: Entity<Workspace>,
        item: Entity<TestItem>,
        task: ResolvedTask,
        dirty_before_spawn: Arc<Mutex<Option<bool>>>,
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_all(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::All).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(false));
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_current(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        // Add a second inactive dirty item
        let inactive = add_test_item(&fixture.workspace, "file2.txt", false, cx);
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        // The active item (fixture.item) should be saved
        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(false));
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
        // The inactive item should not be saved
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_save_none(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*fixture.dirty_before_spawn.lock(), Some(true));
        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_schedule_resolved_task_with_completion_reports_success(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let task_result = Arc::new(Mutex::new(None));
        fixture.workspace.update_in(cx, |workspace, window, cx| {
            workspace.schedule_resolved_task_with_completion(
                TaskSourceKind::UserInput,
                fixture.task,
                false,
                {
                    let task_result = task_result.clone();
                    move |result, _| {
                        *task_result.lock() = Some(result);
                    }
                },
                window,
                cx,
            );
        });
        cx.executor().run_until_parked();

        assert_eq!(*task_result.lock(), Some(ScheduledTaskResult::Success));
    }

    async fn create_fixture(
        cx: &mut TestAppContext,
        save_strategy: SaveStrategy,
    ) -> (Fixture, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            register_serializable_item::<TestItem>(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree("/root", json!({ "file.txt": "dirty" }))
            .await;
        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));

        // Add a dirty item to the workspace
        let item = add_test_item(&workspace, "file.txt", true, cx);

        let template = TaskTemplate {
            label: "test".to_string(),
            command: "echo".to_string(),
            save: save_strategy,
            ..Default::default()
        };
        let task = template
            .resolve_task("test", &task::TaskContext::default())
            .unwrap();
        let dirty_before_spawn: Arc<Mutex<Option<bool>>> = Arc::default();
        let terminal_provider = Box::new(TestTerminalProvider {
            item: item.clone(),
            dirty_before_spawn: dirty_before_spawn.clone(),
        });
        workspace.update(cx, |workspace, _| {
            workspace.terminal_provider = Some(terminal_provider);
        });
        let fixture = Fixture {
            workspace,
            item,
            task,
            dirty_before_spawn,
        };
        (fixture, cx)
    }

    fn add_test_item(
        workspace: &Entity<Workspace>,
        name: &str,
        active: bool,
        cx: &mut gpui::VisualTestContext,
    ) -> Entity<TestItem> {
        let item = cx.new(|cx| {
            TestItem::new(cx)
                .with_dirty(true)
                .with_project_items(&[TestProjectItem::new(1, name, cx)])
        });
        workspace.update_in(cx, |workspace, window, cx| {
            let pane = workspace.active_pane().clone();
            workspace.add_item(pane, Box::new(item.clone()), None, true, active, window, cx);
        });
        item
    }

    #[gpui::test]
    async fn test_save_for_task_all(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::All).await;
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::All, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_save_for_task_none(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::None).await;
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::None, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
    }

    #[gpui::test]
    async fn test_save_for_task_current(cx: &mut TestAppContext) {
        let (fixture, cx) = create_fixture(cx, SaveStrategy::Current).await;
        let inactive = add_test_item(&fixture.workspace, "file2.txt", false, cx);
        let workspace = fixture.workspace.downgrade();
        cx.run_until_parked();

        assert!(cx.read(|cx| fixture.item.read(cx).is_dirty));
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
        fixture.workspace.update_in(cx, |_workspace, window, cx| {
            cx.spawn_in(window, {
                let workspace = workspace.clone();
                async move |_this, cx| {
                    Workspace::save_for_task(&workspace, SaveStrategy::Current, cx).await;
                }
            })
            .detach();
        });
        cx.run_until_parked();
        assert!(cx.read(|cx| !fixture.item.read(cx).is_dirty));
        assert!(cx.read(|cx| inactive.read(cx).is_dirty));
    }

    struct TestTerminalProvider {
        item: Entity<TestItem>,
        dirty_before_spawn: Arc<Mutex<Option<bool>>>,
    }

    impl TerminalProvider for TestTerminalProvider {
        fn spawn(
            &self,
            _task: task::SpawnInTerminal,
            _window: &mut ui::Window,
            cx: &mut App,
        ) -> Task<Option<Result<ExitStatus>>> {
            *self.dirty_before_spawn.lock() = Some(cx.read_entity(&self.item, |e, _| e.is_dirty));
            Task::ready(Some(Ok(ExitStatus::default())))
        }
    }
}
