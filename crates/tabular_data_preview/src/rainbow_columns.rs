//! Colors the columns of CSV and TSV files in the editor, as VS Code does with the Rainbow CSV
//! extension: ten colors from the theme, cycling by column, the header included.

use settings::{RegisterSetting, Settings, SettingsStore};
use std::{ops::Range, sync::Arc};

use editor::{Addon, Editor, EditorEvent, HighlightKey};
use gpui::{
    App, AppContext as _, ClipboardItem, Context, Entity, HighlightStyle, Subscription, Task,
    Window, actions,
};
use i18n::t;
use language::{Diagnostic, DiagnosticEntry, DiagnosticMessage, DiagnosticSet, LanguageServerId};
use lsp::DiagnosticSeverity;
use text::{Point, PointUtf16};
use ui::{Label, LabelSize, prelude::*};
use workspace::{HideStatusItem, ItemHandle, StatusItemView};

const COLORS: usize = 10;
const SEPARATORS: [char; 4] = [',', ';', '\t', '|'];
/// Rows colored at least, before the editor knows how many it shows.
const MIN_ROWS: u32 = 100;
const SPARE_ROWS: u32 = 20;

/// The rows that begin inside a quoted field, in order, with the field's column.
type QuotedRows = Arc<Vec<(u32, usize)>>;

actions!(
    csv,
    [
        /// Copies the CSV or TSV file as a Markdown table.
        CopyAsMarkdownTable,
        /// Pads the columns of the CSV or TSV file so that they line up.
        AlignColumns,
        /// Removes the spaces around the fields of the CSV or TSV file.
        ShrinkColumns
    ]
);

#[derive(Clone, Copy, RegisterSetting)]
struct CsvSettings {
    rainbow_columns: bool,
    lint: bool,
    cursor_info: bool,
    alternating_rows: bool,
}

impl Settings for CsvSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let csv = content.csv.clone().unwrap_or_default();
        Self {
            rainbow_columns: csv.rainbow_columns.unwrap_or(true),
            lint: csv.lint.unwrap_or(true),
            cursor_info: csv.cursor_info.unwrap_or(true),
            alternating_rows: csv.alternating_rows.unwrap_or(false),
        }
    }
}

enum AlternatingRows {}

#[derive(Default)]
struct RainbowColumns {
    /// The buffer's edit count the separator and `quoted_rows` are of.
    version: Option<usize>,
    separator: char,
    quoted_rows: QuotedRows,
    colored_rows: Range<u32>,
    scan: Option<Task<()>>,
}

impl Addon for RainbowColumns {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, _, cx| {
        if !editor.mode().is_full() {
            return;
        }
        editor.register_addon(RainbowColumns::default());
        let weak = cx.weak_entity();
        editor
            .register_action(move |_: &AlignColumns, window, cx| {
                weak.update(cx, |editor, cx| rewrite_buffer(editor, align, window, cx))
                    .ok();
            })
            .detach();
        let weak = cx.weak_entity();
        editor
            .register_action(move |_: &ShrinkColumns, window, cx| {
                weak.update(cx, |editor, cx| rewrite_buffer(editor, shrink, window, cx))
                    .ok();
            })
            .detach();
        let weak = cx.weak_entity();
        editor
            .register_action(move |_: &CopyAsMarkdownTable, _, cx| {
                weak.update(cx, copy_as_markdown_table).ok();
            })
            .detach();
        cx.subscribe_self(|editor, event, cx| {
            if matches!(
                event,
                EditorEvent::BufferEdited | EditorEvent::ScrollPositionChanged { .. }
            ) {
                refresh(editor, cx);
            }
        })
        .detach();
        cx.observe_global::<SettingsStore>(|editor, cx| {
            if let Some(state) = editor.addon_mut::<RainbowColumns>()
                && state.version.is_some()
            {
                // Read again from the start, with whatever the settings now say.
                state.version = None;
                refresh(editor, cx);
            }
        })
        .detach();
        // The file and the number of visible rows can arrive after the editor does.
        cx.observe_self(refresh).detach();
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            weak.update(cx, refresh).ok();
        });
    })
    .detach();
}

/// The separator of a file with this name, found in its first line when the name allows more
/// than one.
fn separator_for(file_name: &str, first_line: &str) -> Option<char> {
    let extension = file_name.rsplit_once('.')?.1.to_ascii_lowercase();
    match extension.as_str() {
        "tsv" | "tab" => Some('\t'),
        "psv" => Some('|'),
        "ssv" => Some(';'),
        "csv" => Some(
            SEPARATORS
                .into_iter()
                .map(|separator| {
                    let fields = split_line(first_line, separator, None).0.len();
                    (separator, fields)
                })
                // The first of equals wins, so a comma where nothing is separated.
                .rev()
                .max_by_key(|(_, fields)| *fields)
                .map_or(',', |(separator, _)| separator),
        ),
        _ => None,
    }
}

/// The fields of a line as their columns and byte ranges. `quoted` is the column of a quoted
/// field left open by the lines above; the second value is the one this line leaves open.
fn split_line(
    line: &str,
    separator: char,
    quoted: Option<usize>,
) -> (Vec<(usize, Range<usize>)>, Option<usize>) {
    let mut fields = Vec::new();
    let mut column = quoted.unwrap_or(0);
    let mut in_quotes = quoted.is_some();
    let mut start = 0;
    let mut characters = line.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if in_quotes {
            if character == '"' && characters.next_if(|(_, next)| *next == '"').is_none() {
                in_quotes = false;
            }
        } else if character == '"' && index == start {
            in_quotes = true;
        } else if character == separator {
            fields.push((column, start..index));
            column += 1;
            start = index + character.len_utf8();
        }
    }
    fields.push((column, start..line.len()));
    (fields, in_quotes.then_some(column))
}

fn quoted_rows<'a>(lines: impl Iterator<Item = &'a str>, separator: char) -> Vec<(u32, usize)> {
    let mut rows = Vec::new();
    let mut quoted = None;
    for (row, line) in lines.enumerate() {
        if let Some(column) = quoted {
            rows.push((row as u32, column));
        }
        if quoted.is_some() || line.contains('"') {
            quoted = split_line(line, separator, quoted).1;
        } else {
            quoted = None;
        }
    }
    rows
}

/// The rows whose number of fields differs from the header's, with that number. A record that
/// continues over several rows is counted once, at the row it starts on. Empty rows are left.
fn uneven_rows<'a>(lines: impl Iterator<Item = &'a str>, separator: char) -> Vec<(u32, usize)> {
    let mut expected = None;
    let mut uneven = Vec::new();
    let mut quoted = None;
    let mut record_row = 0;
    for (row, line) in lines.enumerate() {
        if quoted.is_none() {
            if line.trim_end_matches('\r').is_empty() {
                continue;
            }
            record_row = row as u32;
        }
        let (fields, left_open) = split_line(line, separator, quoted);
        quoted = left_open;
        if quoted.is_some() {
            continue;
        }
        let Some((last_column, _)) = fields.last() else {
            continue;
        };
        let count = last_column + 1;
        if *expected.get_or_insert(count) != count {
            uneven.push((record_row, count));
        }
    }
    uneven
}

/// No language server, so its diagnostics stay apart from theirs.
const LINT_ID: LanguageServerId = LanguageServerId(usize::MAX);
/// A file with another separator than the one found would otherwise warn on every row.
const MAX_WARNINGS: usize = 1000;

fn report_uneven_rows(
    editor: &mut Editor,
    snapshot: &text::BufferSnapshot,
    uneven: Vec<(u32, usize)>,
    cx: &mut Context<Editor>,
) {
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    let entries = uneven
        .into_iter()
        .take(MAX_WARNINGS)
        .enumerate()
        .map(|(index, (row, count))| {
            let end = snapshot.point_to_point_utf16(Point::new(row, snapshot.line_len(row)));
            DiagnosticEntry::new(
                PointUtf16::new(row, 0)..end,
                Diagnostic {
                    source: Some("CSV".into()),
                    severity: DiagnosticSeverity::WARNING,
                    message: DiagnosticMessage::plain(t!(
                        "Number of fields in this row is {count}, unlike the header's",
                        count = count
                    )),
                    group_id: index,
                    is_primary: true,
                    ..Default::default()
                },
            )
        });
    let diagnostics = DiagnosticSet::new(entries, snapshot);
    buffer.update(cx, |buffer, cx| {
        buffer.update_diagnostics(LINT_ID, diagnostics, cx)
    });
}

/// The records as a Markdown table whose first is the header. A quoted field loses its quotes,
/// and what would end a cell or a row is escaped.
fn markdown_table(text: &str, separator: char) -> String {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut quoted = None;
    for line in text.lines() {
        if quoted.is_none() && line.is_empty() {
            continue;
        }
        let continues = quoted.is_some();
        let (fields, left_open) = split_line(line, separator, quoted);
        quoted = left_open;
        if !continues {
            records.push(Vec::new());
        }
        let Some(record) = records.last_mut() else {
            continue;
        };
        for (column, range) in fields {
            match record.get_mut(column) {
                Some(field) => {
                    field.push('\n');
                    field.push_str(&line[range]);
                }
                None => record.push(line[range].to_string()),
            }
        }
    }
    let width = records.iter().map(Vec::len).max().unwrap_or(0);
    let mut table = String::new();
    for (index, record) in records.iter().enumerate() {
        table.push('|');
        for column in 0..width {
            let field = record.get(column).map_or("", String::as_str);
            let field = field
                .strip_prefix('"')
                .and_then(|field| field.strip_suffix('"'))
                .map_or_else(|| field.to_string(), |field| field.replace("\"\"", "\""));
            table.push(' ');
            table.push_str(&field.replace('|', "\\|").replace('\n', "<br>"));
            table.push_str(" |");
        }
        table.push('\n');
        if index == 0 {
            table.push('|');
            table.push_str(&" --- |".repeat(width));
            table.push('\n');
        }
    }
    table
}

fn copy_as_markdown_table(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(separator) = editor
        .addon::<RainbowColumns>()
        .filter(|state| state.version.is_some())
        .map(|state| state.separator)
    else {
        return;
    };
    let text = editor.buffer().read(cx).snapshot(cx).text();
    cx.write_to_clipboard(ClipboardItem::new_string(markdown_table(&text, separator)));
}

/// The text with every field padded to its column's widest, so that the separators line up.
/// Lines of a record that spans several rows are left as they are: padding them would change
/// the quoted text.
fn align(text: &str, separator: char) -> String {
    let lines = rows_with_fields(text, separator);
    let mut widths = Vec::new();
    for (line, fields) in &lines {
        let Some(fields) = fields else { continue };
        for (column, range) in fields {
            let width = line[range.clone()].trim().chars().count();
            match widths.get_mut(*column) {
                Some(widest) => *widest = width.max(*widest),
                None => widths.push(width),
            }
        }
    }
    rewrite(&lines, separator, |column, field, is_last| {
        let field = field.trim();
        let padding = widths
            .get(column)
            .map_or(0, |width| width.saturating_sub(field.chars().count()));
        let padding = if is_last { 0 } else { padding };
        format!("{field}{}", " ".repeat(padding))
    })
}

/// The text with the spaces around every field removed.
fn shrink(text: &str, separator: char) -> String {
    let lines = rows_with_fields(text, separator);
    rewrite(&lines, separator, |_, field, _| field.trim().to_string())
}

/// Each line with its fields, or without them when it is part of a record over several rows.
fn rows_with_fields(
    text: &str,
    separator: char,
) -> Vec<(&str, Option<Vec<(usize, Range<usize>)>>)> {
    let mut quoted = None;
    text.split('\n')
        .map(|line| {
            let continues = quoted.is_some();
            let (fields, left_open) = split_line(line, separator, quoted);
            quoted = left_open;
            let whole = !continues && left_open.is_none() && !line.is_empty();
            (line, whole.then_some(fields))
        })
        .collect()
}

fn rewrite(
    lines: &[(&str, Option<Vec<(usize, Range<usize>)>>)],
    separator: char,
    field_text: impl Fn(usize, &str, bool) -> String,
) -> String {
    lines
        .iter()
        .map(|(line, fields)| match fields {
            Some(fields) => {
                let last = fields.len().saturating_sub(1);
                fields
                    .iter()
                    .enumerate()
                    .map(|(index, (column, range))| {
                        field_text(*column, &line[range.clone()], index == last)
                    })
                    .collect::<Vec<_>>()
                    .join(&separator.to_string())
            }
            None => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewrite_buffer(
    editor: &mut Editor,
    change: fn(&str, char) -> String,
    window: &mut Window,
    cx: &mut Context<Editor>,
) {
    let Some(separator) = editor
        .addon::<RainbowColumns>()
        .filter(|state| state.version.is_some())
        .map(|state| state.separator)
    else {
        return;
    };
    if editor.read_only(cx) {
        return;
    }
    let text = editor.buffer().read(cx).snapshot(cx).text();
    let changed = change(&text, separator);
    if changed != text {
        editor.transact(window, cx, |editor, window, cx| {
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor.insert(&changed, window, cx);
        });
    }
}

fn column_style(color: usize, cx: &App) -> HighlightStyle {
    let theme = cx.theme();
    let name = match color {
        1 => "keyword",
        2 => "function",
        3 => "comment",
        4 => "string",
        5 => "variable",
        6 => "number",
        7 => "type",
        8 => "emphasis.strong",
        9 => {
            return HighlightStyle {
                color: Some(theme.status().error),
                ..Default::default()
            };
        }
        _ => "",
    };
    theme
        .syntax()
        .style_for_name(name)
        .unwrap_or(HighlightStyle {
            color: Some(theme.colors().editor_foreground),
            ..Default::default()
        })
}

/// The number, from 1, and the header's name of the column the newest cursor is in.
fn column_at_cursor(editor: &mut Editor, cx: &mut Context<Editor>) -> Option<(usize, String)> {
    let (separator, quoted_rows) = {
        let state = editor.addon::<RainbowColumns>()?;
        state.version?;
        (state.separator, state.quoted_rows.clone())
    };
    let cursor = editor
        .selections
        .newest::<Point>(&editor.display_snapshot(cx))
        .head();
    let text = editor.buffer().read(cx).as_singleton()?.read(cx).snapshot();
    let line = |row| {
        text.text_for_range(Point::new(row, 0)..Point::new(row, text.line_len(row)))
            .collect::<String>()
    };
    let quoted = quoted_rows
        .binary_search_by_key(&cursor.row, |(row, _)| *row)
        .ok()
        .and_then(|index| quoted_rows.get(index))
        .map(|(_, column)| *column);
    let cursor_line = line(cursor.row);
    let (column, _) = split_line(&cursor_line, separator, quoted)
        .0
        .into_iter()
        .take_while(|(_, range)| range.start <= cursor.column as usize)
        .last()?;
    let header = line(0);
    let name = split_line(&header, separator, None)
        .0
        .get(column)
        .map(|(_, range)| header[range.clone()].trim().trim_matches('"').to_string())
        .unwrap_or_default();
    Some((column + 1, name))
}

/// The status bar's "Column 3: name" for the cursor in a CSV or TSV file.
#[derive(Default)]
pub struct CsvColumnStatus {
    column: Option<(usize, String)>,
    _observe_editor: Option<Subscription>,
}

impl Render for CsvColumnStatus {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().when_some(self.column.as_ref(), |this, (column, name)| {
            let text = t!("Column {column}: {name}", column = column, name = name);
            this.child(Label::new(text).size(LabelSize::Small))
        })
    }
}

impl StatusItemView for CsvColumnStatus {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = active_pane_item.and_then(|item| item.act_as::<Editor>(cx));
        self.column = None;
        self._observe_editor = editor
            .as_ref()
            .map(|editor| cx.observe(editor, |this, editor, cx| this.update_column(&editor, cx)));
        if let Some(editor) = editor {
            self.update_column(&editor, cx);
        }
        cx.notify();
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Shown only for CSV and TSV files.
        None
    }
}

impl CsvColumnStatus {
    fn update_column(&mut self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let column = CsvSettings::get_global(cx)
            .cursor_info
            .then(|| editor.update(cx, column_at_cursor))
            .flatten();
        if column != self.column {
            self.column = column;
            cx.notify();
        }
    }
}

fn refresh(editor: &mut Editor, cx: &mut Context<Editor>) {
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    let buffer = buffer.read(cx);
    let Some(file_name) = buffer.file().map(|file| file.file_name(cx).to_string()) else {
        return;
    };
    let snapshot = buffer.snapshot();
    let first_line = snapshot
        .text_for_range(Point::new(0, 0)..Point::new(0, snapshot.line_len(0)))
        .collect::<String>();
    let Some(separator) = separator_for(&file_name, &first_line) else {
        return;
    };
    let version = editor.buffer().read(cx).snapshot(cx).edit_count();

    let display_snapshot = editor.display_snapshot(cx);
    let visible = editor.multi_buffer_visible_range(&display_snapshot, cx);
    let first_row = visible.start.row;
    let end_row =
        (visible.end.row.max(first_row + MIN_ROWS) + SPARE_ROWS).min(snapshot.max_point().row + 1);

    let Some(state) = editor.addon_mut::<RainbowColumns>() else {
        return;
    };
    let is_new = state.version != Some(version) || state.separator != separator;
    if !is_new && state.colored_rows == (first_row..end_row) {
        return;
    }
    state.version = Some(version);
    state.separator = separator;
    state.colored_rows = first_row..end_row;
    if is_new {
        // Colored with the rows found before until the new ones are in.
        state.scan = Some(cx.spawn(async move |editor, cx| {
            let (rows, snapshot, uneven) = cx
                .background_spawn(async move {
                    let text = snapshot.text();
                    let rows = quoted_rows(text.split('\n'), separator);
                    let uneven = uneven_rows(text.split('\n'), separator);
                    (rows, snapshot, uneven)
                })
                .await;
            editor
                .update(cx, |editor, cx| {
                    let uneven = if CsvSettings::get_global(cx).lint {
                        uneven
                    } else {
                        Vec::new()
                    };
                    report_uneven_rows(editor, &snapshot, uneven, cx);
                    let Some(state) = editor.addon_mut::<RainbowColumns>() else {
                        return;
                    };
                    if state.quoted_rows.as_slice() == rows.as_slice() {
                        return;
                    }
                    state.quoted_rows = Arc::new(rows);
                    state.colored_rows = 0..0;
                    refresh(editor, cx);
                })
                .ok();
        }));
    }
    color_rows(editor, separator, first_row..end_row, cx);
}

fn color_rows(editor: &mut Editor, separator: char, rows: Range<u32>, cx: &mut Context<Editor>) {
    let Some(quoted_rows) = editor
        .addon::<RainbowColumns>()
        .map(|state| state.quoted_rows.clone())
    else {
        return;
    };
    let multi_buffer = editor.buffer().read(cx).snapshot(cx);
    let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
        return;
    };
    let text = buffer.read(cx).snapshot();
    let mut quoted = quoted_rows
        .binary_search_by_key(&rows.start, |(row, _)| *row)
        .ok()
        .and_then(|index| quoted_rows.get(index))
        .map(|(_, column)| *column);
    let mut ranges = vec![Vec::new(); COLORS];
    let end_row = rows.end.min(text.max_point().row + 1);
    for row in rows.start..end_row {
        let line_len = text.line_len(row);
        let line = text
            .text_for_range(Point::new(row, 0)..Point::new(row, line_len))
            .collect::<String>();
        let (fields, left_open) = split_line(&line, separator, quoted);
        quoted = left_open;
        for (column, range) in fields {
            if range.is_empty() {
                continue;
            }
            ranges[column % COLORS].push(
                multi_buffer.anchor_after(Point::new(row, range.start as u32))
                    ..multi_buffer.anchor_before(Point::new(row, range.end as u32)),
            );
        }
    }
    editor.clear_row_highlights::<AlternatingRows>();
    if CsvSettings::get_global(cx).alternating_rows {
        // Only the rows being colored, as a large file has too many to mark them all.
        for row in (rows.start..end_row).filter(|row| row % 2 == 1) {
            let range = multi_buffer.anchor_before(Point::new(row, 0))
                ..multi_buffer.anchor_before(Point::new(row, 0));
            editor.highlight_rows::<AlternatingRows>(
                range,
                |cx| cx.theme().colors().editor_active_line_background,
                Default::default(),
                cx,
            );
        }
    }
    if !CsvSettings::get_global(cx).rainbow_columns {
        ranges.iter_mut().for_each(Vec::clear);
    }
    for (color, ranges) in ranges.into_iter().enumerate() {
        let style = column_style(color, cx);
        editor.highlight_text(HighlightKey::CsvColumn(color), ranges, style, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(line: &str, separator: char) -> Vec<(usize, &str)> {
        split_line(line, separator, None)
            .0
            .into_iter()
            .map(|(column, range)| (column, &line[range]))
            .collect()
    }

    #[test]
    fn test_split_line() {
        assert_eq!(
            fields(r#"a,"b,""c""",,d"#, ','),
            [(0, "a"), (1, r#""b,""c""""#), (2, ""), (3, "d")]
        );
        assert_eq!(fields("a\tb\r", '\t'), [(0, "a"), (1, "b\r")]);
        // A quote in the middle of a field opens nothing.
        assert_eq!(fields(r#"5" nail,x"#, ','), [(0, r#"5" nail"#), (1, "x")]);
        assert_eq!(split_line(r#"a,"b"#, ',', None).1, Some(1));
        let (rest, open) = split_line(r#"c",d"#, ',', Some(1));
        assert_eq!(rest, [(1, 0..2), (2, 3..4)]);
        assert_eq!(open, None);
    }

    #[test]
    fn test_rows_with_another_number_of_fields() {
        let text = "a,b\n1,2\n\n3\n4,\"x\ny\",z\n5,6\n";
        assert_eq!(uneven_rows(text.split('\n'), ','), [(3, 1), (4, 3)]);
    }

    #[test]
    fn test_align_and_shrink() {
        let text = "a,bbbb,c\n111,2,3\n4,\"x\ny\",5\n";
        let aligned = align(text, ',');
        assert_eq!(aligned, "a  ,bbbb,c\n111,2   ,3\n4,\"x\ny\",5\n");
        assert_eq!(shrink(&aligned, ','), text);
    }

    #[test]
    fn test_markdown_table() {
        assert_eq!(
            markdown_table("a,b\r\n\"x,y\",\"p|q\nr\"\n1\n", ','),
            "| a | b |\n| --- | --- |\n| x,y | p\\|q<br>r |\n| 1 |  |\n"
        );
    }

    #[test]
    fn test_quoted_rows_and_separators() {
        let text = "a,b\n1,\"x\ny\nz\",2\n3,4";
        assert_eq!(quoted_rows(text.split('\n'), ','), [(2, 1), (3, 1)]);
        assert_eq!(separator_for("a.csv", "a;b;c"), Some(';'));
        assert_eq!(separator_for("a.CSV", "a"), Some(','));
        assert_eq!(separator_for("a.tsv", "a,b"), Some('\t'));
        assert_eq!(separator_for("a.rs", "a,b"), None);
    }
}

#[cfg(test)]
mod editor_tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;

    #[gpui::test]
    async fn test_columns_of_a_csv_editor_are_colored(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            init(cx);
        });
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            serde_json::json!({ "a.csv": "id,name\n1,\"x\ny\",z\n" }),
        )
        .await;
        let project = Project::test(fs, ["/root".as_ref()], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer("/root/a.csv", cx)
            })
            .await
            .unwrap();
        let window = cx.add_window(|window, cx| {
            Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
        });
        cx.run_until_parked();
        let cx = &mut VisualTestContext::from_window(*window, cx);
        let editor = window.root(cx).unwrap();

        let colored = |color: usize, cx: &mut VisualTestContext| {
            editor.update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                editor
                    .text_highlights(HighlightKey::CsvColumn(color), cx)
                    .map(|(_, ranges)| {
                        ranges
                            .iter()
                            .map(|range| snapshot.text_for_range(range.clone()).collect::<String>())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            })
        };
        assert_eq!(colored(0, cx), ["id", "1"]);
        assert_eq!(colored(1, cx), ["name", "\"x", "y\""]);
        assert_eq!(colored(2, cx), ["z"]);
        let warnings = buffer.read_with(cx, |buffer, _| {
            buffer
                .snapshot()
                .diagnostics_in_range::<_, Point>(0..buffer.len(), false)
                .map(|entry| entry.range.start.row)
                .collect::<Vec<_>>()
        });
        assert_eq!(warnings, [1]);

        // Inside the quoted field that started on the line above.
        let column = editor.update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([Point::new(2, 0)..Point::new(2, 0)])
            });
            column_at_cursor(editor, cx)
        });
        assert_eq!(column, Some((2, "name".to_string())));

        buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "new,")], None, cx));
        cx.run_until_parked();
        assert_eq!(colored(0, cx), ["new", "1"]);
        assert_eq!(colored(1, cx), ["id", "\"x", "y\""]);

        cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.csv.get_or_insert_default().rainbow_columns = Some(false);
                });
            });
        });
        cx.run_until_parked();
        assert_eq!(colored(0, cx), Vec::<String>::new());

        cx.update(|_, cx| {
            use gpui::UpdateGlobal as _;
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.csv.get_or_insert_default().alternating_rows = Some(true);
                });
            });
        });
        cx.run_until_parked();
        let shaded = editor.update(cx, |editor, cx| {
            editor.highlighted_rows::<AlternatingRows>(cx).count()
        });
        assert_eq!(shaded, 2);
    }
}
