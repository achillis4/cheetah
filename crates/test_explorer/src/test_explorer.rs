//! A panel that lists a project's Rust and Python tests, runs and debugs them, and shows
//! coverage from an lcov report.

mod results;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use collections::HashSet;
use editor::{Editor, RowHighlightOptions};
use gpui::{
    Action, App, Entity, EventEmitter, FocusHandle, Focusable, Pixels, Subscription, Task,
    TaskExt as _, WeakEntity, actions, prelude::*, uniform_list,
};
use i18n::{n, t};
use language::Point;
use project::trusted_worktrees::TrustedWorktrees;
use task::{DebugScenario, SharedTaskContext, TaskTemplate};
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, command::new_command};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use results::{Coverage, Framework, Outcome, TestResult};

actions!(
    test_explorer,
    [
        /// Shows or hides the test panel.
        ToggleFocus,
        /// Lists the project's tests again.
        RefreshTests,
        /// Runs every listed test.
        RunAllTests,
        /// Runs the tests that failed the last time.
        RerunFailedTests,
        /// Reads an lcov report and marks the lines it covers, or takes the marks away.
        ToggleCoverage,
    ]
);

/// Where test tools leave their lcov reports.
const COVERAGE_REPORTS: [&str; 4] = [
    "lcov.info",
    "coverage/lcov.info",
    "target/lcov.info",
    "target/llvm-cov/lcov.info",
];

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<TestPanel>(window, cx);
        });
    })
    .detach();
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Test {
    framework: Framework,
    /// A libtest name, or a pytest node id.
    name: String,
}

impl Test {
    /// The module or file, which rows are grouped by, and the test's name in it.
    fn split(&self) -> (&str, &str) {
        match self.framework {
            Framework::Cargo => self.name.rsplit_once("::").unwrap_or(("", &self.name)),
            Framework::Pytest => self.name.split_once("::").unwrap_or(("", &self.name)),
        }
    }
}

enum Row {
    Group(Framework, String),
    Test(usize),
    Coverage(PathBuf, u32),
}

pub struct TestPanel {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    tests: Vec<Test>,
    results: BTreeMap<String, TestResult>,
    running: HashSet<String>,
    selected: Option<usize>,
    status: Option<SharedString>,
    coverage: Option<Arc<Coverage>>,
    listed: bool,
    listing: Task<()>,
    run: Task<()>,
    _workspace_events: Subscription,
}

struct CoveredLines;
struct MissedLines;

/// Runs a program in the project and returns what it printed, and whether it succeeded.
async fn output_of(
    program: &str,
    arguments: &[String],
    root: &Path,
) -> Result<(String, String, bool)> {
    let output = new_command(program)
        .args(arguments)
        .current_dir(root)
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("couldn't run {program}"))?;
    Ok((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.success(),
    ))
}

/// The project's virtual environment has its own pytest.
fn python(root: &Path) -> String {
    let local = root.join(if cfg!(windows) {
        ".venv/Scripts/python.exe"
    } else {
        ".venv/bin/python"
    });
    if local.exists() {
        local.to_string_lossy().into_owned()
    } else if cfg!(windows) {
        "python".into()
    } else {
        "python3".into()
    }
}

fn frameworks(root: &Path) -> Vec<Framework> {
    let has = |name: &str| root.join(name).exists();
    let mut frameworks = Vec::new();
    if has("Cargo.toml") {
        frameworks.push(Framework::Cargo);
    }
    if [
        "pytest.ini",
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "tox.ini",
        "conftest.py",
    ]
    .iter()
    .any(|name| has(name))
    {
        frameworks.push(Framework::Pytest);
    }
    frameworks
}

async fn list_tests(root: &Path) -> Result<Vec<Test>> {
    let mut tests = Vec::new();
    for framework in frameworks(root) {
        let names = match framework {
            Framework::Cargo => {
                let arguments = ["test", "--workspace", "--", "--list", "--format", "terse"]
                    .map(str::to_string);
                let (output, errors, succeeded) = output_of("cargo", &arguments, root).await?;
                anyhow::ensure!(succeeded, "{}", errors.trim());
                results::parse_cargo_list(&output)
            }
            Framework::Pytest => {
                let arguments = ["-m", "pytest", "--collect-only", "-q"].map(str::to_string);
                let (output, errors, succeeded) =
                    output_of(&python(root), &arguments, root).await?;
                let names = results::parse_pytest_list(&output);
                // A project may only look like a Python one.
                anyhow::ensure!(
                    succeeded || !names.is_empty() || frameworks(root).len() > 1,
                    "{} {}",
                    output.trim(),
                    errors.trim()
                );
                names
            }
        };
        tests.extend(names.into_iter().map(|name| Test { framework, name }));
    }
    Ok(tests)
}

async fn run_tests(
    root: &Path,
    framework: Framework,
    names: &[String],
    everything: bool,
) -> Result<BTreeMap<String, TestResult>> {
    match framework {
        Framework::Cargo => {
            let mut arguments = ["test", "--workspace", "--no-fail-fast", "--"]
                .map(str::to_string)
                .to_vec();
            if !everything {
                arguments.push("--exact".into());
                // A test asked for by itself runs even if it is marked to be ignored.
                if names.len() == 1 {
                    arguments.push("--include-ignored".into());
                }
                arguments.extend_from_slice(names);
            }
            let (output, errors, succeeded) = output_of("cargo", &arguments, root).await?;
            let mut results = results::parse_libtest(&output);
            anyhow::ensure!(succeeded || !results.is_empty(), "{}", errors.trim());
            results.retain(|name, _| names.contains(name));
            Ok(results)
        }
        Framework::Pytest => {
            let folder = tempfile::tempdir()?;
            let report = folder.path().join("report.xml");
            let mut arguments = vec![
                "-m".to_string(),
                "pytest".into(),
                "-q".into(),
                format!("--junitxml={}", report.display()),
            ];
            if !everything {
                arguments.extend_from_slice(names);
            }
            let (output, errors, _) = output_of(&python(root), &arguments, root).await?;
            let report = std::fs::read_to_string(&report)
                .with_context(|| format!("{} {}", output.trim(), errors.trim()))?;
            results::parse_junit(&report, names)
        }
    }
}

impl TestPanel {
    pub fn new(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let workspace_entity = cx.entity();
        let workspace_handle = workspace.weak_handle();
        cx.new(|cx| {
            // Files opened while coverage is shown are marked too.
            let workspace_events = cx.subscribe_in(
                &workspace_entity,
                window,
                |this: &mut Self, _, event, _, cx| {
                    if this.coverage.is_some()
                        && matches!(
                            event,
                            workspace::Event::ActiveItemChanged
                                | workspace::Event::ItemAdded { .. }
                        )
                    {
                        this.mark_editors(cx);
                    }
                },
            );
            Self {
                workspace: workspace_handle,
                focus_handle: cx.focus_handle(),
                tests: Vec::new(),
                results: BTreeMap::new(),
                running: HashSet::default(),
                selected: None,
                status: None,
                coverage: None,
                listed: false,
                listing: Task::ready(()),
                run: Task::ready(()),
                _workspace_events: workspace_events,
            }
        })
    }

    /// The project's first folder, on this machine.
    fn root(&self, cx: &App) -> Result<PathBuf> {
        let workspace = self.workspace.upgrade().context("the window is closing")?;
        let project = workspace.read(cx).project().read(cx);
        anyhow::ensure!(
            project.is_local(),
            "{}",
            t!("Tests can only be run in projects on this computer.")
        );
        // Listing and running tests both run the project's own code.
        anyhow::ensure!(
            !TrustedWorktrees::has_restricted_worktrees(&project.worktree_store(), cx),
            "{}",
            t!("Trust this project to find and run its tests.")
        );
        let worktree = project
            .visible_worktrees(cx)
            .next()
            .with_context(|| t!("Open a folder to see its tests."))?;
        Ok(worktree.read(cx).abs_path().to_path_buf())
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let root = match self.root(cx) {
            Ok(root) => root,
            Err(error) => {
                self.status = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        self.listed = true;
        self.status = Some(t!("Finding tests…"));
        let listed = cx.background_spawn(async move { list_tests(&root).await });
        self.listing = cx.spawn(async move |this, cx| {
            let listed = listed.await;
            this.update(cx, |this, cx| {
                match listed {
                    Ok(tests) => {
                        this.status = tests
                            .is_empty()
                            .then(|| t!("No Rust or Python tests were found."));
                        this.tests = tests;
                        this.selected = None;
                    }
                    Err(error) => this.status = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn run(&mut self, indices: Vec<usize>, cx: &mut Context<Self>) {
        if !self.running.is_empty() || indices.is_empty() {
            return;
        }
        let root = match self.root(cx) {
            Ok(root) => root,
            Err(error) => {
                self.status = Some(error.to_string().into());
                cx.notify();
                return;
            }
        };
        let everything = indices.len() == self.tests.len();
        let mut names = BTreeMap::<bool, Vec<String>>::new();
        for test in indices.iter().filter_map(|index| self.tests.get(*index)) {
            names
                .entry(test.framework == Framework::Pytest)
                .or_default()
                .push(test.name.clone());
            self.running.insert(test.name.clone());
            self.results.remove(&test.name);
        }
        self.status = Some(t!("Running {count} tests…", count = self.running.len()));
        let started = Instant::now();
        let run = cx.background_spawn(async move {
            let mut results = BTreeMap::new();
            for (is_pytest, names) in names {
                let framework = if is_pytest {
                    Framework::Pytest
                } else {
                    Framework::Cargo
                };
                results.extend(run_tests(&root, framework, &names, everything).await?);
            }
            anyhow::Ok(results)
        });
        self.run = cx.spawn(async move |this, cx| {
            let results = run.await;
            this.update(cx, |this, cx| {
                this.running.clear();
                match results {
                    Ok(results) => {
                        this.results.extend(results);
                        this.status = Some(this.summary(started.elapsed()));
                    }
                    Err(error) => this.status = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn summary(&self, elapsed: Duration) -> SharedString {
        let count = |outcome| {
            self.results
                .values()
                .filter(|result| result.outcome == outcome)
                .count()
        };
        t!(
            "{passed} passed, {failed} failed, {skipped} skipped in {seconds} s",
            passed = count(Outcome::Passed),
            failed = count(Outcome::Failed),
            skipped = count(Outcome::Skipped),
            seconds = format!("{:.1}", elapsed.as_secs_f64())
        )
    }

    fn run_all(&mut self, cx: &mut Context<Self>) {
        self.run((0..self.tests.len()).collect(), cx);
    }

    fn rerun_failed(&mut self, cx: &mut Context<Self>) {
        let failed = self
            .tests
            .iter()
            .enumerate()
            .filter(|(_, test)| {
                self.results
                    .get(&test.name)
                    .is_some_and(|result| result.outcome == Outcome::Failed)
            })
            .map(|(index, _)| index)
            .collect();
        self.run(failed, cx);
    }

    fn debug(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(test) = self.tests.get(index).cloned() else {
            return;
        };
        let Some(root) = self.root(cx).log_err() else {
            return;
        };
        let workspace = self.workspace.clone();
        let label: SharedString = format!("Debug {}", test.name).into();
        let cwd = root.to_string_lossy().into_owned();
        let scenario = match test.framework {
            Framework::Pytest => Task::ready(Some(DebugScenario {
                adapter: "Debugpy".into(),
                label,
                build: None,
                config: serde_json::json!({
                    "request": "launch",
                    "module": "pytest",
                    "args": [test.name, "-s"],
                    "cwd": cwd,
                }),
                tcp_connection: None,
            })),
            Framework::Cargo => {
                let build = TaskTemplate {
                    label: label.to_string(),
                    command: "cargo".into(),
                    args: [
                        "test",
                        "--workspace",
                        "--",
                        "--exact",
                        &test.name,
                        "--include-ignored",
                        "--nocapture",
                    ]
                    .map(str::to_string)
                    .to_vec(),
                    cwd: Some(cwd),
                    ..Default::default()
                };
                let locators = dap::DapRegistry::global(cx).locators();
                cx.background_spawn(async move {
                    let adapter = dap::adapters::DebugAdapterName("CodeLLDB".into());
                    for locator in locators.values() {
                        if let Some(scenario) =
                            locator.create_scenario(&build, &label, &adapter).await
                        {
                            return Some(scenario);
                        }
                    }
                    None
                })
            }
        };
        cx.spawn_in(window, async move |_, cx| {
            let scenario = scenario.await.context("no debugger can run this test")?;
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.start_debug_session(
                    scenario,
                    SharedTaskContext::default(),
                    None,
                    None,
                    window,
                    cx,
                );
            })
        })
        .detach_and_log_err(cx);
    }

    fn toggle_coverage(&mut self, cx: &mut Context<Self>) {
        if self.coverage.take().is_some() {
            self.mark_editors(cx);
            cx.notify();
            return;
        }
        let Some(root) = self.root(cx).log_err() else {
            return;
        };
        let report = COVERAGE_REPORTS.iter().find_map(|name| {
            let report = std::fs::read_to_string(root.join(name)).ok()?;
            Some(results::parse_lcov(&report, &root))
        });
        match report {
            Some(coverage) => {
                self.coverage = Some(Arc::new(coverage));
                self.mark_editors(cx);
            }
            None => {
                self.status = Some(t!(
                    "No lcov report found. Make one, such as with `cargo llvm-cov --lcov --output-path lcov.info`."
                ))
            }
        }
        cx.notify();
    }

    /// Colors the lines of open files by whether the report says they ran.
    fn mark_editors(&self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let coverage = self.coverage.clone();
        cx.defer(move |cx| {
            let editors = workspace
                .read(cx)
                .items_of_type::<Editor>(cx)
                .collect::<Vec<_>>();
            for editor in editors {
                mark_editor(&editor, coverage.as_deref(), cx);
            }
        });
    }

    fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut group = None;
        for (index, test) in self.tests.iter().enumerate() {
            let this_group = (test.framework, test.split().0);
            if group != Some(this_group) {
                group = Some(this_group);
                rows.push(Row::Group(test.framework, this_group.1.to_string()));
            }
            rows.push(Row::Test(index));
        }
        if let Some(coverage) = &self.coverage {
            rows.extend(
                coverage
                    .iter()
                    .map(|(file, lines)| Row::Coverage(file.clone(), results::percentage(lines))),
            );
        }
        rows
    }

    fn render_row(&self, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        match row {
            Row::Group(framework, name) => {
                let framework = *framework;
                let group = name.clone();
                let indices = self
                    .tests
                    .iter()
                    .enumerate()
                    .filter(|(_, test)| test.framework == framework && test.split().0 == group)
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                let label = if name.is_empty() {
                    match framework {
                        Framework::Cargo => "cargo".to_string(),
                        Framework::Pytest => "pytest".to_string(),
                    }
                } else {
                    name.clone()
                };
                h_flex()
                    .w_full()
                    .h_6()
                    .px_2()
                    .gap_1()
                    .justify_between()
                    .child(
                        Label::new(label.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!("run-group-{label}")),
                            IconName::PlayOutlined,
                        )
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text(t!("Run These Tests")))
                        .on_click(cx.listener(move |this, _, _, cx| this.run(indices.clone(), cx))),
                    )
                    .into_any_element()
            }
            Row::Test(index) => {
                let index = *index;
                let Some(test) = self.tests.get(index) else {
                    return div().into_any_element();
                };
                let result = self.results.get(&test.name);
                let (icon, color) = match result.map(|result| &result.outcome) {
                    _ if self.running.contains(&test.name) => (IconName::ArrowCircle, Color::Muted),
                    Some(Outcome::Passed) => (IconName::Check, Color::Success),
                    Some(Outcome::Failed) => (IconName::XCircle, Color::Error),
                    Some(Outcome::Skipped) => (IconName::Dash, Color::Muted),
                    None => (IconName::Circle, Color::Muted),
                };
                let duration = result
                    .and_then(|result| result.duration)
                    .map(|duration| format!("{} ms", duration.as_millis()));
                h_flex()
                    .id(("test", index))
                    .w_full()
                    .h_6()
                    .pl_4()
                    .pr_2()
                    .gap_1()
                    .when(self.selected == Some(index), |row| {
                        row.bg(cx.theme().colors().element_selected)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(index);
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(IconSize::XSmall).color(color))
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(test.split().1.to_string())
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
                    .children(duration.map(|duration| {
                        Label::new(duration)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                    }))
                    .child(
                        IconButton::new(("debug-test", index), IconName::Debug)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text(t!("Debug This Test")))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.debug(index, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new(("run-test", index), IconName::PlayOutlined)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text(t!("Run This Test")))
                            .on_click(cx.listener(move |this, _, _, cx| this.run(vec![index], cx))),
                    )
                    .into_any_element()
            }
            Row::Coverage(file, percentage) => h_flex()
                .w_full()
                .h_6()
                .px_2()
                .gap_2()
                .justify_between()
                .child(
                    Label::new(
                        file.file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    )
                    .size(LabelSize::Small)
                    .truncate(),
                )
                .child(
                    Label::new(format!("{percentage}%"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
        }
    }
}

fn mark_editor(editor: &Entity<Editor>, coverage: Option<&Coverage>, cx: &mut App) {
    editor.update(cx, |editor, cx| {
        editor.clear_row_highlights::<CoveredLines>();
        editor.clear_row_highlights::<MissedLines>();
        cx.notify();
        let Some(coverage) = coverage else {
            return;
        };
        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
            return;
        };
        let Some(lines) = buffer
            .read(cx)
            .file()
            .and_then(|file| file.as_local())
            .and_then(|file| coverage.get(&file.abs_path(cx)))
        else {
            return;
        };
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let options = RowHighlightOptions {
            autoscroll: false,
            include_gutter: true,
        };
        for (line, covered) in lines {
            let row = line.saturating_sub(1);
            if row > snapshot.max_point().row {
                continue;
            }
            // A range that ends where it starts covers no row.
            let end = Point::new(row + 1, 0).min(snapshot.max_point());
            let range = snapshot.anchor_before(Point::new(row, 0))..snapshot.anchor_before(end);
            if *covered {
                editor.highlight_rows::<CoveredLines>(
                    range,
                    |cx| cx.theme().status().created.opacity(0.12),
                    options,
                    cx,
                );
            } else {
                editor.highlight_rows::<MissedLines>(
                    range,
                    |cx| cx.theme().status().deleted.opacity(0.2),
                    options,
                    cx,
                );
            }
        }
    });
}

impl Render for TestPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows();
        let output = self
            .selected
            .and_then(|index| self.tests.get(index))
            .and_then(|test| self.results.get(&test.name))
            .filter(|result| !result.output.is_empty())
            .map(|result| result.output.clone());
        let button = |id: &'static str, icon, tooltip: SharedString| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(tooltip))
        };
        v_flex()
            .key_context("TestPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &RefreshTests, _, cx| this.refresh(cx)))
            .on_action(cx.listener(|this, _: &RunAllTests, _, cx| this.run_all(cx)))
            .on_action(cx.listener(|this, _: &RerunFailedTests, _, cx| this.rerun_failed(cx)))
            .on_action(cx.listener(|this, _: &ToggleCoverage, _, cx| this.toggle_coverage(cx)))
            .child(
                h_flex()
                    .p_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(div().flex_1().px_1().child(Label::new(t!("Tests"))))
                    .child(
                        button("refresh-tests", IconName::RotateCw, t!("Find Tests Again"))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(
                        button("run-all-tests", IconName::PlayFilled, t!("Run All Tests"))
                            .on_click(cx.listener(|this, _, _, cx| this.run_all(cx))),
                    )
                    .child(
                        button("rerun-failed", IconName::Warning, t!("Rerun Failed Tests"))
                            .on_click(cx.listener(|this, _, _, cx| this.rerun_failed(cx))),
                    )
                    .child(
                        button(
                            "toggle-coverage",
                            IconName::Eye,
                            t!("Show or Hide Coverage"),
                        )
                        .toggle_state(self.coverage.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_coverage(cx))),
                    ),
            )
            .children(self.status.clone().map(|status| {
                div()
                    .id("test-status")
                    .max_h_24()
                    .overflow_y_scroll()
                    .px_2()
                    .py_1()
                    .child(
                        Label::new(status)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
            }))
            .child(
                uniform_list(
                    "test-rows",
                    rows.len(),
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        let rows = this.rows();
                        rows.get(range)
                            .unwrap_or_default()
                            .iter()
                            .map(|row| this.render_row(row, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .flex_1(),
            )
            .children(output.map(|output| {
                div()
                    .id("test-output")
                    .max_h(rems(16.))
                    .overflow_scroll()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(Label::new(output).size(LabelSize::XSmall))
            }))
    }
}

impl EventEmitter<PanelEvent> for TestPanel {}

impl Focusable for TestPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for TestPanel {
    fn persistent_name() -> &'static str {
        "TestPanel"
    }

    fn panel_key() -> &'static str {
        "TestPanel"
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Left
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Listing compiles the tests, so it waits until the panel is wanted. The workspace is
        // being updated here, and finding the folder reads it.
        if active && !self.listed {
            cx.defer_in(window, |this, _, cx| {
                if !this.listed {
                    this.refresh(cx);
                }
            });
        }
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(320.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Check)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(n!("Tests"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        10
    }
}
