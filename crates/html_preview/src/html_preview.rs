mod server;

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use collections::HashMap;
use gpui::{App, AppContext as _, Entity, Global, Task, WeakEntity, Window};
use i18n::t;
use multi_buffer::MultiBuffer;
use project::{Project, ProjectPath};
use server::{PreviewServer, is_hidden};
use workspace::{Workspace, notifications::NotifyTaskExt as _};

pub use wu_actions::preview::html::OpenPreview;

/// Servers for the folders that pages were opened from, which run until the app quits.
#[derive(Default)]
struct PreviewServers(HashMap<PathBuf, RunningServer>);

struct RunningServer {
    server: PreviewServer,
    _serve: Task<()>,
}

impl Global for PreviewServers {}

pub fn init(cx: &mut App) {
    cx.set_global(PreviewServers::default());
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &OpenPreview, window, cx| {
            let Some(project_path) = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
            else {
                return;
            };
            let project = workspace.project().clone();
            open_in_browser(project, project_path, cx.weak_entity(), window, cx)
                .detach_and_notify_err(cx.weak_entity(), window, cx);
        });
    })
    .detach();
}

pub fn is_html_path(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
    })
}

/// Whether the buffer is an HTML file on this machine, the only place the preview can read from.
pub fn is_html_file(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
    buffer
        .read(cx)
        .as_singleton()
        .and_then(|buffer| buffer.read(cx).file())
        .is_some_and(|file| file.is_local() && is_html_path(Path::new(file.file_name(cx))))
}

/// Opens the page beside the file, or in the system's browser in builds without one of their own.
/// It reloads when a file it uses changes.
pub fn open_in_browser(
    project: Entity<Project>,
    project_path: ProjectPath,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    let file = project.read_with(cx, |project, cx| {
        let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
        let worktree = worktree.read(cx);
        worktree
            .is_local()
            .then(|| (worktree.abs_path(), worktree.absolutize(&project_path.path)))
    });
    let Some((worktree_path, file)) = file.filter(|(_, file)| is_html_path(file)) else {
        return Task::ready(Err(anyhow::anyhow!(t!(
            "Only HTML files on this computer can be previewed."
        ))));
    };

    window.spawn(cx, async move |cx| {
        let (root, file) = cx
            .background_spawn(async move {
                let file = smol::fs::canonicalize(&file).await?;
                let root = smol::fs::canonicalize(&worktree_path).await?;
                // A file opened on its own is its own worktree, but its page needs its neighbors.
                // The same goes for a link to a page elsewhere.
                // Hidden folders are only served when they are the root.
                let root = if file
                    .strip_prefix(&root)
                    .is_ok_and(|path| path.file_name().is_some() && !is_hidden(path))
                {
                    root
                } else {
                    file.parent()
                        .context("the file has no folder")?
                        .to_path_buf()
                };
                anyhow::Ok((root, file))
            })
            .await?;

        let running_url = cx.update(|_, cx| {
            let running = cx.global::<PreviewServers>().0.get(&root)?;
            running.server.url_for(&file)
        })?;
        let url = match running_url {
            Some(url) => url,
            None => {
                let (server, serve) = PreviewServer::bind(root.clone()).await?;
                let url = server
                    .url_for(&file)
                    .context("the file is not in its folder")?;
                cx.update(|_, cx| {
                    let serve = cx.background_spawn(serve);
                    cx.global_mut::<PreviewServers>().0.insert(
                        root,
                        RunningServer {
                            server,
                            _serve: serve,
                        },
                    );
                })?;
                url
            }
        };
        workspace.update_in(cx, |workspace, window, cx| {
            if browser::engine_name(cx).is_some() {
                browser::open_beside(workspace, url.open, &url.shown, window, cx);
            } else {
                cx.open_url(&url.open);
            }
        })
    })
}
