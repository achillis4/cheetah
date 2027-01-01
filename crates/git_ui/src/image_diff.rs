//! Shows images before and after a change.

use std::{any::Any, sync::Arc};

use editor::{
    Addon, Editor,
    display_map::{BlockContext, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId},
};
use git::repository::RepoPath;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Image,
    IntoElement, ObjectFit, ParentElement, Render, SharedString, Styled, StyledImage as _,
    Subscription, Task, WeakEntity, Window, img,
};
use i18n::t;
use project::{
    ImageItem, Project, ProjectPath,
    git_store::{Repository, RepositoryEvent},
    image_store::{ImageItemEvent, is_image_file},
};
use ui::{Tooltip, prelude::*};
use util::size::format_file_size;
use workspace::{
    Item, Workspace,
    item::{ItemEvent, TabTooltipContent, WindowTransfer},
};

use crate::solo_diff_view::SoloDiffBase;

const BLOCK_LINES: u32 = 18;

/// The images that are shown below the files of a diff
struct ImageBlocks(Vec<CustomBlockId>);

impl Addon for ImageBlocks {
    fn to_any(&self) -> &dyn Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

pub(crate) fn remove_image_blocks(editor: &mut Editor, cx: &mut Context<Editor>) {
    if let Some(blocks) = editor.addon_mut::<ImageBlocks>() {
        let blocks = std::mem::take(&mut blocks.0);
        editor.remove_blocks(blocks.into_iter().collect(), None, cx);
    }
}

pub(crate) fn add_image_block(
    editor: &mut Editor,
    buffer_id: language::BufferId,
    old: Option<Arc<Image>>,
    new: Option<Arc<Image>>,
    cx: &mut Context<Editor>,
) {
    let snapshot = editor.buffer().read(cx).snapshot(cx);
    let Some(range) = snapshot.range_for_buffer(buffer_id) else {
        return;
    };
    let block = BlockProperties {
        placement: BlockPlacement::Below(snapshot.anchor_before(range.end)),
        height: Some(BLOCK_LINES),
        style: BlockStyle::Sticky,
        render: Arc::new(move |cx: &mut BlockContext| {
            div()
                .w_full()
                .h(cx.line_height * BLOCK_LINES as f32)
                .pl(cx.margins.gutter.full_width())
                .pr(cx.margins.right)
                .py_1()
                .font_ui(cx.app)
                .child(render_sides(old.clone(), new.clone(), cx.app))
                .into_any_element()
        }),
        priority: 0,
    };
    let blocks = editor.insert_blocks([block], None, cx);
    match editor.addon_mut::<ImageBlocks>() {
        Some(existing) => existing.0.extend(blocks),
        None => editor.register_addon(ImageBlocks(blocks)),
    }
}

fn render_sides(old: Option<Arc<Image>>, new: Option<Arc<Image>>, cx: &App) -> impl IntoElement {
    h_flex()
        .size_full()
        .gap_2()
        .child(render_side(t!("Before"), old, cx))
        .child(render_side(t!("After"), new, cx))
}

fn render_side(title: SharedString, image: Option<Arc<Image>>, cx: &App) -> impl IntoElement {
    let small = |text: SharedString| Label::new(text).size(LabelSize::Small).color(Color::Muted);
    let size = image
        .as_ref()
        .map(|image| format_file_size(image.bytes().len() as u64, false));
    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .gap_1()
        .child(
            h_flex()
                .flex_none()
                .gap_2()
                .child(Label::new(title).size(LabelSize::Small))
                .children(size.map(|size| small(size.into()))),
        )
        .child(
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_1()
                .justify_center()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .map(|this| match image {
                    Some(image) => this.child(
                        img(image)
                            .size_full()
                            .object_fit(ObjectFit::ScaleDown)
                            .with_fallback(|| {
                                Label::new(t!("This image can't be shown"))
                                    .color(Color::Muted)
                                    .into_any_element()
                            }),
                    ),
                    None => this.child(small(t!("No image"))),
                }),
        )
}

/// A changed image in the working copy, next to the version that it is compared with
pub(crate) struct ImageDiffView {
    project: Entity<Project>,
    repository: Entity<Repository>,
    repo_path: RepoPath,
    project_path: ProjectPath,
    base: SoloDiffBase,
    old: Option<Arc<Image>>,
    new: Option<Entity<ImageItem>>,
    error: Option<SharedString>,
    focus_handle: FocusHandle,
    _load: Task<()>,
    _repository_subscription: Subscription,
    _image_subscription: Option<Subscription>,
}

impl ImageDiffView {
    /// Returns `false` if the file is not an image.
    pub(crate) fn open(
        repo_path: &RepoPath,
        base: SoloDiffBase,
        repository: &Entity<Repository>,
        workspace: &WeakEntity<Workspace>,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(workspace) = workspace.upgrade() else {
            return false;
        };
        let project = workspace.read(cx).project().clone();
        let Some(project_path) = repository
            .read(cx)
            .repo_path_to_project_path(repo_path, cx)
            .filter(|path| is_image_file(&project, path, cx))
        else {
            return false;
        };
        workspace.update(cx, |workspace, cx| {
            let existing = workspace.items_of_type::<Self>(cx).find(|view| {
                let view = view.read(cx);
                view.repository == *repository && view.repo_path == *repo_path
            });
            if let Some(existing) = existing {
                workspace.activate_item(&existing, true, focus, window, cx);
                existing.update(cx, |view, cx| {
                    view.base = base;
                    view.load(cx);
                });
                return;
            }
            let view = cx.new(|cx| {
                Self::new(
                    project,
                    repository.clone(),
                    repo_path.clone(),
                    project_path,
                    base,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(Box::new(view), None, focus, window, cx);
        });
        true
    }

    fn new(
        project: Entity<Project>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        project_path: ProjectPath,
        base: SoloDiffBase,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&repository, |this: &mut Self, _, event, cx| {
            if matches!(
                event,
                RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged
            ) {
                this.load(cx);
            }
        });
        let mut view = Self {
            project,
            repository,
            repo_path,
            project_path,
            base,
            old: None,
            new: None,
            error: None,
            focus_handle: cx.focus_handle(),
            _load: Task::ready(()),
            _repository_subscription: subscription,
            _image_subscription: None,
        };
        view.load(cx);
        view
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let revision = match self.base {
            SoloDiffBase::Head => "HEAD",
            SoloDiffBase::Index => "",
        };
        let old = self.repository.read(cx).load_image_at_revision(
            revision.to_string(),
            self.repo_path.clone(),
            cx,
        );
        let exists = self
            .project
            .read(cx)
            .entry_for_path(&self.project_path, cx)
            .is_some();
        let new = exists.then(|| {
            self.project.update(cx, |project, cx| {
                project.open_image(self.project_path.clone(), cx)
            })
        });
        self._load = cx.spawn(async move |this, cx| {
            let old = old.await;
            let new = match new {
                Some(new) => new.await.map(Some),
                None => Ok(None),
            };
            this.update(cx, |this, cx| {
                this.error = None;
                // One version is still worth showing if the other one is damaged.
                let mut report = |error: anyhow::Error| {
                    log::error!("Failed to load the image: {error:?}");
                    this.error = Some(error.to_string().into());
                };
                let old = old.unwrap_or_else(|error| {
                    report(error);
                    None
                });
                let new = new.unwrap_or_else(|error| {
                    report(error);
                    None
                });
                this._image_subscription = new.as_ref().map(|image| {
                    cx.subscribe(image, |_, _, event: &ImageItemEvent, cx| {
                        if matches!(event, ImageItemEvent::Reloaded) {
                            cx.notify();
                        }
                    })
                });
                this.old = old;
                this.new = new;
                cx.notify();
            })
            .ok();
        });
    }
}

impl EventEmitter<ItemEvent> for ImageDiffView {}

impl Focusable for ImageDiffView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ImageDiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let new = self.new.as_ref().map(|image| image.read(cx).image.clone());
        v_flex()
            .key_context("ImageDiff")
            .track_focus(&self.focus_handle)
            .size_full()
            .p_2()
            .gap_2()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex().flex_none().justify_end().child(
                    Button::new("open-image", t!("Open File"))
                        .label_size(LabelSize::Small)
                        .disabled(new.is_none())
                        .tooltip(Tooltip::text(t!("Open the image to zoom in")))
                        .on_click(cx.listener(|this, _, window, cx| {
                            let path = this.project_path.clone();
                            if let Some(workspace) = Workspace::for_window(window, cx) {
                                workspace.update(cx, |workspace, cx| {
                                    workspace
                                        .open_path(path, None, true, window, cx)
                                        .detach_and_log_err(cx);
                                });
                            }
                        })),
                ),
            )
            .children(
                self.error
                    .clone()
                    .map(|error| Label::new(error).color(Color::Error)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(render_sides(self.old.clone(), new, cx)),
            )
    }
}

impl Item for ImageDiffView {
    type Event = ItemEvent;

    fn window_transfer(&self, _: &App) -> WindowTransfer {
        WindowTransfer::Copy
    }

    fn open_in_window(
        &mut self,
        _: Entity<Workspace>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        Task::ready(Some(cx.new(|cx| {
            Self::new(
                self.project.clone(),
                self.repository.clone(),
                self.repo_path.clone(),
                self.project_path.clone(),
                self.base,
                cx,
            )
        })))
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.repo_path
            .file_name()
            .unwrap_or_else(|| self.repo_path.as_unix_str())
            .to_string()
            .into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        Some(TabTooltipContent::Text(
            self.repo_path.as_unix_str().to_string().into(),
        ))
    }

    fn to_item_events(event: &ItemEvent, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn test_image_before_and_after(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "a.gif": "", "broken.gif": "broken", "b.txt": "text" }),
        )
        .await;
        // A single white pixel
        let image = [
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        fs.insert_file(path!("/project/a.gif"), image.to_vec())
            .await;
        let dot_git = Path::new(path!("/project/.git"));
        fs.set_head_for_repo(
            dot_git,
            &[
                ("a.gif", "GIF89a\u{1}\0\u{1}\0\0\0\0;old one".into()),
                ("gone.gif", "GIF89a\u{1}\0\u{1}\0\0\0\0;".into()),
                ("broken.gif", "GIF89a\u{1}\0\u{1}\0\0\0\0;".into()),
            ],
            "head",
        );
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |workspace, _| workspace.workspace().clone())
            .expect("a workspace");
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("a repository");
        let mut open = |path: &str| {
            let path = RepoPath::new(path).expect("a path");
            let is_image = cx.update(|window, cx| {
                ImageDiffView::open(
                    &path,
                    SoloDiffBase::Head,
                    &repository,
                    &workspace.downgrade(),
                    true,
                    window,
                    cx,
                )
            });
            cx.run_until_parked();
            let view = workspace.read_with(cx, |workspace, cx| {
                workspace.active_item_as::<ImageDiffView>(cx)
            });
            let sizes = view.map(|view| {
                view.read_with(cx, |view, cx| {
                    let size = |image: &Arc<Image>| image.bytes().len();
                    (
                        view.error.is_some(),
                        view.old.as_ref().map(size),
                        view.new.as_ref().map(|new| size(&new.read(cx).image)),
                    )
                })
            });
            (is_image, sizes)
        };
        assert_eq!(open("b.txt"), (false, None));
        assert_eq!(
            open("a.gif"),
            (true, Some((false, Some(21), Some(image.len()))))
        );
        assert_eq!(open("gone.gif"), (true, Some((false, Some(14), None))));
        assert_eq!(open("broken.gif"), (true, Some((true, Some(14), None))));
    }
}
