//! A hex editor: offsets, bytes and their text, with editing, search and a data inspector.

mod buffer;

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    Action, App, Bounds, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Pixels,
    ScrollWheelEvent, Task, canvas, prelude::*,
};
use i18n::t;
use project::Project;
use schemars::JsonSchema;
use serde::Deserialize;
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{
    Workspace,
    invalid_item_view::InvalidItemView,
    item::{Item, ItemEvent, SaveOptions},
};

pub use buffer::Buffer;

const BYTES_PER_ROW: u64 = 16;
const ROW_HEIGHT: f32 = 20.;

/// Opens a file in the hex editor.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = hex_editor)]
#[serde(deny_unknown_fields)]
pub struct OpenFile {
    /// The file's absolute path. Without it, the active file.
    #[serde(default)]
    pub path: Option<PathBuf>,
}

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(open_file);
    })
    .detach();
}

fn open_file(
    workspace: &mut Workspace,
    action: &OpenFile,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // The tab that says a file can't be opened is the one the hex editor takes the place of.
    let unopened = workspace
        .active_item(cx)
        .and_then(|item| item.downcast::<InvalidItemView>());
    let path = action.path.clone().or_else(|| {
        if let Some(unopened) = &unopened {
            return Some(unopened.read(cx).abs_path.to_path_buf());
        }
        let project_path = workspace.active_item(cx)?.project_path(cx)?;
        workspace
            .project()
            .read(cx)
            .absolute_path(&project_path, cx)
    });
    let result = (|| {
        anyhow::ensure!(
            workspace.project().read(cx).is_local(),
            "the hex editor only opens files on this machine"
        );
        let path = path.context("there is no file to open")?;
        let existing = workspace
            .items_of_type::<HexEditor>(cx)
            .find(|item| item.read(cx).buffer.path() == path);
        if let Some(existing) = existing {
            workspace.activate_item(&existing, true, true, window, cx);
        } else {
            let buffer = Buffer::open(&path)?;
            let item = cx.new(|cx| HexEditor::new(buffer, window, cx));
            workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
        }
        if let Some(unopened) = unopened.filter(|unopened| *unopened.read(cx).abs_path == *path) {
            workspace.active_pane().update(cx, |pane, cx| {
                pane.remove_item(unopened.entity_id(), false, false, window, cx)
            });
        }
        anyhow::Ok(())
    })();
    if let Err(error) = result {
        workspace.show_error(error, cx);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Column {
    Hex,
    Text,
}

pub struct HexEditor {
    buffer: Buffer,
    /// The byte the cursor is on; equal to the length at the end of the file.
    cursor: u64,
    /// The other end of the selection.
    anchor: u64,
    column: Column,
    /// Whether one hex digit of the byte at the cursor has been typed.
    half_typed: bool,
    /// Whether typing adds bytes rather than writing over them.
    insert_mode: bool,
    top_row: u64,
    visible_rows: u64,
    scroll_remainder: f32,
    query: Entity<Editor>,
    /// What the query field is for, while it is open.
    query_kind: Option<QueryKind>,
    message: Option<SharedString>,
    /// Replaced, and so cancelled, by the next search.
    search: Task<()>,
    focus_handle: FocusHandle,
}

#[derive(Clone, Copy, PartialEq)]
enum QueryKind {
    GoTo,
    Find,
}

/// The bytes a search looks for: hex digit pairs such as `de ad`, or the text itself.
fn needle(query: &str) -> Vec<u8> {
    let digits = query.split_whitespace().collect::<String>();
    let is_hex = query.trim().contains(' ') || digits.starts_with("0x");
    let digits = digits.strip_prefix("0x").unwrap_or(&digits);
    if is_hex
        && digits.len() % 2 == 0
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_hexdigit())
    {
        (0..digits.len())
            .step_by(2)
            .filter_map(|start| {
                let pair = digits.get(start..start + 2)?;
                u8::from_str_radix(pair, 16).ok()
            })
            .collect()
    } else {
        query.as_bytes().to_vec()
    }
}

/// An offset typed as decimal, or as hex after `0x`.
fn parse_offset(text: &str) -> Option<u64> {
    let text = text.trim();
    match text.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// What the bytes at the cursor read as, in little-endian order.
fn inspect(bytes: &[u8]) -> Vec<(&'static str, String)> {
    let mut values = Vec::new();
    if let Some(&byte) = bytes.first() {
        values.push(("u8", byte.to_string()));
        values.push(("i8", (byte as i8).to_string()));
    }
    if let Some(Ok(bytes)) = bytes.get(..2).map(<[u8; 2]>::try_from) {
        values.push(("u16", u16::from_le_bytes(bytes).to_string()));
        values.push(("i16", i16::from_le_bytes(bytes).to_string()));
    }
    if let Some(Ok(bytes)) = bytes.get(..4).map(<[u8; 4]>::try_from) {
        values.push(("u32", u32::from_le_bytes(bytes).to_string()));
        values.push(("i32", i32::from_le_bytes(bytes).to_string()));
        values.push(("f32", format!("{:e}", f32::from_le_bytes(bytes))));
    }
    if let Some(Ok(bytes)) = bytes.get(..8).map(<[u8; 8]>::try_from) {
        values.push(("u64", u64::from_le_bytes(bytes).to_string()));
        values.push(("f64", format!("{:e}", f64::from_le_bytes(bytes))));
    }
    values
}

impl HexEditor {
    fn new(buffer: Buffer, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            buffer,
            cursor: 0,
            anchor: 0,
            column: Column::Hex,
            half_typed: false,
            insert_mode: false,
            top_row: 0,
            visible_rows: 1,
            scroll_remainder: 0.,
            query: cx.new(|cx| Editor::single_line(window, cx)),
            query_kind: None,
            message: None,
            search: Task::ready(()),
            focus_handle: cx.focus_handle(),
        }
    }

    fn selection(&self) -> (u64, u64) {
        (self.cursor.min(self.anchor), self.cursor.max(self.anchor))
    }

    fn move_to(&mut self, offset: u64, extend: bool, cx: &mut Context<Self>) {
        self.cursor = offset.min(self.buffer.len());
        if !extend {
            self.anchor = self.cursor;
        }
        self.half_typed = false;
        self.message = None;
        let row = self.cursor / BYTES_PER_ROW;
        if row < self.top_row {
            self.top_row = row;
        } else if row >= self.top_row + self.visible_rows {
            self.top_row = row + 1 - self.visible_rows;
        }
        cx.notify();
    }

    fn edited(&mut self, cx: &mut Context<Self>) {
        cx.emit(ItemEvent::UpdateTab);
        cx.emit(ItemEvent::Edit);
        cx.notify();
    }

    fn type_character(&mut self, character: char, cx: &mut Context<Self>) {
        let insert = self.insert_mode || self.cursor == self.buffer.len();
        match self.column {
            Column::Text => {
                let mut bytes = [0; 4];
                let bytes = character.encode_utf8(&mut bytes).as_bytes();
                let removed = if insert { 0 } else { bytes.len() as u64 };
                self.buffer.replace(self.cursor, removed, bytes);
                self.move_to(self.cursor + bytes.len() as u64, false, cx);
            }
            Column::Hex => {
                let Some(digit) = character.to_digit(16) else {
                    return;
                };
                let digit = digit as u8;
                if self.half_typed {
                    let first = match self.buffer.read(self.cursor, 1) {
                        Ok(bytes) => bytes.first().copied().unwrap_or_default(),
                        Err(error) => {
                            self.message = Some(error.to_string().into());
                            cx.notify();
                            return;
                        }
                    };
                    self.buffer
                        .replace(self.cursor, 1, &[(first & 0xf0) | digit]);
                    self.move_to(self.cursor + 1, false, cx);
                } else {
                    let low = if insert {
                        0
                    } else {
                        self.buffer
                            .read(self.cursor, 1)
                            .ok()
                            .and_then(|bytes| bytes.first().copied())
                            .map_or(0, |byte| byte & 0x0f)
                    };
                    let removed = if insert { 0 } else { 1 };
                    self.buffer
                        .replace(self.cursor, removed, &[(digit << 4) | low]);
                    self.anchor = self.cursor;
                    self.half_typed = true;
                }
            }
        }
        self.edited(cx);
    }

    fn delete(&mut self, before: bool, cx: &mut Context<Self>) {
        let (start, end) = self.selection();
        let (offset, count) = if start != end {
            (start, end - start + 1)
        } else if before {
            if self.cursor == 0 {
                return;
            }
            (self.cursor - 1, 1)
        } else {
            (self.cursor, 1)
        };
        self.buffer.replace(offset, count, &[]);
        self.move_to(offset, false, cx);
        self.edited(cx);
    }

    fn open_query(&mut self, kind: QueryKind, window: &mut Window, cx: &mut Context<Self>) {
        self.query_kind = Some(kind);
        self.query.update(cx, |query, cx| {
            let placeholder = match kind {
                QueryKind::GoTo => t!("Offset, such as 1024 or 0x400"),
                QueryKind::Find => t!("Text, or bytes such as de ad be ef"),
            };
            query.set_placeholder_text(&placeholder, window, cx);
            query.select_all(&Default::default(), window, cx);
        });
        window.focus(&self.query.focus_handle(cx), cx);
        cx.notify();
    }

    fn confirm_query(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.query_kind else {
            return;
        };
        let text = self.query.read(cx).text(cx);
        match kind {
            QueryKind::GoTo => {
                if let Some(offset) = parse_offset(&text) {
                    self.close_query(window, cx);
                    self.move_to(offset, false, cx);
                } else {
                    self.message = Some(t!("Not an offset"));
                }
            }
            QueryKind::Find => {
                let needle = needle(&text);
                // From just after the match that is selected, to find the next one.
                let (start, end) = self.selection();
                let from = if start == end { start } else { start + 1 };
                let buffer = self.buffer.snapshot();
                let length = needle.len() as u64;
                let found = cx.background_spawn(async move { buffer.find(&needle, from) });
                self.search = cx.spawn(async move |this, cx| {
                    let found = found.await;
                    this.update(cx, |this, cx| {
                        match found {
                            Ok(Some(found)) => {
                                this.move_to(found + length - 1, false, cx);
                                this.anchor = found;
                            }
                            Ok(None) => this.message = Some(t!("Not found")),
                            Err(error) => this.message = Some(error.to_string().into()),
                        }
                        cx.notify();
                    })
                    .log_err();
                });
            }
        }
        cx.notify();
    }

    fn close_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_kind = None;
        self.message = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn cancel_query(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.close_query(window, cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.query_kind.is_some() {
            return;
        }
        let keystroke = &event.keystroke;
        let shift = keystroke.modifiers.shift;
        let secondary = keystroke.modifiers.secondary();
        let page = self.visible_rows.max(1) * BYTES_PER_ROW;
        let len = self.buffer.len();
        match keystroke.key.as_str() {
            "left" => self.move_to(self.cursor.saturating_sub(1), shift, cx),
            "right" => self.move_to(self.cursor + 1, shift, cx),
            "up" => self.move_to(self.cursor.saturating_sub(BYTES_PER_ROW), shift, cx),
            "down" => self.move_to(self.cursor.saturating_add(BYTES_PER_ROW), shift, cx),
            "pageup" => self.move_to(self.cursor.saturating_sub(page), shift, cx),
            "pagedown" => self.move_to(self.cursor.saturating_add(page), shift, cx),
            "home" if secondary => self.move_to(0, shift, cx),
            "end" if secondary => self.move_to(len, shift, cx),
            "home" => self.move_to(self.cursor - self.cursor % BYTES_PER_ROW, shift, cx),
            "end" => self.move_to(
                self.cursor - self.cursor % BYTES_PER_ROW + BYTES_PER_ROW - 1,
                shift,
                cx,
            ),
            "tab" => {
                self.column = match self.column {
                    Column::Hex => Column::Text,
                    Column::Text => Column::Hex,
                };
                self.half_typed = false;
                cx.notify();
            }
            "insert" => {
                self.insert_mode = !self.insert_mode;
                cx.notify();
            }
            "backspace" => self.delete(true, cx),
            "delete" => self.delete(false, cx),
            "z" if secondary => {
                let offset = if shift {
                    self.buffer.redo()
                } else {
                    self.buffer.undo()
                };
                if let Some(offset) = offset {
                    self.move_to(offset, false, cx);
                    self.edited(cx);
                }
            }
            "g" if secondary => self.open_query(QueryKind::GoTo, window, cx),
            "f" if secondary => self.open_query(QueryKind::Find, window, cx),
            _ => {
                let typed = keystroke
                    .key_char
                    .as_ref()
                    .and_then(|text| text.chars().next());
                match typed {
                    Some(character) if !secondary && !keystroke.modifiers.control => {
                        self.type_character(character, cx)
                    }
                    _ => return,
                }
            }
        }
        cx.stop_propagation();
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(ROW_HEIGHT)).y;
        self.scroll_remainder -= f32::from(delta) / ROW_HEIGHT;
        let rows = self.scroll_remainder.trunc();
        self.scroll_remainder -= rows;
        let last = self.buffer.len() / BYTES_PER_ROW;
        self.top_row = self.top_row.saturating_add_signed(rows as i64).min(last);
        cx.notify();
    }

    /// The rows in view, read from the file.
    fn render_rows(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let start = self.top_row * BYTES_PER_ROW;
        let bytes = self
            .buffer
            .read(start, ((self.visible_rows + 1) * BYTES_PER_ROW) as usize);
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => {
                return vec![
                    Label::new(error.to_string())
                        .color(Color::Error)
                        .into_any_element(),
                ];
            }
        };
        let (selected_start, selected_end) = self.selection();
        let selected = cx.theme().colors().element_selection_background;
        let cursor = cx.theme().colors().element_selected;
        let len = self.buffer.len();
        (0..=self.visible_rows)
            .map(|row| start + row * BYTES_PER_ROW)
            // The row after the last byte too, where the cursor can add to the end.
            .filter(|offset| *offset <= len)
            .map(|offset| {
                let cell = |index: u64, column: Column| {
                    let position = offset + index;
                    let byte = bytes.get((position - start) as usize).copied();
                    let text: SharedString = match (column, byte) {
                        (Column::Hex, Some(byte)) => format!("{byte:02x}").into(),
                        (Column::Text, Some(byte)) if byte.is_ascii_graphic() => {
                            char::from(byte).to_string().into()
                        }
                        (Column::Text, Some(b' ')) => " ".into(),
                        (Column::Text, Some(_)) => "·".into(),
                        (_, None) => " ".into(),
                    };
                    let is_cursor = position == self.cursor;
                    let is_selected = position >= selected_start
                        && position <= selected_end
                        && selected_start != selected_end;
                    div()
                        .id((
                            if column == Column::Hex { "hex" } else { "text" },
                            position as usize,
                        ))
                        .flex()
                        .justify_center()
                        .w(px(if column == Column::Hex { 22. } else { 9. }))
                        .when(is_selected, |cell| cell.bg(selected))
                        .when(is_cursor && column == self.column, |cell| cell.bg(cursor))
                        .when(is_cursor && column != self.column, |cell| cell.bg(selected))
                        .child(text)
                        .on_click(
                            cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                                this.column = column;
                                window.focus(&this.focus_handle, cx);
                                this.query_kind = None;
                                this.move_to(position, event.modifiers().shift, cx);
                            }),
                        )
                };
                h_flex()
                    .h(px(ROW_HEIGHT))
                    .gap_4()
                    .child(
                        div()
                            .text_color(cx.theme().colors().text_muted)
                            .child(format!("{offset:08x}")),
                    )
                    .child(h_flex().children((0..BYTES_PER_ROW).map(|index| {
                        cell(index, Column::Hex)
                            // A wider gap in the middle, to count by.
                            .when(index == 8, |cell| cell.ml_2())
                    })))
                    .child(
                        h_flex()
                            .children((0..BYTES_PER_ROW).map(|index| cell(index, Column::Text))),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn status(&self) -> String {
        let (start, end) = self.selection();
        let mut status = format!(
            "0x{:x} ({}) / {}",
            self.cursor,
            self.cursor,
            self.buffer.len()
        );
        if start != end {
            status.push_str(&format!("  [{}]", end - start + 1));
        }
        if let Ok(bytes) = self.buffer.read(start, 8) {
            for (name, value) in inspect(&bytes) {
                status.push_str(&format!("   {name} {value}"));
            }
        }
        status
    }
}

impl Render for HexEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let font = ThemeSettings::get_global(cx).buffer_font.family.clone();
        let view = cx.entity();
        let rows = self.render_rows(cx);
        v_flex()
            .key_context("HexEditor")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(Self::confirm_query))
            .on_action(cx.listener(Self::cancel_query))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .font_family(font)
            .text_sm()
            .when_some(self.query_kind, |this, _| {
                this.child(
                    div()
                        .p_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border)
                        .child(self.query.clone()),
                )
            })
            .child(
                v_flex()
                    .id("hex-rows")
                    .flex_1()
                    .overflow_hidden()
                    .px_3()
                    .py_1()
                    .on_scroll_wheel(cx.listener(Self::scroll))
                    .child(
                        // Measures how many rows fit.
                        canvas(
                            move |bounds: Bounds<Pixels>, _, cx| {
                                let rows = (f32::from(bounds.size.height) / ROW_HEIGHT) as u64;
                                view.update(cx, |this, cx| {
                                    if this.visible_rows != rows.max(1) {
                                        this.visible_rows = rows.max(1);
                                        cx.notify();
                                    }
                                });
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .children(rows),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_1()
                    .flex_wrap()
                    .gap_4()
                    .border_t_1()
                    .border_color(cx.theme().colors().border)
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted)
                    .child(if self.insert_mode {
                        t!("Insert").to_string()
                    } else {
                        t!("Overwrite").to_string()
                    })
                    .child(self.status())
                    .children(
                        self.message
                            .clone()
                            .map(|message| Label::new(message).color(Color::Warning)),
                    ),
            )
    }
}

impl EventEmitter<ItemEvent> for HexEditor {}

impl Focusable for HexEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for HexEditor {
    type Event = ItemEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let name = self
            .buffer
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{name} (hex)").into()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.buffer.path().to_string_lossy().into_owned().into())
    }

    fn is_dirty(&self, _: &App) -> bool {
        self.buffer.is_dirty()
    }

    fn can_save(&self, _: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _: SaveOptions,
        _: Entity<Project>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let buffer = self.buffer.snapshot();
        let revision = buffer.revision();
        let written = cx.background_spawn(async move { buffer.write() });
        cx.spawn(async move |this, cx| {
            written.await?;
            this.update(cx, |this, cx| {
                this.buffer.saved(revision);
                this.edited(cx);
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use std::fs;

    #[test]
    fn test_needle_and_offset() {
        assert_eq!(needle("de ad"), [0xde, 0xad]);
        assert_eq!(needle("0xdead"), [0xde, 0xad]);
        assert_eq!(needle("dead"), b"dead");
        assert_eq!(needle("two words"), b"two words");
        assert_eq!(parse_offset("0x10"), Some(16));
        assert_eq!(parse_offset(" 10 "), Some(10));
        assert_eq!(parse_offset("ten"), None);
    }

    #[gpui::test]
    async fn test_typing_and_saving(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("data.bin");
        fs::write(&path, b"abcd").unwrap();

        let filesystem = FakeFs::new(cx.executor());
        let project = Project::test(filesystem, [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        workspace.update_in(cx, |workspace, window, cx| {
            open_file(
                workspace,
                &OpenFile {
                    path: Some(path.clone()),
                },
                window,
                cx,
            )
        });
        cx.run_until_parked();
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<HexEditor>(cx)
                .expect("the file opens in the hex editor")
        });

        let type_keys = |keys: &str, cx: &mut VisualTestContext| cx.simulate_keystrokes(keys);
        // Overwrites the first byte by its digits, then a character in the text column.
        type_keys("4 1", cx);
        type_keys("tab z", cx);
        assert!(editor.read_with(cx, |editor, cx| editor.is_dirty(cx)));
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.buffer.read(0, 4).unwrap(), b"Azcd");
        });
        type_keys("backspace", cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.buffer.read(0, 4).unwrap(), b"Acd");
        });
        type_keys("cmd-z", cx);
        editor.update_in(cx, |editor, window, cx| {
            let save = editor.save(SaveOptions::default(), project.clone(), window, cx);
            save.detach_and_log_err(cx);
        });
        cx.run_until_parked();
        assert_eq!(fs::read(&path).unwrap(), b"Azcd");
        assert!(!editor.read_with(cx, |editor, cx| editor.is_dirty(cx)));
    }
}
