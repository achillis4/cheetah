use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use collections::{BTreeMap, HashSet};
use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Task};
use language::{
    Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSeverity, PointUtf16, Unclipped,
};
use lsp::NumberOrString;
use rpc::{TypedEnvelope, proto};
use task::{ProblemMatcher, ProblemSeverity};
use terminal::{TaskStatus, Terminal};
use util::{ResultExt as _, paths::normalize_path};

use crate::{
    LspStore, Project, ProjectPath,
    lsp_store::{DocumentDiagnostics, DocumentDiagnosticsUpdate},
};

/// How long to let a task's output gather before looking for problems in it.
const OUTPUT_DELAY: Duration = Duration::from_millis(500);

/// An error or a warning that a task printed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskProblem {
    pub path: ProjectPath,
    pub range: Range<PointUtf16>,
    pub severity: DiagnosticSeverity,
    pub code: Option<String>,
    pub source: Option<String>,
    pub message: String,
}

impl Project {
    /// Shows the problems that a task prints for as long as it runs.
    pub(crate) fn collect_task_problems(
        &mut self,
        terminal: &Entity<Terminal>,
        matchers: Vec<ProblemMatcher>,
        directory: Option<Arc<Path>>,
        cx: &mut Context<Self>,
    ) {
        enum Output {
            Changed,
            Last(String),
        }

        let (output_tx, mut output_rx) = mpsc::unbounded();
        cx.subscribe(terminal, move |_, terminal, event, cx| {
            let output = match event {
                terminal::Event::Wakeup => Output::Changed,
                // The terminal is gone by the time its output would be read.
                terminal::Event::CloseTerminal => Output::Last(terminal.read(cx).get_content()),
                _ => return,
            };
            // Fails once the task has finished and its problems are known.
            output_tx.unbounded_send(output).ok();
        })
        .detach();

        let terminal = terminal.downgrade();
        let matchers = Arc::new(matchers);
        cx.spawn(async move |project, cx| {
            let mut shown = None;
            let mut last_output = Some(String::new());
            loop {
                let (output, finished) = match last_output.take() {
                    Some(output) => (output, false),
                    None => {
                        let Some(mut output) = output_rx.next().await else {
                            break;
                        };
                        if matches!(output, Output::Changed) {
                            cx.background_executor().timer(OUTPUT_DELAY).await;
                        }
                        while let Ok(next) = output_rx.try_recv() {
                            output = next;
                        }
                        match output {
                            Output::Last(output) => (output, true),
                            Output::Changed => {
                                let Ok(output) = terminal.read_with(cx, |terminal, _| {
                                    (
                                        terminal.get_content(),
                                        terminal
                                            .task()
                                            .is_none_or(|task| task.status != TaskStatus::Running),
                                    )
                                }) else {
                                    continue;
                                };
                                output
                            }
                        }
                    }
                };
                let problems = cx
                    .background_spawn({
                        let matchers = matchers.clone();
                        async move {
                            matchers
                                .iter()
                                .map(|matcher| matcher.problems(&output))
                                .collect::<Vec<_>>()
                        }
                    })
                    .await;
                if shown.as_ref() != Some(&problems) {
                    let Ok(task) = project.update(cx, |project, cx| {
                        project.show_task_problems(&matchers, &problems, directory.as_deref(), cx)
                    }) else {
                        break;
                    };
                    task.await.log_err();
                    shown = Some(problems);
                }
                if finished {
                    break;
                }
            }
        })
        .detach();
    }

    fn show_task_problems(
        &mut self,
        matchers: &[ProblemMatcher],
        problems: &[Vec<task::Problem>],
        directory: Option<&Path>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let mut by_owner = BTreeMap::<&str, (bool, Vec<TaskProblem>)>::new();
        for (matcher, problems) in matchers.iter().zip(problems) {
            let (only_closed_files, found) = by_owner.entry(&matcher.owner).or_default();
            *only_closed_files = matcher.only_closed_files;
            found.extend(problems.iter().filter_map(|problem| {
                let directories = [matcher.directory.as_deref().map(Path::new), directory];
                let Some(path) = self.path_of_problem(&problem.file, &directories, cx) else {
                    log::info!(
                        "leaving out a problem in {}, outside the project",
                        problem.file
                    );
                    return None;
                };
                let (start, end) = (problem.range.start, problem.range.end);
                Some(TaskProblem {
                    path,
                    range: PointUtf16::new(start.0, start.1)..PointUtf16::new(end.0, end.1),
                    severity: match problem.severity {
                        ProblemSeverity::Error => DiagnosticSeverity::ERROR,
                        ProblemSeverity::Warning => DiagnosticSeverity::WARNING,
                        ProblemSeverity::Info => DiagnosticSeverity::INFORMATION,
                    },
                    code: problem.code.clone(),
                    source: matcher.source.clone(),
                    message: problem.message.clone(),
                })
            }));
        }
        let tasks = self.lsp_store.update(cx, |lsp_store, cx| {
            by_owner
                .into_iter()
                .map(|(owner, (only_closed_files, problems))| {
                    lsp_store.set_task_problems(owner, problems, only_closed_files, cx)
                })
                .collect::<Vec<_>>()
        });
        cx.background_spawn(async move {
            futures::future::try_join_all(tasks).await?;
            Ok(())
        })
    }

    /// Compilers don't say which directory their file names are relative to, so this takes the
    /// first one that has the file: the given ones, the directories above them, and the folders
    /// of the project.
    fn path_of_problem(
        &self,
        file: &str,
        directories: &[Option<&Path>],
        cx: &App,
    ) -> Option<ProjectPath> {
        let path_style = self.path_style(cx);
        let in_project = |path: PathBuf| {
            self.worktree_store
                .read(cx)
                .project_path_for_absolute_path(&normalize_path(&path), cx)
        };
        if util::paths::is_absolute(file, path_style) {
            return in_project(PathBuf::from(file));
        }

        let roots = self
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect::<Vec<_>>();
        let task_directory = directories.last().copied().flatten();
        let mut candidates = directories
            .iter()
            .copied()
            .flatten()
            .flat_map(|directory| {
                let directory = match task_directory {
                    Some(task_directory) => task_directory.join(directory),
                    None => directory.to_path_buf(),
                };
                directory
                    .ancestors()
                    .map(|ancestor| ancestor.to_path_buf())
                    .collect::<Vec<_>>()
            })
            .chain(roots.iter().map(|root| root.to_path_buf()))
            .filter_map(|directory| in_project(PathBuf::from(path_style.join(directory, file)?)))
            .peekable();
        let fallback = candidates.peek().cloned();
        candidates
            .find(|path| self.entry_for_path(path, cx).is_some())
            .or(fallback)
    }
}

impl LspStore {
    /// Replaces the problems that earlier tasks found with the same kind of checker.
    pub fn set_task_problems(
        &mut self,
        owner: &str,
        problems: Vec<TaskProblem>,
        only_closed_files: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Some((client, project_id)) = self.upstream_client() {
            let request = client.request(proto::SetTaskProblems {
                project_id,
                owner: owner.to_string(),
                only_closed_files,
                problems: problems.iter().map(TaskProblem::to_proto).collect(),
            });
            return cx.background_spawn(async move {
                request.await?;
                Ok(())
            });
        }
        Task::ready(self.set_local_task_problems(owner, problems, only_closed_files, cx))
    }

    fn set_local_task_problems(
        &mut self,
        owner: &str,
        problems: Vec<TaskProblem>,
        only_closed_files: bool,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let languages = self.languages.clone();
        let local = self.as_local_mut().context("not a local project")?;
        // Diagnostics are kept by language server, so every kind of checker counts as one.
        let server_id = *local
            .task_problem_servers
            .entry(owner.to_string())
            .or_insert_with(|| languages.next_language_server_id());

        let mut by_path = BTreeMap::<ProjectPath, Vec<DiagnosticEntry<_>>>::new();
        for (path, _, _) in self
            .diagnostic_summaries(true, cx)
            .filter(|(_, id, _)| *id == server_id)
        {
            by_path.insert(path, Vec::new());
        }
        let checked_by_servers = if only_closed_files {
            self.open_files_with_servers(cx)
        } else {
            HashSet::default()
        };
        for (group_id, problem) in problems.into_iter().enumerate() {
            if !checked_by_servers.contains(&problem.path) {
                let (path, entry) = problem.into_diagnostic(group_id);
                by_path.entry(path).or_default().push(entry);
            }
        }

        let updates = by_path
            .into_iter()
            .filter_map(|(path, diagnostics)| {
                Some(DocumentDiagnosticsUpdate {
                    diagnostics: DocumentDiagnostics {
                        document_abs_path: self.worktree_store.read(cx).absolutize(&path, cx)?,
                        version: None,
                        diagnostics,
                    },
                    result_id: None,
                    registration_id: None,
                    server_id,
                    disk_based_sources: Default::default(),
                })
            })
            .collect();
        self.merge_diagnostic_entries(updates, |_, _, _| false, cx)
    }

    fn open_files_with_servers(&self, cx: &App) -> HashSet<ProjectPath> {
        let Some(local) = self.as_local() else {
            return HashSet::default();
        };
        self.buffer_store
            .read(cx)
            .buffers()
            .filter_map(|buffer| {
                let buffer = buffer.read(cx);
                let servers = local.buffers_opened_in_servers.get(&buffer.remote_id())?;
                if servers.is_empty() {
                    return None;
                }
                Some(ProjectPath::from_file(buffer.file()?.as_ref(), cx))
            })
            .collect()
    }

    pub(super) async fn handle_set_task_problems(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SetTaskProblems>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let proto::SetTaskProblems {
            owner,
            only_closed_files,
            problems,
            ..
        } = envelope.payload;
        let problems = problems
            .into_iter()
            .map(TaskProblem::from_proto)
            .collect::<Result<Vec<_>>>()?;
        this.update(&mut cx, |this, cx| {
            this.set_task_problems(&owner, problems, only_closed_files, cx)
        })
        .await?;
        Ok(proto::Ack {})
    }
}

impl TaskProblem {
    fn into_diagnostic(
        self,
        group_id: usize,
    ) -> (ProjectPath, DiagnosticEntry<Unclipped<PointUtf16>>) {
        let entry = DiagnosticEntry::new(
            Unclipped(self.range.start)..Unclipped(self.range.end),
            Diagnostic {
                source: self.source,
                code: self.code.map(NumberOrString::String),
                severity: self.severity,
                message: DiagnosticMessage::plain(self.message),
                group_id,
                is_primary: true,
                is_disk_based: true,
                underline: true,
                ..Diagnostic::default()
            },
        );
        (self.path, entry)
    }

    fn to_proto(&self) -> proto::TaskProblem {
        proto::TaskProblem {
            path: Some(self.path.to_proto()),
            start: Some(proto::PointUtf16 {
                row: self.range.start.row,
                column: self.range.start.column,
            }),
            end: Some(proto::PointUtf16 {
                row: self.range.end.row,
                column: self.range.end.column,
            }),
            severity: match self.severity {
                DiagnosticSeverity::ERROR => proto::lsp_diagnostic::Severity::Error,
                DiagnosticSeverity::WARNING => proto::lsp_diagnostic::Severity::Warning,
                _ => proto::lsp_diagnostic::Severity::Information,
            } as i32,
            code: self.code.clone(),
            source: self.source.clone(),
            message: self.message.clone(),
        }
    }

    fn from_proto(problem: proto::TaskProblem) -> Result<Self> {
        let severity = match problem.severity() {
            proto::lsp_diagnostic::Severity::Error => DiagnosticSeverity::ERROR,
            proto::lsp_diagnostic::Severity::Warning => DiagnosticSeverity::WARNING,
            _ => DiagnosticSeverity::INFORMATION,
        };
        let start = problem.start.context("missing start")?;
        let end = problem.end.context("missing end")?;
        Ok(Self {
            path: problem
                .path
                .and_then(ProjectPath::from_proto)
                .context("missing path")?,
            range: PointUtf16::new(start.row, start.column)..PointUtf16::new(end.row, end.column),
            severity,
            code: problem.code,
            source: problem.source,
            message: problem.message,
        })
    }
}
