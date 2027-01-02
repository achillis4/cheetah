use std::{collections::VecDeque, sync::Arc};

use anyhow::{Context as _, Result};
use base64::Engine as _;
use editor::{Editor, EditorEvent, EditorMode, SizingBehavior};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, Entity, EventEmitter, FocusHandle, Focusable, Image, ImageFormat,
    ScrollHandle, Subscription, Task, TaskExt as _, WeakEntity, img, prelude::*,
};
use i18n::t;
use language::Buffer;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use multi_buffer::MultiBuffer;
use project::{Project, ProjectPath, trusted_worktrees::TrustedWorktrees};
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    ItemId, Pane, Workspace, WorkspaceId, delete_unloaded_items,
    item::{Item, ItemBufferKind, ItemEvent, ProjectItem, SaveOptions, SerializableItem},
};

use crate::{
    AddCodeCell, AddMarkdownCell, ClearOutputs, DeleteCell, InterruptKernel, NotebookFile,
    RestartKernel, RunAll, RunAndAdvance, RunCell,
    format::{self, Cell, CellKind, Notebook, Shown},
    kernel::{self, Event, Kernel, Request},
    persistence::NotebookDb,
};

enum Rendered {
    Text { text: SharedString, is_error: bool },
    Image(Arc<Image>),
}

struct CellState {
    /// Tells cells apart while others are added and removed.
    id: u64,
    cell: Cell,
    editor: Entity<Editor>,
    outputs: Vec<Rendered>,
    /// Only for markdown cells, shown when the cell isn't being edited.
    rendered: Option<Entity<Markdown>>,
    editing: bool,
    _subscription: Subscription,
}

#[derive(Clone, Copy, PartialEq)]
enum KernelState {
    Off,
    Starting,
    Ready,
}

pub struct NotebookView {
    project: Entity<Project>,
    file: Entity<NotebookFile>,
    notebook: Notebook,
    cells: Vec<CellState>,
    current: usize,
    next_id: u64,
    kernel: Option<Kernel>,
    kernel_state: KernelState,
    /// Cells sent to the kernel and not finished, oldest first.
    running: VecDeque<u64>,
    status: Option<SharedString>,
    focus_handle: FocusHandle,
    scroll: ScrollHandle,
    events: Task<()>,
}

fn render_output(output: &serde_json::Value) -> Option<Rendered> {
    Some(match format::shown(output)? {
        Shown::Text { text, is_error } => Rendered::Text {
            text: text.into(),
            is_error,
        },
        Shown::Image { png, data } => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data)
                .log_err()?;
            let kind = if png {
                ImageFormat::Png
            } else {
                ImageFormat::Jpeg
            };
            Rendered::Image(Arc::new(Image::from_bytes(kind, bytes)))
        }
    })
}

impl NotebookView {
    fn new(
        project: Entity<Project>,
        file: Entity<NotebookFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let text = file.read(cx).text.clone();
        // It was parsed when the file was opened.
        let notebook = Notebook::parse(&text)
            .log_err()
            .unwrap_or_else(Notebook::empty);
        let mut this = Self {
            project,
            file,
            notebook,
            cells: Vec::new(),
            current: 0,
            next_id: 0,
            kernel: None,
            kernel_state: KernelState::Off,
            running: VecDeque::new(),
            status: None,
            focus_handle: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            events: Task::ready(()),
        };
        this.load(window, cx);
        this
    }

    /// Makes the cells' editors from the notebook.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cells = std::mem::take(&mut self.notebook.cells);
        self.cells = cells
            .into_iter()
            .map(|cell| self.cell_state(cell, window, cx))
            .collect();
        self.current = 0;
    }

    fn cell_state(&mut self, cell: Cell, window: &mut Window, cx: &mut Context<Self>) -> CellState {
        self.next_id += 1;
        let id = self.next_id;
        let buffer = cx.new(|cx| Buffer::local(cell.source.clone(), cx));
        let language = match cell.kind {
            CellKind::Code => Some("Python"),
            CellKind::Markdown => Some("Markdown"),
            CellKind::Raw => None,
        };
        let languages = self.project.read(cx).languages().clone();
        if let Some(language) = language {
            let language = languages.language_for_name(language);
            let buffer = buffer.downgrade();
            cx.spawn(async move |_, cx| {
                let language = language.await?;
                buffer.update(cx, |buffer, cx| buffer.set_language(Some(language), cx))
            })
            .detach_and_log_err(cx);
        }
        let editor = cx.new(|cx| {
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
            // A full editor, for its keys (auto-height ones leave Enter alone).
            let mode = EditorMode::Full {
                scale_ui_elements_with_buffer_font_size: true,
                show_active_line_background: false,
                sizing_behavior: SizingBehavior::SizeByContent,
            };
            let mut editor = Editor::new(mode, buffer, None, window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.disable_scrollbars_and_minimap(window, cx);
            editor
        });
        let subscription = cx.subscribe_in(
            &editor,
            window,
            move |this, editor, event: &EditorEvent, _, cx| match event {
                EditorEvent::BufferEdited => {
                    let source = editor.read(cx).text(cx);
                    let Some(state) = this.cells.iter_mut().find(|cell| cell.id == id) else {
                        return;
                    };
                    if state.cell.source != source {
                        state.cell.source = source;
                        this.edited(cx);
                    }
                }
                EditorEvent::Focused => {
                    if let Some(index) = this.index_of(id) {
                        this.current = index;
                        cx.notify();
                    }
                }
                EditorEvent::Blurred => this.render_markdown(id, cx),
                _ => {}
            },
        );
        let outputs = cell.outputs.iter().filter_map(render_output).collect();
        let mut state = CellState {
            id,
            editing: cell.source.is_empty(),
            rendered: None,
            cell,
            editor,
            outputs,
            _subscription: subscription,
        };
        if state.cell.kind == CellKind::Markdown {
            let source = state.cell.source.clone().into();
            state.rendered = Some(cx.new(|cx| Markdown::new(source, Some(languages), None, cx)));
        }
        state
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.cells.iter().position(|cell| cell.id == id)
    }

    fn render_markdown(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(cell) = self.cells.iter_mut().find(|cell| cell.id == id) else {
            return;
        };
        if let Some(rendered) = &cell.rendered
            && !cell.cell.source.is_empty()
        {
            let source = cell.cell.source.clone().into();
            rendered.update(cx, |markdown, cx| markdown.reset(source, cx));
            cell.editing = false;
            cx.notify();
        }
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        self.file.update(cx, |file, _| file.dirty = true);
        cx.emit(ItemEvent::UpdateTab);
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn focus_cell(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell) = self.cells.get_mut(index) else {
            return;
        };
        self.current = index;
        if cell.cell.kind != CellKind::Markdown || cell.editing {
            window.focus(&cell.editor.focus_handle(cx), cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
        self.scroll.scroll_to_item(index);
        cx.notify();
    }

    fn add_cell(&mut self, kind: CellKind, window: &mut Window, cx: &mut Context<Self>) {
        let cell = Cell::new(kind, self.notebook.has_ids());
        let state = self.cell_state(cell, window, cx);
        let index = (self.current + 1).min(self.cells.len());
        self.cells.insert(index, state);
        self.edited(cx);
        self.focus_cell(index, window, cx);
    }

    fn delete_cell(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.cells.len() {
            return;
        }
        self.cells.remove(index);
        self.edited(cx);
        let next = index.min(self.cells.len().saturating_sub(1));
        if self.cells.is_empty() {
            self.current = 0;
            window.focus(&self.focus_handle, cx);
        } else {
            self.focus_cell(next, window, cx);
        }
    }

    fn clear_outputs(&mut self, cx: &mut Context<Self>) {
        for cell in &mut self.cells {
            cell.outputs.clear();
            cell.cell.outputs.clear();
            cell.cell.execution_count = None;
        }
        self.edited(cx);
    }

    /// The kernel runs the project's own Python, so the project has to be trusted.
    fn start_kernel(&mut self, cx: &mut Context<Self>) -> Result<()> {
        if self.kernel.is_some() {
            return Ok(());
        }
        let worktrees = self.project.read(cx).worktree_store();
        anyhow::ensure!(
            !TrustedWorktrees::has_restricted_worktrees(&worktrees, cx),
            "{}",
            t!("Trust this project to run its notebooks.")
        );
        let root = self.file.read(cx).root.clone();
        let directory = self
            .file
            .read(cx)
            .abs_path
            .parent()
            .context("the notebook has no folder")?
            .to_path_buf();
        let (kernel, mut events) = Kernel::start(&kernel::python(&root), &directory, cx)?;
        self.kernel = Some(kernel);
        self.kernel_state = KernelState::Starting;
        self.events = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this
                    .update(cx, |this, cx| this.handle_event(event, cx))
                    .is_err()
                {
                    return;
                }
            }
            this.update(cx, |this, cx| this.kernel_ended(cx)).ok();
        });
        cx.notify();
        Ok(())
    }

    fn kernel_ended(&mut self, cx: &mut Context<Self>) {
        self.kernel = None;
        self.kernel_state = KernelState::Off;
        self.running.clear();
        cx.notify();
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<Self>) {
        let cell =
            |cells: &mut Vec<CellState>, id: u64| cells.iter_mut().position(|cell| cell.id == id);
        match event {
            Event::Ready => {
                self.kernel_state = KernelState::Ready;
                self.status = None;
            }
            Event::Missing => {
                self.status = Some(t!(
                    "This Python has no kernel. Install it with `python -m pip install ipykernel`."
                ));
                self.kernel_ended(cx);
            }
            Event::Error { message } => self.status = Some(message.into()),
            Event::Count { id, count } => {
                if let Some(index) = cell(&mut self.cells, id)
                    && let Some(state) = self.cells.get_mut(index)
                {
                    state.cell.execution_count = Some(count);
                    self.edited(cx);
                }
            }
            Event::Output { id, output } => {
                if let Some(index) = cell(&mut self.cells, id)
                    && let Some(state) = self.cells.get_mut(index)
                {
                    append_output(&mut state.cell.outputs, output);
                    state.outputs = state
                        .cell
                        .outputs
                        .iter()
                        .filter_map(render_output)
                        .collect();
                    self.edited(cx);
                }
            }
            Event::Clear { id } => {
                if let Some(index) = cell(&mut self.cells, id)
                    && let Some(state) = self.cells.get_mut(index)
                {
                    state.cell.outputs.clear();
                    state.outputs.clear();
                }
            }
            Event::Done { id } => self.running.retain(|running| *running != id),
        }
        cx.notify();
    }

    fn run_cell(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(state) = self.cells.get(index) else {
            return;
        };
        let (id, kind) = (state.id, state.cell.kind);
        if kind == CellKind::Markdown {
            self.render_markdown(id, cx);
            return;
        }
        if kind != CellKind::Code
            || state.cell.source.trim().is_empty()
            || self.running.contains(&id)
        {
            return;
        }
        let sent = self.start_kernel(cx).and_then(|()| {
            let code = self
                .cells
                .get(index)
                .map(|state| state.cell.source.clone())
                .unwrap_or_default();
            self.kernel
                .as_ref()
                .context("the kernel has stopped")?
                .send(Request::Execute { id, code })
        });
        match sent {
            Ok(()) => {
                if let Some(state) = self.cells.get_mut(index) {
                    state.outputs.clear();
                    state.cell.outputs.clear();
                    state.cell.execution_count = None;
                }
                self.running.push_back(id);
                self.edited(cx);
            }
            Err(error) => self.status = Some(format!("{error:#}").into()),
        }
        cx.notify();
    }

    fn run_and_advance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let index = self.current;
        self.run_cell(index, cx);
        if index + 1 >= self.cells.len() {
            self.add_cell(CellKind::Code, window, cx);
        } else {
            self.focus_cell(index + 1, window, cx);
        }
    }

    fn run_all(&mut self, cx: &mut Context<Self>) {
        for index in 0..self.cells.len() {
            self.run_cell(index, cx);
        }
    }

    fn send(&mut self, request: Request, cx: &mut Context<Self>) {
        if let Some(kernel) = &self.kernel {
            if matches!(request, Request::Restart) {
                self.kernel_state = KernelState::Starting;
            }
            kernel.send(request).log_err();
            cx.notify();
        }
    }

    fn contents(&self) -> Result<String> {
        let mut notebook = self.notebook.clone();
        notebook.cells = self.cells.iter().map(|state| state.cell.clone()).collect();
        notebook.serialize()
    }

    fn render_cell(
        &self,
        index: usize,
        state: &CellState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = state.id;
        let colors = cx.theme().colors();
        let border = if index == self.current {
            colors.border_focused
        } else {
            colors.border_variant
        };
        let is_code = state.cell.kind == CellKind::Code;
        let label = if !is_code {
            String::new()
        } else if self.running.contains(&id) {
            "[*]".to_string()
        } else {
            match state.cell.execution_count {
                Some(count) => format!("[{count}]"),
                None => "[ ]".to_string(),
            }
        };
        let source = match &state.rendered {
            Some(rendered) if !state.editing => div()
                .id(("markdown-cell", id as usize))
                .w_full()
                .p_2()
                .child(MarkdownElement::new(
                    rendered.clone(),
                    MarkdownStyle::themed(MarkdownFont::Editor, window, cx),
                ))
                .on_click(
                    cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                        let Some(index) = this.index_of(id) else {
                            return;
                        };
                        if event.click_count() > 1
                            && let Some(state) = this.cells.get_mut(index)
                        {
                            state.editing = true;
                        }
                        this.focus_cell(index, window, cx);
                    }),
                )
                .into_any_element(),
            _ => div()
                .w_full()
                .p_2()
                .rounded_sm()
                .bg(colors.editor_background)
                .child(state.editor.clone())
                .into_any_element(),
        };
        let outputs = state
            .outputs
            .iter()
            .enumerate()
            .map(|(number, output)| match output {
                Rendered::Text { text, is_error } => div()
                    .id(SharedString::from(format!("output-{id}-{number}")))
                    .w_full()
                    .max_h(rems(24.))
                    .overflow_scroll()
                    .px_2()
                    .font_buffer(cx)
                    .text_buffer(cx)
                    .when(*is_error, |output| {
                        output.text_color(cx.theme().status().error)
                    })
                    .child(text.clone())
                    .into_any_element(),
                Rendered::Image(image) => div()
                    .px_2()
                    .child(img(image.clone()).max_w_full())
                    .into_any_element(),
            });
        h_flex()
            .w_full()
            .items_start()
            .gap_2()
            .child(
                v_flex()
                    .w_12()
                    .flex_none()
                    .items_end()
                    .gap_1()
                    .when(is_code, |gutter| {
                        gutter.child(
                            IconButton::new(("run-cell", id as usize), IconName::PlayOutlined)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Run Cell")))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(index) = this.index_of(id) {
                                        this.run_cell(index, cx);
                                    }
                                })),
                        )
                    })
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .border_l_2()
                    .border_color(border)
                    .pl_2()
                    .child(source)
                    .children(outputs),
            )
            .child(
                IconButton::new(("delete-cell", id as usize), IconName::Trash)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text(t!("Delete Cell")))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(index) = this.index_of(id) {
                            this.delete_cell(index, window, cx);
                        }
                    })),
            )
            .into_any_element()
    }
}

/// Consecutive pieces of a stream are one output, as Jupyter saves them.
fn append_output(outputs: &mut Vec<serde_json::Value>, output: serde_json::Value) {
    let is_stream = |value: &serde_json::Value| value["output_type"] == "stream";
    if is_stream(&output)
        && let Some(last) = outputs.last_mut()
        && is_stream(last)
        && last["name"] == output["name"]
    {
        let mut text = format::joined(&last["text"]);
        text.push_str(&format::joined(&output["text"]));
        last["text"] = text.into();
    } else {
        outputs.push(output);
    }
}

impl Render for NotebookView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kernel = match self.kernel_state {
            KernelState::Off => t!("Kernel not started"),
            KernelState::Starting => t!("Starting kernel…"),
            KernelState::Ready if self.running.is_empty() => t!("Kernel idle"),
            KernelState::Ready => t!("Kernel busy"),
        };
        let cells = self
            .cells
            .iter()
            .enumerate()
            .map(|(index, state)| self.render_cell(index, state, window, cx))
            .collect::<Vec<_>>();
        let button = |id: &'static str, label: SharedString| {
            Button::new(id, label).label_size(LabelSize::Small)
        };
        v_flex()
            .key_context("NotebookEditor")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .on_action(cx.listener(|this, _: &RunCell, _, cx| this.run_cell(this.current, cx)))
            .on_action(
                cx.listener(|this, _: &RunAndAdvance, window, cx| this.run_and_advance(window, cx)),
            )
            .on_action(cx.listener(|this, _: &RunAll, _, cx| this.run_all(cx)))
            .on_action(cx.listener(|this, _: &AddCodeCell, window, cx| {
                this.add_cell(CellKind::Code, window, cx)
            }))
            .on_action(cx.listener(|this, _: &AddMarkdownCell, window, cx| {
                this.add_cell(CellKind::Markdown, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteCell, window, cx| {
                this.delete_cell(this.current, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClearOutputs, _, cx| this.clear_outputs(cx)))
            .on_action(
                cx.listener(|this, _: &InterruptKernel, _, cx| this.send(Request::Interrupt, cx)),
            )
            .on_action(
                cx.listener(|this, _: &RestartKernel, _, cx| this.send(Request::Restart, cx)),
            )
            .child(
                h_flex()
                    .p_1()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        button("run-all", t!("Run All"))
                            .on_click(cx.listener(|this, _, _, cx| this.run_all(cx))),
                    )
                    .child(button("add-code", t!("Add Code")).on_click(
                        cx.listener(|this, _, window, cx| {
                            this.add_cell(CellKind::Code, window, cx)
                        }),
                    ))
                    .child(
                        button("add-markdown", t!("Add Markdown")).on_click(cx.listener(
                            |this, _, window, cx| this.add_cell(CellKind::Markdown, window, cx),
                        )),
                    )
                    .child(
                        button("clear-outputs", t!("Clear Outputs"))
                            .on_click(cx.listener(|this, _, _, cx| this.clear_outputs(cx))),
                    )
                    .child(
                        button("interrupt", t!("Interrupt")).on_click(
                            cx.listener(|this, _, _, cx| this.send(Request::Interrupt, cx)),
                        ),
                    )
                    .child(
                        button("restart", t!("Restart")).on_click(
                            cx.listener(|this, _, _, cx| this.send(Request::Restart, cx)),
                        ),
                    )
                    .child(div().flex_1())
                    .child(
                        Label::new(kernel)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .children(self.status.clone().map(|status| {
                div().px_2().py_1().child(
                    Label::new(status)
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
            }))
            .child(
                v_flex()
                    .id("notebook-cells")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .p_3()
                    .gap_3()
                    .children(cells),
            )
    }
}

impl EventEmitter<ItemEvent> for NotebookView {}

impl Focusable for NotebookView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.cells.get(self.current) {
            Some(cell) if cell.cell.kind != CellKind::Markdown || cell.editing => {
                cell.editor.focus_handle(cx)
            }
            _ => self.focus_handle.clone(),
        }
    }
}

impl Item for NotebookView {
    type Event = ItemEvent;

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.file
            .read(cx)
            .abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into()
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.file.entity_id(), self.file.read(cx))
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.file.read(cx).dirty
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _: SaveOptions,
        project: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let contents = match self.contents() {
            Ok(contents) => contents,
            Err(error) => return Task::ready(Err(error)),
        };
        let fs = project.read(cx).fs().clone();
        let path = self.file.read(cx).abs_path.clone();
        let known = self.file.read(cx).text.clone();
        cx.spawn(async move |this, cx| {
            // Another program's changes, such as Jupyter's own, aren't overwritten.
            if fs.is_file(&path).await {
                let on_disk = fs.load(&path).await?;
                anyhow::ensure!(
                    on_disk == *known,
                    "{}",
                    t!("The notebook changed on disk. Reload it before saving.")
                );
            }
            fs.atomic_write(path, contents.clone()).await?;
            this.update(cx, |this, cx| {
                // What was typed while writing is still to be saved.
                let unchanged = this.contents().ok().as_deref() == Some(contents.as_str());
                this.file.update(cx, |file, _| {
                    file.text = contents.into();
                    file.dirty = !unchanged;
                });
                cx.emit(ItemEvent::UpdateTab);
            })
        })
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let fs = project.read(cx).fs().clone();
        let path = self.file.read(cx).abs_path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let text = fs.load(&path).await?;
            let notebook = Notebook::parse(&text)?;
            this.update_in(cx, |this, window, cx| {
                this.notebook = notebook;
                this.load(window, cx);
                this.file.update(cx, |file, _| {
                    file.text = text.into();
                    file.dirty = false;
                });
                cx.emit(ItemEvent::UpdateTab);
                cx.notify();
            })
        })
    }
}

impl SerializableItem for NotebookView {
    fn serialized_item_kind() -> &'static str {
        "NotebookView"
    }

    fn deserialize(
        project: Entity<Project>,
        _: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = NotebookDb::global(cx);
        window.spawn(cx, async move |cx| {
            let path = db
                .path(item_id, workspace_id)?
                .context("no notebook path was saved")?;
            let (worktree, path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(path, false, cx)
                })
                .await?;
            let path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path,
            };
            let file = cx
                .update(|_, cx| {
                    <NotebookFile as project::ProjectItem>::try_open(&project, &path, cx)
                })?
                .context("not a notebook")?
                .await?;
            cx.update(|window, cx| cx.new(|cx| NotebookView::new(project, file, window, cx)))
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = NotebookDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "notebooks", &db, cx)
    }

    /// Unsaved changes aren't kept, so returning nothing for them makes closing ask.
    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        if self.file.read(cx).dirty {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let path = self.file.read(cx).abs_path.clone();
        let db = NotebookDb::global(cx);
        Some(cx.background_spawn(async move { db.save_path(item_id, workspace_id, path).await }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

impl ProjectItem for NotebookView {
    type Item = NotebookFile;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<NotebookFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(project, item, window, cx)
    }
}
