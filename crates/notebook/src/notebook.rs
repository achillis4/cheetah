//! A notebook editor for `.ipynb` files: code cells run in a Jupyter kernel, markdown cells
//! render until edited.

mod format;
mod kernel;
mod persistence;
mod view;

use std::{path::PathBuf, sync::Arc};

use gpui::{App, AppContext as _, Entity, Task, actions};
use project::{Project, ProjectEntryId, ProjectPath};

pub use view::NotebookView;

actions!(
    notebook,
    [
        /// Runs the cell with the cursor.
        RunCell,
        /// Runs the cell and moves to the next one.
        RunAndAdvance,
        /// Runs every code cell in order.
        RunAll,
        /// Adds a code cell below the current one.
        AddCodeCell,
        /// Adds a markdown cell below the current one.
        AddMarkdownCell,
        /// Deletes the current cell.
        DeleteCell,
        /// Removes every cell's output.
        ClearOutputs,
        /// Stops what the kernel is running.
        InterruptKernel,
        /// Starts the kernel afresh.
        RestartKernel,
    ]
);

/// An `.ipynb` file of a project on this computer.
pub struct NotebookFile {
    path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    abs_path: PathBuf,
    /// The folder whose Python runs the cells.
    root: PathBuf,
    /// The file as it was last read or written.
    text: Arc<str>,
    dirty: bool,
}

impl project::ProjectItem for NotebookFile {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
        if path.path.extension() != Some("ipynb") || !project.read(cx).is_local() {
            return None;
        }
        let abs_path = project.read(cx).absolute_path(path, cx)?;
        let root = project
            .read(cx)
            .worktree_for_id(path.worktree_id, cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .filter(|root| root.is_dir())
            .or_else(|| abs_path.parent().map(PathBuf::from))?;
        let entry_id = project
            .read(cx)
            .entry_for_path(path, cx)
            .map(|entry| entry.id);
        let fs = project.read(cx).fs().clone();
        let path = path.clone();
        Some(cx.spawn(async move |cx| {
            let text: Arc<str> = fs.load(&abs_path).await?.into();
            // A file that isn't a notebook is reported rather than shown empty.
            format::Notebook::parse(&text)?;
            Ok(cx.new(|_| NotebookFile {
                path,
                entry_id,
                abs_path,
                root,
                text,
                dirty: false,
            }))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }
}

pub fn init(cx: &mut App) {
    // Registered after the editor, so that notebooks don't open as their JSON.
    workspace::register_project_item::<NotebookView>(cx);
    workspace::register_serializable_item::<NotebookView>(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use util::{path, rel_path::rel_path};
    use workspace::{MultiWorkspace, item::SaveOptions};

    #[gpui::test]
    async fn test_editing_and_saving(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({ "a.ipynb": "" }))
            .await;
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi, _| multi.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let item = workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_path((worktree_id, rel_path("a.ipynb")), None, true, window, cx)
            })
            .await
            .unwrap();
        let view = item.downcast::<NotebookView>().unwrap();
        cx.run_until_parked();
        cx.simulate_input("print(1)");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| workspace::Item::is_dirty(view, cx)));

        view.update_in(cx, |view, window, cx| {
            workspace::Item::save(view, SaveOptions::default(), project.clone(), window, cx)
        })
        .await
        .unwrap();
        let saved = fs.load(path!("/root/a.ipynb").as_ref()).await.unwrap();
        assert!(saved.contains("\"print(1)\""), "{saved}");
        assert!(!view.read_with(cx, |view, cx| workspace::Item::is_dirty(view, cx)));

        fs.insert_file(path!("/root/a.ipynb"), b"changed elsewhere".to_vec())
            .await;
        cx.simulate_input("2");
        let error = view
            .update_in(cx, |view, window, cx| {
                workspace::Item::save(view, SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed on disk"));
    }
}
