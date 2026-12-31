use base64::Engine as _;
use collections::HashMap;
use gpui::{FontStyle, HighlightStyle, Hsla, Rgba};
use language::Language;
use mermaid_render::DiagramTheme;
use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd};
use std::{fmt::Write as _, sync::Arc};
use theme::SyntaxTheme;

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
