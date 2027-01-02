use crate::{
    OpenWebPreview, markdown_preview_view::MarkdownPreviewView,
    markdown_preview_view::diagram_theme,
};
use base64::Engine as _;
use browser::{BrowserView, BrowserViewEvent, WEBVIEW_SCHEME, WebviewOptions};
use collections::HashMap;
use editor::{
    DisplayPoint, Editor, EditorEvent, SelectionEffects,
    display_map::DisplayRow,
    scroll::{Autoscroll, ScrollAnchor},
};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Focusable as _, FontStyle, Global,
    HighlightStyle, Hsla, Rgba, SharedString, Subscription, Task, WeakEntity, Window,
};
use i18n::t;
use language::{Buffer, Language, LanguageRegistry, Point};
use mermaid_render::DiagramTheme;
use project::ProjectPath;
use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};
use serde_json::json;
use settings::SettingsStore;
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use theme::{ActiveTheme as _, SyntaxTheme};
use ui::IconName;
use util::ResultExt as _;
use workspace::{
    OpenOptions, Toast, Workspace,
    item::Item as _,
    notifications::{DetachAndPromptErr as _, NotificationId},
};

const OPTIONS: Options = markdown::parser::PARSE_OPTIONS
    .union(Options::ENABLE_MATH)
    .union(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);

/// What a Markdown document needs to become HTML, off the main thread.
pub struct HtmlRenderer {
    /// Code block languages by the name their fence gives, loaded beforehand.
    pub languages: HashMap<String, Arc<Language>>,
    pub syntax: Arc<SyntaxTheme>,
    pub diagram_theme: DiagramTheme,
    /// The font diagram themes name, for measuring labels.
    pub diagram_font: Option<Arc<[u8]>>,
}

/// The names fenced code blocks give for their language, other than diagrams, so that the
/// languages can be loaded before rendering.
pub fn code_block_languages(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    for event in Parser::new_ext(source, OPTIONS) {
        if let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = event {
            let name = fence_language(&info);
            if !name.is_empty() && !is_diagram(name) && !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

impl HtmlRenderer {
    /// Renders Markdown as the body of a page. Each block is preceded by an empty
    /// `span.cheetah-line` whose `data-line` is the block's first source line, counted from 0,
    /// for keeping the page and the editor scrolled together. Formulas are inline SVG, diagrams
    /// SVG images, and code is colored by the syntax theme.
    ///
    /// Blocks on CPU work, since diagrams are drawn here.
    pub fn render(&self, source: &str) -> String {
        let lines = LineStarts::new(source);
        let mut events = Vec::new();
        let mut parser = Parser::new_ext(source, OPTIONS).into_offset_iter();
        while let Some((event, range)) = parser.next() {
            let line = lines.line(range.start);
            match event {
                Event::Start(Tag::MetadataBlock(_)) => {
                    for (event, _) in parser.by_ref() {
                        if matches!(event, Event::End(TagEnd::MetadataBlock(_))) {
                            break;
                        }
                    }
                }
                Event::Start(Tag::CodeBlock(kind)) => {
                    let mut code = String::new();
                    for (event, _) in parser.by_ref() {
                        match event {
                            Event::Text(text) => code.push_str(&text),
                            Event::End(TagEnd::CodeBlock) => break,
                            _ => {}
                        }
                    }
                    let language = match &kind {
                        CodeBlockKind::Fenced(info) => fence_language(info),
                        CodeBlockKind::Indented => "",
                    };
                    events.push(line_marker(line));
                    let html = if is_diagram(language) {
                        self.diagram(&code)
                    } else {
                        self.code_block(language, &code)
                    };
                    events.push(Event::Html(html.into()));
                }
                Event::Start(Tag::Item) => {
                    events.push(Event::Start(Tag::Item));
                    events.push(line_marker(line));
                }
                Event::Start(tag) if marks_line(&tag) => {
                    events.push(line_marker(line));
                    events.push(Event::Start(tag));
                }
                Event::Rule => {
                    events.push(line_marker(line));
                    events.push(Event::Rule);
                }
                Event::InlineMath(tex) => {
                    events.push(Event::InlineHtml(formula(&tex, false).into()))
                }
                Event::DisplayMath(tex) => {
                    events.push(Event::InlineHtml(formula(&tex, true).into()))
                }
                event => events.push(event),
            }
        }
        let mut html = String::with_capacity(source.len() * 2);
        pulldown_cmark::html::push_html(&mut html, events.into_iter());
        html
    }

    fn code_block(&self, language: &str, code: &str) -> String {
        let mut html = String::from("<pre class=\"code-block\"><code>");
        match self.languages.get(language) {
            Some(language) => {
                let highlights = language.highlight_text_resolved(code, 0..code.len());
                let mut offset = 0;
                for (range, highlight_id) in highlights.runs.iter() {
                    let Some(text) = code.get(range.clone()) else {
                        continue;
                    };
                    if range.start < offset {
                        continue;
                    }
                    push_escaped(&mut html, code.get(offset..range.start).unwrap_or_default());
                    match self.syntax.get(*highlight_id).and_then(highlight_css) {
                        Some(style) => {
                            write!(html, "<span style=\"{style}\">").ok();
                            push_escaped(&mut html, text);
                            html.push_str("</span>");
                        }
                        None => push_escaped(&mut html, text),
                    }
                    offset = range.end;
                }
                push_escaped(&mut html, code.get(offset..).unwrap_or_default());
            }
            None => push_escaped(&mut html, code),
        }
        html.push_str("</code></pre>");
        html
    }

    fn diagram(&self, code: &str) -> String {
        match mermaid_render::render(code, &self.diagram_theme, self.diagram_font.as_deref()) {
            // An image rather than inline SVG, so that diagrams' styles and ids can't clash.
            Ok(diagram) => format!(
                "<p class=\"diagram\"><img alt=\"\" style=\"width:{:.1}px\" \
                 src=\"data:image/svg+xml;base64,{}\"></p>",
                diagram.width,
                base64::engine::general_purpose::STANDARD.encode(&diagram.svg)
            ),
            Err(error) => {
                let mut html = String::from("<pre class=\"render-error\">");
                push_escaped(&mut html, &error.to_string());
                html.push_str("</pre>");
                html
            }
        }
    }
}

fn formula(tex: &str, display: bool) -> String {
    let Some(formula) = markdown::formula_svg(tex, display) else {
        let mut html = String::from("<code class=\"render-error\">");
        push_escaped(&mut html, tex);
        html.push_str("</code>");
        return html;
    };
    let size = format!(
        "width:{:.3}em;height:{:.3}em",
        formula.width, formula.height
    );
    if display {
        format!(
            "<span class=\"math math-display\"><span style=\"{size}\">{}</span></span>",
            formula.svg
        )
    } else {
        format!(
            "<span class=\"math\" style=\"{size};vertical-align:-{:.3}em\">{}</span>",
            formula.depth, formula.svg
        )
    }
}

fn line_marker(line: usize) -> Event<'static> {
    Event::Html(CowStr::from(format!(
        "<span class=\"cheetah-line\" data-line=\"{line}\"></span>"
    )))
}

/// Blocks that may be preceded by a line marker. List items take theirs inside, and table
/// parts take none, where markup in between would be invalid.
fn marks_line(tag: &Tag) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::List(_)
            | Tag::Table(_)
            | Tag::HtmlBlock
            | Tag::FootnoteDefinition(_)
    )
}

fn fence_language(info: &str) -> &str {
    info.split_whitespace().next().unwrap_or_default()
}

fn is_diagram(language: &str) -> bool {
    language.eq_ignore_ascii_case("mermaid")
}

fn highlight_css(style: &HighlightStyle) -> Option<String> {
    let mut css = String::new();
    if let Some(color) = style.color {
        write!(css, "color:{};", css_color(color)).ok();
    }
    if let Some(weight) = style.font_weight {
        write!(css, "font-weight:{};", weight.0).ok();
    }
    if style.font_style == Some(FontStyle::Italic) {
        css.push_str("font-style:italic;");
    }
    (!css.is_empty()).then_some(css)
}

fn css_color(color: Hsla) -> String {
    let Rgba { r, g, b, a } = color.into();
    format!(
        "rgba({},{},{},{:.3})",
        (r * 255.).round(),
        (g * 255.).round(),
        (b * 255.).round(),
        a
    )
}

fn push_escaped(html: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            '"' => html.push_str("&quot;"),
            '\'' => html.push_str("&#39;"),
            character => html.push(character),
        }
    }
}

struct LineStarts(Vec<usize>);

impl LineStarts {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(source.match_indices('\n').map(|(index, _)| index + 1));
        Self(starts)
    }

    fn line(&self, offset: usize) -> usize {
        self.0
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }
}

const OWNER: &str = "markdown-preview";
const RENDER_DELAY: Duration = Duration::from_millis(150);
const DIAGRAM_FONT_PATH: &str = "fonts/inter/Inter-Regular.ttf";
const PAGE_FILES: &[(&str, &str)] = &[
    ("index.html", include_str!("web_preview/index.html")),
    ("preview.css", include_str!("web_preview/preview.css")),
    ("preview.js", include_str!("web_preview/preview.js")),
];

/// The open web page previews, by the buffer they show, so that asking again shows the same
/// one.
#[derive(Default)]
struct WebPreviews(HashMap<EntityId, WeakEntity<BrowserView>>);

impl Global for WebPreviews {}

pub(crate) fn register(workspace: &mut Workspace) {
    workspace.register_action(|workspace, _: &OpenWebPreview, window, cx| {
        let Some(editor) =
            MarkdownPreviewView::resolve_active_item_as_markdown_editor(workspace, cx)
        else {
            return;
        };
        open_web_preview(workspace, editor, window, cx);
    });
}

fn open_web_preview(
    workspace: &mut Workspace,
    editor: Entity<Editor>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !browser::is_enabled(cx) {
        struct WebPreviewUnavailable;
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<WebPreviewUnavailable>(),
                t!("Previewing Markdown as a web page needs the built-in browser. Turn on the browser.enabled setting.").to_string(),
            )
            .autohide(),
            cx,
        );
        return;
    }
    let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let previews = cx.default_global::<WebPreviews>();
    previews.0.retain(|_, view| view.upgrade().is_some());
    if let Some(view) = previews
        .0
        .get(&buffer.entity_id())
        .and_then(WeakEntity::upgrade)
        && workspace.activate_item(&view, true, false, window, cx)
    {
        return;
    }

    let (root, folder) = document_folder(workspace, &buffer, cx);
    let options = WebviewOptions {
        owner: OWNER.into(),
        root: root.clone(),
        entry: "__cheetah/index.html".into(),
        enable_scripts: false,
        embedded_files: PAGE_FILES,
        allowed_origins: Vec::new(),
        project_root: None,
        retain_when_hidden: false,
    };
    let base = options.url(&folder);
    let title = t!(
        "Preview {title}",
        title = editor.read(cx).tab_content_text(0, cx)
    );
    let workspace_handle = cx.weak_entity();
    let view = cx.new(|cx| {
        BrowserView::webview(
            options,
            title,
            IconName::FileDoc,
            None,
            workspace_handle.clone(),
            window,
            cx,
        )
    });
    let languages = workspace.project().read(cx).languages().clone();
    let preview = cx.new(|cx| {
        WebPreview::new(
            editor.clone(),
            view.clone(),
            workspace_handle,
            root,
            base,
            languages,
            window,
            cx,
        )
    });
    view.update(cx, |view, _| view.set_webview_owner(preview.into_any()));
    cx.global_mut::<WebPreviews>()
        .0
        .insert(buffer.entity_id(), view.downgrade());

    let origin = workspace.active_pane().clone();
    let pane = workspace.adjacent_pane_of(&origin, window, cx);
    pane.update(cx, |pane, cx| {
        pane.add_item(Box::new(view), true, false, None, window, cx)
    });
    editor.focus_handle(cx).focus(window, cx);
}

/// The folder the page may load files from, which is the document's worktree so that images
/// in sibling folders show, and the document's folder within it, URL-encoded, as the base for
/// its relative links.
fn document_folder(workspace: &Workspace, buffer: &Entity<Buffer>, cx: &App) -> (PathBuf, String) {
    let project = workspace.project().read(cx);
    let path = buffer.read(cx).file().and_then(|file| {
        let project_path = ProjectPath::from_file(file.as_ref(), cx);
        let path = project
            .absolute_path(&project_path, cx)
            .or_else(|| file.as_local().map(|file| file.abs_path(cx)))?;
        let worktree = project
            .worktree_for_id(project_path.worktree_id, cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
        Some((path, worktree))
    });
    let Some((path, worktree)) = path else {
        return (std::env::temp_dir(), String::new());
    };
    let Some(folder) = path.parent() else {
        return (std::env::temp_dir(), String::new());
    };
    let root = worktree
        .filter(|root| root.is_dir() && folder.starts_with(root))
        .unwrap_or_else(|| folder.to_path_buf());
    let mut base = String::new();
    for component in folder
        .strip_prefix(&root)
        .unwrap_or(Path::new(""))
        .components()
    {
        base.push_str(&urlencoding::encode(
            &component.as_os_str().to_string_lossy(),
        ));
        base.push('/');
    }
    (root, base)
}

/// Renders a Markdown buffer into a web view and keeps the two scrolled together.
struct WebPreview {
    editor: Entity<Editor>,
    view: WeakEntity<BrowserView>,
    workspace: WeakEntity<Workspace>,
    root: PathBuf,
    /// The address of the document's folder, which relative links start from.
    base: String,
    language_registry: Arc<LanguageRegistry>,
    languages: HashMap<String, Arc<Language>>,
    diagram_font: Option<Arc<[u8]>>,
    theme_name: SharedString,
    html: Option<Arc<str>>,
    render_task: Task<anyhow::Result<()>>,
    /// The editor row the page last scrolled the editor to, whose scroll event isn't sent back.
    row_from_page: Option<u32>,
    _subscriptions: Vec<Subscription>,
}

impl WebPreview {
    fn new(
        editor: Entity<Editor>,
        view: Entity<BrowserView>,
        workspace: WeakEntity<Workspace>,
        root: PathBuf,
        base: String,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &EditorEvent, window, cx| match event {
                    EditorEvent::Edited { .. }
                    | EditorEvent::BufferEdited
                    | EditorEvent::BuffersEdited { .. } => this.render(true, cx),
                    EditorEvent::ScrollPositionChanged { local: true, .. } => {
                        this.scroll_page(window, cx)
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &view,
                window,
                |this, _, event: &BrowserViewEvent, window, cx| {
                    if let BrowserViewEvent::WebviewMessage(message) = event {
                        this.handle_message(message, window, cx);
                    }
                },
            ),
            cx.observe_global::<SettingsStore>(Self::theme_changed),
            cx.observe_global::<theme::GlobalTheme>(Self::theme_changed),
        ];
        let diagram_font = cx
            .asset_source()
            .load(DIAGRAM_FONT_PATH)
            .log_err()
            .flatten()
            .map(|font| Arc::from(font.as_ref()));
        let mut this = Self {
            editor,
            view: view.downgrade(),
            workspace,
            root,
            base,
            language_registry,
            languages: HashMap::default(),
            diagram_font,
            theme_name: cx.theme().name.clone(),
            html: None,
            render_task: Task::ready(Ok(())),
            row_from_page: None,
            _subscriptions: subscriptions,
        };
        this.render(false, cx);
        this
    }

    fn theme_changed(&mut self, cx: &mut Context<Self>) {
        let name = &cx.theme().name;
        if *name != self.theme_name {
            self.theme_name = name.clone();
            self.render(false, cx);
        }
    }

    fn render(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.render_task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(RENDER_DELAY).await;
            }
            let (source, registry) = this.read_with(cx, |this, cx| {
                (
                    this.editor.read(cx).text(cx),
                    this.language_registry.clone(),
                )
            })?;
            let names = cx
                .background_spawn({
                    let source = source.clone();
                    async move { code_block_languages(&source) }
                })
                .await;
            for name in names {
                if this.read_with(cx, |this, _| this.languages.contains_key(&name))? {
                    continue;
                }
                if let Ok(language) = registry.language_for_name_or_extension(&name).await {
                    this.update(cx, |this, _| this.languages.insert(name, language))?;
                }
            }
            let renderer = this.read_with(cx, |this, cx| HtmlRenderer {
                languages: this.languages.clone(),
                syntax: cx.theme().syntax().clone(),
                diagram_theme: diagram_theme(cx.theme()),
                diagram_font: this.diagram_font.clone(),
            })?;
            let html = cx
                .background_spawn(async move { renderer.render(&source) })
                .await;
            this.update(cx, |this, cx| {
                this.html = Some(html.into());
                this.post_html(cx);
            })
        });
    }

    fn post_html(&self, cx: &mut App) {
        let Some(html) = self.html.clone() else {
            return;
        };
        let message = json!({ "type": "render", "html": html, "base": self.base });
        self.post(&message, cx);
    }

    fn post(&self, message: &serde_json::Value, cx: &mut App) {
        if let Some(view) = self.view.upgrade() {
            view.update(cx, |view, _| view.post_message(message));
        }
    }

    fn handle_message(
        &mut self,
        message: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line = message.get("line").and_then(serde_json::Value::as_f64);
        match (
            message.get("type").and_then(serde_json::Value::as_str),
            line,
        ) {
            (Some("ready"), _) => {
                self.post_html(cx);
                self.row_from_page = None;
                self.scroll_page(window, cx);
            }
            (Some("scrolled"), Some(line)) => self.scroll_editor(line, window, cx),
            (Some("reveal"), Some(line)) => self.reveal_line(line, window, cx),
            (Some("openLink"), _) => {
                if let Some(href) = message.get("href").and_then(serde_json::Value::as_str) {
                    self.open_link(href, window, cx);
                }
            }
            _ => log::debug!("unexpected message from the Markdown preview: {message}"),
        }
    }

    /// Scrolls the page to the line at the top of the editor, with the fraction of it that is
    /// scrolled past.
    fn scroll_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let line = self.editor.update(cx, |editor, cx| {
            let position = editor.scroll_position(cx);
            let snapshot = editor.snapshot(window, cx);
            let row = DisplayRow(position.y.max(0.).floor() as u32);
            let point = DisplayPoint::new(row, 0).to_point(&snapshot.display_snapshot);
            point.row as f64 + position.y.fract()
        });
        let row = line as u32;
        if self.row_from_page.take() == Some(row) {
            self.row_from_page = Some(row);
            return;
        }
        self.post(&json!({ "type": "scrollToLine", "line": line }), cx);
    }

    fn scroll_editor(&mut self, line: f64, window: &mut Window, cx: &mut Context<Self>) {
        let row = line.max(0.).floor() as u32;
        self.row_from_page = Some(row);
        self.editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let row = row.min(snapshot.max_point().row);
            let anchor = snapshot.anchor_before(Point::new(row, 0));
            editor.set_scroll_anchor(
                ScrollAnchor {
                    anchor,
                    offset: gpui::Point::new(0., line.fract()),
                },
                window,
                cx,
            );
        });
    }

    fn reveal_line(&mut self, line: f64, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor.clone();
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&editor, true, true, window, cx)
            });
        }
        editor.update(cx, |editor, cx| {
            let max_row = editor.buffer().read(cx).snapshot(cx).max_point().row;
            let point = Point::new((line.max(0.) as u32).min(max_row), 0);
            editor.change_selections(
                SelectionEffects::scroll(Autoscroll::center()),
                window,
                cx,
                |selections| selections.select_ranges([point..point]),
            );
        });
    }

    /// Opens a file of the worktree in the workspace, and other addresses as links elsewhere
    /// are opened.
    fn open_link(&mut self, href: &str, window: &mut Window, cx: &mut Context<Self>) {
        let local = url::Url::parse(href).ok().and_then(|url| {
            if url.scheme() != WEBVIEW_SCHEME || url.host_str() != Some(OWNER) {
                return None;
            }
            let path = urlencoding::decode(url.path().trim_start_matches('/')).ok()?;
            Some(self.root.join(path.as_ref()))
        });
        match local {
            Some(path) => {
                if let Some(workspace) = self.workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace
                            .open_abs_path(path, OpenOptions::default(), window, cx)
                            .detach_and_prompt_err(
                                &t!("Could not open file"),
                                window,
                                cx,
                                |_, _, _| None,
                            );
                    });
                }
            }
            None if href.starts_with(WEBVIEW_SCHEME) => {}
            None => workspace::open_link(href, window, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{FontWeight, hsla};

    fn renderer() -> HtmlRenderer {
        let (white, black) = (gpui::white(), gpui::black());
        HtmlRenderer {
            languages: HashMap::default(),
            syntax: Arc::new(SyntaxTheme::default()),
            diagram_theme: DiagramTheme {
                font_family: "Inter".into(),
                background: white.into(),
                text: black.into(),
                node_fill: white.into(),
                node_border: black.into(),
                accent: black.into(),
                warning: black.into(),
                error: black.into(),
                accents: [black.into(); 8],
            },
            diagram_font: None,
        }
    }

    #[test]
    fn blocks_carry_their_source_lines() {
        let html = renderer()
            .render("---\ntitle: x\n---\n# Title\n\nText\n\n- one\n- two\n\n```\ncode\n```\n");
        assert!(
            !html.contains("title: x"),
            "front matter is left out: {html}"
        );
        for (line, element) in [(3, "<h1>"), (5, "<p>"), (7, "<ul>"), (10, "<pre")] {
            let marker = format!("<span class=\"cheetah-line\" data-line=\"{line}\"></span>");
            let position = html
                .find(&marker)
                .unwrap_or_else(|| panic!("{marker} in {html}"));
            assert!(
                html[position + marker.len()..]
                    .trim_start()
                    .starts_with(element),
                "{element} follows line {line}: {html}"
            );
        }
        assert!(html.contains("<li><span class=\"cheetah-line\" data-line=\"8\"></span>two</li>"));
    }

    #[test]
    fn code_is_escaped_and_colored() {
        let html = renderer().render("```html\n<b>&</b>\n```\n");
        assert!(html.contains("&lt;b&gt;&amp;&lt;/b&gt;"), "{html}");

        assert_eq!(
            highlight_css(&HighlightStyle {
                color: Some(hsla(0., 1., 0.5, 1.)),
                font_weight: Some(FontWeight::BOLD),
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            })
            .as_deref(),
            Some("color:rgba(255,0,0,1.000);font-weight:700;font-style:italic;")
        );
        assert_eq!(highlight_css(&HighlightStyle::default()), None);
    }

    #[test]
    fn formulas_and_diagrams_are_drawn() {
        let html = renderer()
            .render("Inline $x^2$ and\n\n$$\\frac{1}{2}$$\n\n```mermaid\ngraph TD; A-->B\n```\n");
        assert!(
            html.contains("<span class=\"math\" style=\"width:"),
            "{html}"
        );
        assert!(
            html.contains("<span class=\"math math-display\">"),
            "{html}"
        );
        assert!(html.contains("<svg"), "{html}");
        assert!(html.contains("<img alt=\"\" style=\"width:"), "{html}");
        assert!(html.contains("src=\"data:image/svg+xml;base64,"), "{html}");

        let html = renderer().render("Broken $\\undefinedcommand x$ math\n");
        assert!(html.contains("<code class=\"render-error\">"), "{html}");
    }

    #[test]
    fn languages_to_load_come_from_fences() {
        assert_eq!(
            code_block_languages(
                "```rust\n```\n```mermaid\n```\n```rust ignore\n```\n```\n```\n```py\n```\n"
            ),
            ["rust", "py"]
        );
    }
}
