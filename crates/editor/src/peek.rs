use super::*;
use display_map::EditorMargins;
use ui::{HighlightedLabel, ListItem, ListItemSpacing};

const PEEK_HEIGHT_IN_LINES: u32 = 18;

pub(super) struct Peek {
    block_id: CustomBlockId,
    view: Entity<PeekView>,
}

#[derive(Clone, Copy)]
enum PeekKind {
    Definition,
    References,
}

struct PeekLocation {
    location: Location,
    range: Range<Point>,
    line: SharedString,
    line_highlight: Range<usize>,
}

#[derive(Clone)]
enum PeekRow {
    File { name: SharedString, count: usize },
    Location(usize),
}

/// Shows where a symbol is defined or used, between two lines of the editor it was opened from.
struct PeekView {
    parent: WeakEntity<Editor>,
    kind: PeekKind,
    locations: Vec<PeekLocation>,
    rows: Vec<PeekRow>,
    selected: usize,
    preview: Entity<Editor>,
    list_scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    margins: Arc<Mutex<EditorMargins>>,
}

impl Editor {
    pub fn peek_definition(
        &mut self,
        _: &PeekDefinition,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(definitions) = self.definition_locations_of_kind(GotoDefinitionKind::Symbol, cx)
        else {
            cx.propagate();
            return;
        };
        // Like Go to Definition, peeking at the definition itself shows its references.
        let references = self
            .project
            .clone()
            .and_then(|project| self.find_all_references_locations(&project, cx));
        let position = self.selections.newest_anchor().head();
        let peek = cx.spawn_in(window, async move |editor, cx| {
            let definitions = definitions.await?;
            let (kind, locations) = match references {
                Some(references) if definitions.is_empty() => {
                    (PeekKind::References, references.await?)
                }
                _ => (PeekKind::Definition, definitions),
            };
            editor.update_in(cx, |editor, window, cx| {
                editor.open_peek(kind, position, locations, window, cx);
            })
        });
        self.detach_peek(peek, window, cx);
    }

    pub fn peek_references(
        &mut self,
        _: &PeekReferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(references) = self
            .project
            .clone()
            .and_then(|project| self.find_all_references_locations(&project, cx))
        else {
            cx.propagate();
            return;
        };
        let position = self.selections.newest_anchor().head();
        let peek = cx.spawn_in(window, async move |editor, cx| {
            let locations = references.await?;
            editor.update_in(cx, |editor, window, cx| {
                editor.open_peek(PeekKind::References, position, locations, window, cx);
            })
        });
        self.detach_peek(peek, window, cx);
    }

    fn detach_peek(&self, peek: Task<Result<()>>, window: &mut Window, cx: &mut Context<Self>) {
        match self.workspace() {
            Some(workspace) => peek.detach_and_notify_err(workspace.downgrade(), window, cx),
            None => peek.detach_and_log_err(cx),
        }
    }

    fn open_peek(
        &mut self,
        kind: PeekKind,
        position: Anchor,
        locations: Vec<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.clone() else {
            return;
        };
        let locations = peek_locations(locations, cx);
        if locations.is_empty() {
            return;
        }
        let origin = self
            .buffer
            .read(cx)
            .text_anchor_for_position(position, cx)
            .map(|(buffer, position)| {
                let row = position.to_point(buffer.read(cx)).row;
                (buffer, row)
            });
        // Start from the result closest to the cursor, as its surroundings are already familiar.
        let selected = origin
            .and_then(|(buffer, row)| {
                locations
                    .iter()
                    .enumerate()
                    .filter(|(_, location)| location.location.buffer == buffer)
                    .min_by_key(|(_, location)| location.range.start.row.abs_diff(row))
                    .map(|(index, _)| index)
            })
            .unwrap_or(0);

        let Some(buffer) = locations
            .get(selected)
            .map(|location| location.location.buffer.clone())
        else {
            return;
        };

        self.close_peek(window, cx);
        let parent = cx.weak_entity();
        let workspace = self.workspace.clone();
        let preview = cx.new(|cx| peek_preview(buffer, Some(project), workspace, window, cx));
        let view =
            cx.new(|cx| PeekView::new(parent, preview, kind, locations, selected, window, cx));
        let block_ids = self.insert_blocks(
            [BlockProperties {
                placement: BlockPlacement::Below(position),
                height: Some(PEEK_HEIGHT_IN_LINES),
                style: BlockStyle::Sticky,
                render: Arc::new({
                    let view = view.clone();
                    move |cx| {
                        *view.read(cx).margins.lock() = *cx.margins;
                        // Blocks shrink to fit their content, so the height has to be explicit.
                        div()
                            .w_full()
                            .h(PEEK_HEIGHT_IN_LINES as f32 * cx.line_height)
                            .child(view.clone())
                            .into_any_element()
                    }
                }),
                priority: 0,
            }],
            None,
            cx,
        );
        let Some(block_id) = block_ids.into_iter().next() else {
            return;
        };
        view.focus_handle(cx).focus(window, cx);
        self.peek = Some(Peek { block_id, view });
        self.scroll_to_show_peek(position, window, cx);
    }

    fn scroll_to_show_peek(
        &mut self,
        position: Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(visible_lines) = self.visible_line_count() else {
            return;
        };
        let snapshot = self.display_snapshot(cx);
        let cursor = position.to_display_point(&snapshot);
        let cursor_row = cursor.row().as_f64();
        let sticky_headers = self.visible_sticky_header_count_for_point(&snapshot, cursor, cx);
        let peek_bottom = cursor_row + 1. + PEEK_HEIGHT_IN_LINES as f64;
        let mut scroll_position = self.scroll_position(cx);
        let target = (peek_bottom - visible_lines).min(cursor_row - sticky_headers as f64);
        if target > scroll_position.y {
            scroll_position.y = target;
            self.set_scroll_position(scroll_position, window, cx);
        }
    }

    /// The number of results and the position that the preview shows.
    #[cfg(test)]
    pub(super) fn peek_state_for_test(&self, cx: &mut App) -> Option<(usize, Point)> {
        let view = self.peek.as_ref()?.view.clone();
        let (count, preview) = {
            let view = view.read(cx);
            (view.locations.len(), view.preview.clone())
        };
        let position = preview.update(cx, |preview, cx| {
            let snapshot = preview.display_snapshot(cx);
            preview.selections.newest::<Point>(&snapshot).head()
        });
        Some((count, position))
    }

    /// Returns whether there was a peek view to close.
    pub(super) fn close_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(peek) = self.peek.take() else {
            return false;
        };
        if peek.view.focus_handle(cx).contains_focused(window, cx) {
            self.focus_handle.focus(window, cx);
        }
        self.remove_blocks(HashSet::from_iter([peek.block_id]), None, cx);
        true
    }
}

fn peek_locations(locations: Vec<Location>, cx: &App) -> Vec<PeekLocation> {
    let mut locations: Vec<_> = locations
        .into_iter()
        .map(|location| {
            let buffer = location.buffer.read(cx);
            let range = location.range.to_point(buffer);
            // Some language servers return reversed ranges.
            let range = range.start.min(range.end)..range.end.max(range.start);
            let row = range.start.row;
            let line: String = buffer
                .text_for_range(Point::new(row, 0)..Point::new(row, buffer.line_len(row)))
                .collect();
            let indent = line.len() - line.trim_start().len();
            let text = line.trim();
            let start = (range.start.column as usize)
                .saturating_sub(indent)
                .min(text.len());
            let end = if range.end.row == row {
                (range.end.column as usize)
                    .saturating_sub(indent)
                    .clamp(start, text.len())
            } else {
                text.len()
            };
            PeekLocation {
                location,
                range,
                line: SharedString::from(text.to_string()),
                line_highlight: start..end,
            }
        })
        .collect();
    let path = |location: &PeekLocation| {
        location
            .location
            .buffer
            .read(cx)
            .file()
            .map(|file| file.full_path(cx))
    };
    locations.sort_by_cached_key(|location| {
        (
            path(location),
            location.location.buffer.entity_id(),
            location.range.start,
            location.range.end,
        )
    });
    locations.dedup_by(|a, b| a.location.buffer == b.location.buffer && a.range == b.range);
    locations
}

fn file_name(buffer: &Entity<Buffer>, cx: &App) -> SharedString {
    buffer
        .read(cx)
        .file()
        .map(|file| file.path().display(file.path_style(cx)).to_string().into())
        .unwrap_or_else(|| t!("untitled"))
}

fn peek_preview(
    buffer: Entity<Buffer>,
    project: Option<Entity<Project>>,
    workspace: Option<(WeakEntity<Workspace>, Option<WorkspaceId>)>,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Editor {
    let mut editor = Editor::for_buffer(buffer, project, window, cx);
    // Go to Definition and the like need a workspace to open files in.
    editor.workspace = workspace;
    editor.set_read_only(true);
    editor.set_should_serialize(false, cx);
    editor.set_minimap_visibility(MinimapVisibility::Disabled, window, cx);
    editor.disable_mouse_wheel_zoom();
    editor
}

impl PeekView {
    fn new(
        parent: WeakEntity<Editor>,
        preview: Entity<Editor>,
        kind: PeekKind,
        locations: Vec<PeekLocation>,
        selected: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut rows = Vec::new();
        for (buffer, group) in &locations
            .iter()
            .enumerate()
            .chunk_by(|(_, location)| location.location.buffer.clone())
        {
            let indices: Vec<_> = group.map(|(index, _)| index).collect();
            rows.push(PeekRow::File {
                name: file_name(&buffer, cx),
                count: indices.len(),
            });
            rows.extend(indices.into_iter().map(PeekRow::Location));
        }
        let mut this = Self {
            parent,
            preview,
            kind,
            locations,
            rows,
            selected,
            list_scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            margins: Arc::new(Mutex::new(EditorMargins::default())),
        };
        this.show_selected(window, cx);
        this
    }

    fn show_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = self.locations.get(self.selected) else {
            return;
        };
        let buffer = location.location.buffer.clone();
        let range = location.range.clone();
        if self
            .preview
            .read(cx)
            .buffer
            .read(cx)
            .as_singleton()
            .as_ref()
            != Some(&buffer)
        {
            let (project, workspace) = {
                let preview = self.preview.read(cx);
                (preview.project.clone(), preview.workspace.clone())
            };
            let had_focus = self.preview.focus_handle(cx).is_focused(window);
            self.preview = cx.new(|cx| peek_preview(buffer, project, workspace, window, cx));
            if had_focus {
                self.preview.focus_handle(cx).focus(window, cx);
            }
        }
        self.preview.update(cx, |editor, cx| {
            let snapshot = editor.buffer.read(cx).snapshot(cx);
            let highlight = snapshot.anchor_before(range.start)..snapshot.anchor_after(range.end);
            editor.highlight_background(
                HighlightKey::Editor,
                &[highlight],
                |_, theme| theme.colors().editor_document_highlight_read_background,
                cx,
            );
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()).nav_history(false),
                window,
                cx,
                |selections| selections.select_ranges([range.start..range.start]),
            );
        });
        if let Some(row) = self
            .rows
            .iter()
            .position(|row| matches!(row, PeekRow::Location(index) if *index == self.selected))
        {
            self.list_scroll_handle
                .scroll_to_item(row, gpui::ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = index;
        self.show_selected(window, cx);
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.select((self.selected + 1) % self.locations.len(), window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.locations.len();
        self.select((self.selected + count - 1) % count, window, cx);
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parent = self.parent.clone();
        // The parent reads this view's focus while closing it.
        window.defer(cx, move |window, cx| {
            parent
                .update(cx, |editor, cx| {
                    editor.close_peek(window, cx);
                })
                .log_err();
        });
    }

    fn open_selected(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(location) = self.locations.get(self.selected) else {
            return;
        };
        let location = location.location.clone();
        let parent = self.parent.clone();
        window.defer(cx, move |window, cx| {
            parent
                .update(cx, |editor, cx| {
                    editor.close_peek(window, cx);
                    editor
                        .open_location(location, false, window, cx)
                        .detach_and_log_err(cx);
                })
                .log_err();
        });
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match self.kind {
            PeekKind::Definition if self.locations.len() == 1 => t!("Definition"),
            PeekKind::Definition => t!("Definitions"),
            PeekKind::References => t!("References"),
        };
        let file = self
            .locations
            .get(self.selected)
            .map(|location| file_name(&location.location.buffer, cx));
        h_flex()
            .flex_none()
            .w_full()
            .px_2()
            .py_0p5()
            .gap_2()
            .justify_between()
            .bg(cx.theme().colors().editor_subheader_background)
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .min_w_0()
                    .gap_2()
                    .children(file.map(|file| Label::new(file).size(LabelSize::Small).truncate()))
                    .child(
                        Label::new(if self.locations.len() == 1 {
                            title
                        } else {
                            format!("{title} ({}/{})", self.selected + 1, self.locations.len())
                                .into()
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                    ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_0p5()
                    .child(
                        IconButton::new("peek-open", IconName::ArrowUpRight)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = self.focus_handle.clone();
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        t!("Open File"),
                                        &menu::Confirm,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_selected(&menu::Confirm, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("peek-close", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = self.focus_handle.clone();
                                move |_, cx| {
                                    Tooltip::for_action_in(
                                        t!("Close"),
                                        &menu::Cancel,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
    }

    fn render_row(&self, row: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(match self.rows.get(row)?.clone() {
            PeekRow::File { name, count } => h_flex()
                .px_2()
                .gap_1()
                .justify_between()
                .child(Label::new(name).size(LabelSize::Small).truncate_start())
                .child(
                    Label::new(count.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .flex_none(),
                )
                .into_any_element(),
            PeekRow::Location(index) => {
                let location = self.locations.get(index)?;
                ListItem::new(("peek-location", index))
                    .spacing(ListItemSpacing::ExtraDense)
                    .inset(true)
                    .indent_level(1)
                    .toggle_state(index == self.selected)
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.select(index, window, cx);
                        if event.click_count() > 1 {
                            this.open_selected(&menu::Confirm, window, cx);
                        } else {
                            this.focus_handle.focus(window, cx);
                        }
                    }))
                    .child(
                        HighlightedLabel::from_ranges(
                            location.line.clone(),
                            vec![location.line_highlight.clone()],
                        )
                        .size(LabelSize::Small)
                        .truncate(),
                    )
                    .into_any_element()
            }
        })
    }
}

impl Focusable for PeekView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PeekView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let right_margin = self.margins.lock().right;
        let ui_font_size = ThemeSettings::get_global(cx).ui_font_size(cx);
        div().size_full().pr(right_margin).child(
            v_flex()
                .id("peek-view")
                .debug_selector(|| "peek-view".into())
                .key_context("PeekView")
                .track_focus(&self.focus_handle)
                .on_action(cx.listener(Self::select_next))
                .on_action(cx.listener(Self::select_previous))
                .on_action(cx.listener(Self::open_selected))
                .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.close(window, cx)))
                .on_action(cx.listener(|this, _: &Cancel, window, cx| this.close(window, cx)))
                .occlude()
                .size_full()
                .bg(cx.theme().colors().editor_background)
                .border_y_1()
                .border_color(cx.theme().status().info_border)
                .child(WithRemSize::new(ui_font_size).child(self.render_header(cx)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .items_stretch()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(self.preview.clone()),
                        )
                        .when(self.locations.len() > 1, |this| {
                            this.child(
                                WithRemSize::new(ui_font_size)
                                    .w(relative(0.3))
                                    .h_full()
                                    .flex_none()
                                    .border_l_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .child(
                                        gpui::uniform_list(
                                            "peek-locations",
                                            self.rows.len(),
                                            cx.processor(|this, range: Range<usize>, _, cx| {
                                                range
                                                    .filter_map(|row| this.render_row(row, cx))
                                                    .collect::<Vec<_>>()
                                            }),
                                        )
                                        .track_scroll(&self.list_scroll_handle)
                                        .size_full(),
                                    ),
                            )
                        }),
                ),
        )
    }
}
