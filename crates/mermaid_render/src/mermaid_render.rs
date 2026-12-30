mod diagrams;

pub use diagrams::{Diagram, MermaidDiagrams};

use i18n::t;
use merman::svg::{
    DeterministicTextMeasurer, MeasurementProfileId, TextMeasurementPolicy, TextMeasurementProfile,
    TextMeasurementProfileIdentity, TextStyle,
};
use merman::theme::{Appearance, ThemeCompiler, ThemeSelection};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const MAX_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_SOURCE_LINES: usize = 256;
pub const MAX_SOURCE_TOKENS: usize = 2048;
pub const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CACHE_ENTRIES: usize = 64;

// The renderer cannot be cancelled, so renders run one at a time.
static RENDER_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl From<gpui::Hsla> for Rgba {
    fn from(color: gpui::Hsla) -> Self {
        let gpui::Rgba { r, g, b, a } = color.to_rgb();
        Self { r, g, b, a }
    }
}

impl Rgba {
    fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    fn over(self, base: Rgba) -> Self {
        let mix = |top: f32, bottom: f32| top * self.a + bottom * (1.0 - self.a);
        Self {
            r: mix(self.r, base.r),
            g: mix(self.g, base.g),
            b: mix(self.b, base.b),
            a: 1.0,
        }
    }

    fn opaque(self) -> Self {
        self.with_alpha(1.0)
    }

    fn luminance(self) -> f32 {
        0.2126 * self.r + 0.7152 * self.g + 0.0722 * self.b
    }

    fn hex(self) -> String {
        let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        format!(
            "#{:02x}{:02x}{:02x}",
            channel(self.r),
            channel(self.g),
            channel(self.b)
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiagramTheme {
    pub font_family: String,
    /// Never painted: the diagram is transparent and this only fills label backdrops and masks.
    pub background: Rgba,
    pub text: Rgba,
    pub node_fill: Rgba,
    pub node_border: Rgba,
    pub accent: Rgba,
    pub warning: Rgba,
    pub error: Rgba,
    /// For charts that need several colors, such as a pie.
    pub accents: [Rgba; 8],
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenderedDiagram {
    pub svg: Arc<[u8]>,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RenderError {
    #[error("Diagram exceeds preview complexity limit")]
    TooComplex,
    #[error("Diagram output exceeds preview size limit")]
    OutputTooLarge,
    #[error("{0}")]
    Invalid(String),
    #[error("Diagram could not be rendered")]
    Failed,
}

/// Blocks on CPU work; call it off the UI thread. `font` is the file of the font that the theme
/// names, for measuring labels. Without it, their widths are estimated.
pub fn render(
    source: &str,
    theme: &DiagramTheme,
    font: Option<&[u8]>,
) -> Result<RenderedDiagram, RenderError> {
    if exceeds_complexity_limit(source) {
        return Err(RenderError::TooComplex);
    }
    let svg = {
        let _guard = RENDER_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::panic::catch_unwind(|| render_svg(source, theme, font))
            .unwrap_or(Err(RenderError::Failed))?
    };
    if svg.len() > MAX_SVG_BYTES {
        return Err(RenderError::OutputTooLarge);
    }
    let tree = usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default())
        .map_err(|_| RenderError::Failed)?;
    let size = tree.size();
    Ok(RenderedDiagram {
        svg: Arc::from(svg.into_bytes()),
        width: size.width(),
        height: size.height(),
    })
}

fn exceeds_complexity_limit(source: &str) -> bool {
    source.len() > MAX_SOURCE_BYTES
        || source.lines().count() > MAX_SOURCE_LINES
        || source
            .split(|c: char| c.is_whitespace() || matches!(c, ';' | '>' | '{' | '}'))
            .count()
            > MAX_SOURCE_TOKENS
}

fn render_svg(
    source: &str,
    theme: &DiagramTheme,
    font: Option<&[u8]>,
) -> Result<String, RenderError> {
    let site_config = site_config(theme).map_err(|_| RenderError::Failed)?;
    let renderer = merman::Renderer::new()
        .with_presentation_engine(merman::MermaidEngine::new().with_site_config(site_config));
    let mut environment = merman::SvgEnvironment::deterministic();
    if let Some(face) = font.and_then(|font| ttf_parser::Face::parse(font, 0).ok()) {
        let measurer =
            DeterministicTextMeasurer::default().with_width_callback(label_width_callback(&face));
        let identity = MeasurementProfileId::new("cheetah.font-advances")
            .and_then(|id| TextMeasurementProfileIdentity::new(id, "1"))
            .map_err(|_| RenderError::Failed)?;
        environment = environment.with_text_measurement_policy(TextMeasurementPolicy::uniform(
            TextMeasurementProfile::new(identity, measurer),
        ));
    }
    let request = merman::SvgRequest {
        environment,
        options: merman::svg::SvgRenderOptions {
            diagram_id: Some("diagram".into()),
            ..Default::default()
        },
        pipeline: Some(merman::svg::SvgPipeline::resvg_safe()),
        ..Default::default()
    }
    .with_native_theme(theme.selection().map_err(|_| RenderError::Failed)?);
    renderer
        .render_svg_data(merman::RenderRequest::svg(
            source,
            merman::OperationControl::new(),
            request,
        ))
        .map_err(|error| RenderError::Invalid(error.to_string()))?
        .map(without_canvas)
        .ok_or_else(|| RenderError::Invalid(t!("No diagram found").to_string()))
}

/// The view that shows a diagram draws the background, so the diagram itself stays transparent.
fn without_canvas(mut svg: String) -> String {
    const CANVAS_START: &str = "<g class=\"merman-theme-canvas\"";
    const CANVAS_END: &str = "</g>";
    if let Some(start) = svg.find(CANVAS_START)
        && let Some(length) = svg[start..].find(CANVAS_END)
    {
        svg.replace_range(start..start + length + CANVAS_END.len(), "");
    }
    svg
}

/// Bold text is a little wider than the regular font it is measured with.
const BOLD_WIDTH: f64 = 1.07;

fn label_width_callback(
    face: &ttf_parser::Face,
) -> impl Fn(&str, &TextStyle) -> f64 + Send + Sync + 'static {
    let units_per_em = f64::from(face.units_per_em()).max(1.);
    let default_advance = units_per_em;
    let mut advances = HashMap::new();
    let subtables = face.tables().cmap.map(|cmap| cmap.subtables);
    for subtable in subtables
        .into_iter()
        .flatten()
        .filter(|table| table.is_unicode())
    {
        subtable.codepoints(|codepoint| {
            if let Some(character) = char::from_u32(codepoint)
                && let Some(advance) = face
                    .glyph_index(character)
                    .and_then(|glyph| face.glyph_hor_advance(glyph))
            {
                advances.insert(character, f64::from(advance));
            }
        });
    }
    move |text, style| {
        let width: f64 = text
            .chars()
            .map(|character| advances.get(&character).copied().unwrap_or(default_advance))
            .sum();
        let is_bold = style.font_weight.as_deref().is_some_and(|weight| {
            weight.starts_with("bold") || weight.parse::<u32>().is_ok_and(|weight| weight >= 600)
        });
        width / units_per_em * style.font_size * if is_bold { BOLD_WIDTH } else { 1. }
    }
}

fn site_config(
    theme: &DiagramTheme,
) -> Result<merman::SourcePresentationConfig, serde_json::Error> {
    let mut secure_keys = merman::default_site_config()
        .as_value()
        .get("secure")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    secure_keys.extend(["themeVariables", "fontSize"].map(serde_json::Value::from));
    Ok(merman::SourcePresentationConfig::from_value(
        serde_json::json!({
            "look": "classic",
            "secure": secure_keys,
            "fontFamily": theme.font_family,
            // HTML labels wrap, and the pipeline for resvg turns them into plain SVG text.
            "htmlLabels": true,
            "flowchart": {
                "htmlLabels": true,
                "padding": 14,
                "wrappingWidth": 200,
                "minNodeWidth": 0,
            },
            "state": { "wrappingWidth": 200, "minNodeWidth": 0 },
        }),
    ))
}

impl DiagramTheme {
    fn selection(&self) -> anyhow::Result<ThemeSelection> {
        let canvas = self.background.opaque();
        let appearance = if canvas.luminance() < 0.5 {
            Appearance::Dark
        } else {
            Appearance::Light
        };
        let accents = self.accents.map(|accent| accent.over(canvas).hex());
        let border = self.node_border.over(canvas).hex();
        let document = serde_json::json!({
            "schema_version": 2,
            "seed": {
                "canvas": canvas.hex(),
                "surface": self.node_fill.over(canvas).hex(),
                "ink": self.text.over(canvas).hex(),
                "accent": self.accent.over(canvas).hex(),
                "warn": self.warning.over(canvas).hex(),
                "danger": self.error.over(canvas).hex(),
            },
            "roles": {
                "surface.node": self.node_fill.over(canvas).hex(),
                "surface.container": self.text.with_alpha(0.03).over(canvas).hex(),
                "stroke.border": border,
                "text.primary": self.text.over(canvas).hex(),
            },
            "typography": {
                "sans": [self.font_family, "sans-serif"],
                "code_family": "sans",
                "base_size_px": 14,
                "title_weight": 600,
            },
            "form": { "edge_label_bg": "canvas" },
            "appearances": {
                (appearance.as_str()): {
                    "data": { "ink": accents, "fill": accents, "fill_ink": "auto" },
                },
            },
        });
        let theme = ThemeCompiler::new()
            .with_auto_fix_contrast(true)
            .compile(&serde_json::from_value(document)?, Some(appearance))?;
        Ok(ThemeSelection::compiled(theme))
    }
}

pub trait RetainedBytes {
    fn retained_bytes(&self) -> usize;
}

impl RetainedBytes for RenderedDiagram {
    fn retained_bytes(&self) -> usize {
        self.svg.len()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lookup<T> {
    Pending,
    Ready(T),
    Failed(RenderError),
}

#[derive(Debug)]
pub struct Finished<T> {
    pub owners: Vec<String>,
    pub evicted: Vec<T>,
}

struct Entry<T> {
    state: Lookup<T>,
    last_requested_frame: u64,
    owners: Vec<String>,
}

/// Request every painted diagram each frame: sources not requested in the last two frames are dropped or evicted.
pub struct DiagramCache<T = RenderedDiagram> {
    entries: HashMap<String, Entry<T>>,
    frame: u64,
    theme: Option<DiagramTheme>,
    new_requests: bool,
}

impl<T> Default for DiagramCache<T> {
    fn default() -> Self {
        Self {
            entries: HashMap::default(),
            frame: 0,
            theme: None,
            new_requests: false,
        }
    }
}

impl<T: Clone + RetainedBytes> DiagramCache<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns every retained diagram when the theme changed, since the old colors are baked in.
    pub fn begin_frame(&mut self, theme: &DiagramTheme) -> Vec<T> {
        self.frame += 1;
        if self.theme.as_ref() == Some(theme) {
            return Vec::new();
        }
        self.theme = Some(theme.clone());
        self.drain()
    }

    pub fn request(&mut self, source: &str, owner: &str) -> Lookup<T> {
        let frame = self.frame;
        let entry = match self.entries.get_mut(source) {
            Some(entry) => entry,
            None => {
                self.new_requests = true;
                self.entries.entry(source.to_owned()).or_insert(Entry {
                    state: Lookup::Pending,
                    last_requested_frame: frame,
                    owners: Vec::new(),
                })
            }
        };
        entry.last_requested_frame = frame;
        if !entry.owners.iter().any(|known| known == owner) {
            entry.owners.push(owner.to_owned());
        }
        entry.state.clone()
    }

    pub fn take_new_requests(&mut self) -> bool {
        std::mem::take(&mut self.new_requests)
    }

    // Two frames, because a request can arrive while the current frame has laid out only some of its views.
    pub fn next_job(&mut self) -> Option<String> {
        let frame = self.frame;
        self.entries.retain(|_, entry| {
            !matches!(entry.state, Lookup::Pending)
                || frame.saturating_sub(entry.last_requested_frame) <= 1
        });
        self.entries
            .iter()
            .filter(|(_, entry)| matches!(entry.state, Lookup::Pending))
            .max_by_key(|(_, entry)| entry.last_requested_frame)
            .map(|(source, _)| source.clone())
    }

    /// Returns `None` when the theme changed while the diagram rendered.
    pub fn finish(
        &mut self,
        source: String,
        theme: &DiagramTheme,
        result: Result<T, RenderError>,
    ) -> Option<Finished<T>> {
        if self.theme.as_ref() != Some(theme) {
            return None;
        }
        let state = match result {
            Ok(diagram) => Lookup::Ready(diagram),
            Err(error) => Lookup::Failed(error),
        };
        let frame = self.frame;
        let entry = self.entries.entry(source).or_insert(Entry {
            state: Lookup::Pending,
            last_requested_frame: frame,
            owners: Vec::new(),
        });
        entry.state = state;
        let owners = entry.owners.clone();
        Some(Finished {
            owners,
            evicted: self.evict(),
        })
    }

    fn evict(&mut self) -> Vec<T> {
        let mut evicted = Vec::new();
        let frame = self.frame;
        while self.retained_bytes() > MAX_RETAINED_BYTES || self.entries.len() > MAX_CACHE_ENTRIES {
            let Some(source) = self
                .entries
                .iter()
                .filter(|(_, entry)| {
                    !matches!(entry.state, Lookup::Pending)
                        && frame.saturating_sub(entry.last_requested_frame) > 1
                })
                .min_by_key(|(_, entry)| entry.last_requested_frame)
                .map(|(source, _)| source.clone())
            else {
                break;
            };
            if let Some(Entry {
                state: Lookup::Ready(diagram),
                ..
            }) = self.entries.remove(&source)
            {
                evicted.push(diagram);
            }
        }
        evicted
    }

    pub fn retained_bytes(&self) -> usize {
        self.entries
            .values()
            .filter_map(|entry| match &entry.state {
                Lookup::Ready(diagram) => Some(diagram.retained_bytes()),
                _ => None,
            })
            .sum()
    }

    pub fn drain(&mut self) -> Vec<T> {
        self.entries
            .drain()
            .filter_map(|(_, entry)| match entry.state {
                Lookup::Ready(diagram) => Some(diagram),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(hex: u32) -> Rgba {
        Rgba {
            r: ((hex >> 16) & 0xff) as f32 / 255.0,
            g: ((hex >> 8) & 0xff) as f32 / 255.0,
            b: (hex & 0xff) as f32 / 255.0,
            a: 1.0,
        }
    }

    fn light_theme() -> DiagramTheme {
        DiagramTheme {
            font_family: "Helvetica".into(),
            background: rgb(0xf6f6f6),
            text: rgb(0x1f2328),
            node_fill: rgb(0xffffff),
            node_border: rgb(0xd0d7de),
            accent: rgb(0x0969da),
            warning: rgb(0xd29922),
            error: rgb(0xda3633),
            accents: [
                0x4493f8, 0x3fb950, 0xd29922, 0xdb6d28, 0xa371f7, 0xdb61a2, 0x39c5cf, 0xda3633,
            ]
            .map(rgb),
        }
    }

    fn dark_theme() -> DiagramTheme {
        DiagramTheme {
            font_family: "Helvetica".into(),
            background: rgb(0x1e1e1e),
            text: rgb(0xe6edf3),
            node_fill: rgb(0x2a2a2a),
            node_border: rgb(0x484f58),
            accent: rgb(0x4493f8),
            warning: rgb(0xd29922),
            error: rgb(0xda3633),
            accents: [
                0x4493f8, 0x3fb950, 0xd29922, 0xdb6d28, 0xa371f7, 0xdb61a2, 0x39c5cf, 0xda3633,
            ]
            .map(rgb),
        }
    }

    const FLOWCHART: &str = "flowchart TD\n    A[Start] --> B{Ready?}\n    B -->|Yes| C[Ship]\n    B -->|No| D[Fix]\n    D --> B";
    const SEQUENCE: &str = "sequenceDiagram\n    participant User\n    participant Server\n    User->>Server: Request\n    activate Server\n    Note right of Server: Thinking\n    Server-->>User: Response\n    deactivate Server";

    fn assert_renders(source: &str, theme: &DiagramTheme) -> RenderedDiagram {
        let diagram = render(source, theme, None).expect("diagram should render");
        let svg = std::str::from_utf8(&diagram.svg).expect("svg should be utf-8");
        assert!(svg.starts_with("<svg") || svg.contains("<svg "));
        assert!(!svg.contains("<foreignObject"));
        assert!(diagram.width > 0.0 && diagram.height > 0.0);
        assert_eq!(render(source, theme, None), Ok(diagram.clone()));
        diagram
    }

    #[test]
    fn flowchart_renders_in_both_themes() {
        for theme in [light_theme(), dark_theme()] {
            let diagram = assert_renders(FLOWCHART, &theme);
            let svg = std::str::from_utf8(&diagram.svg).expect("svg should be utf-8");
            assert!(svg.contains("Start") && svg.contains("Ship"));
        }
    }

    #[test]
    fn sequence_diagram_renders_in_both_themes() {
        for theme in [light_theme(), dark_theme()] {
            let diagram = assert_renders(SEQUENCE, &theme);
            let svg = std::str::from_utf8(&diagram.svg).expect("svg should be utf-8");
            assert!(svg.contains("Request") && svg.contains("Response"));
        }
    }

    #[test]
    fn malformed_and_oversized_diagrams_are_rejected() {
        let theme = dark_theme();
        assert!(matches!(
            render("this is not a diagram", &theme, None),
            Err(RenderError::Invalid(_))
        ));
        assert_eq!(
            render(&"x".repeat(MAX_SOURCE_BYTES + 1), &theme, None),
            Err(RenderError::TooComplex)
        );
        assert_eq!(
            render(&"A\n".repeat(MAX_SOURCE_LINES + 1), &theme, None),
            Err(RenderError::TooComplex)
        );
        assert_eq!(
            render(
                &format!("flowchart LR\n{}", "A;".repeat(MAX_SOURCE_TOKENS)),
                &theme,
                None
            ),
            Err(RenderError::TooComplex)
        );
        assert!(render("flowchart TD\nA[Hola<br/>mundo] --> B[Fin]", &theme, None).is_ok());
    }

    #[test]
    fn diagrams_take_theme_colors_and_keep_explicit_ones() {
        for theme in [light_theme(), dark_theme()] {
            let diagram = assert_renders(
                "flowchart TD\nA[Start] --> B{Ready?}\nstyle B fill:#dbeafe,stroke:#2563eb",
                &theme,
            );
            let svg = std::str::from_utf8(&diagram.svg).expect("svg should be utf-8");
            assert!(svg.contains(&theme.text.hex().to_uppercase()));
            assert!(!svg.contains("merman-theme-canvas"));
            assert!(svg.contains("#dbeafe") && svg.contains("#2563eb"));
        }
    }

    #[test]
    fn every_kind_of_diagram_shows_its_text() {
        let diagrams: [(&str, &[&str]); 12] = [
            (
                "sequenceDiagram\nAlice->>Bob: Hello\nloop Every minute\nBob-->>Alice: Hi\nend",
                &["Alice", "Hello", "loop", "Every minute"],
            ),
            (
                "classDiagram\nAnimal <|-- Duck\nAnimal \"1\" --> \"*\" Food : eats",
                &["Animal", "Duck", "eats", ">1<", ">*<"],
            ),
            (
                "erDiagram\nCUSTOMER ||--o{ ORDER : places\nCUSTOMER {\nstring name\nint id PK\n}",
                &["CUSTOMER", "places", "string", "name", "PK"],
            ),
            (
                "stateDiagram-v2\n[*] --> Still\nStill --> Moving : go",
                &["Still", "go"],
            ),
            (
                "gantt\ndateFormat YYYY-MM-DD\nsection First\nTask one :a1, 2026-01-01, 10d",
                &["First", "Task one"],
            ),
            (
                "pie title Pets\n\"Dogs\" : 80\n\"Cats\" : 20",
                &["Dogs", "80%"],
            ),
            (
                "gitGraph\ncommit\nbranch develop\ncommit",
                &["main", "develop"],
            ),
            ("mindmap\nroot((Center))\n  Leaf", &["Center", "Leaf"]),
            (
                "timeline\ntitle History\n2004 : Google",
                &["2004", "Google"],
            ),
            (
                "packet-beta\n0-15: \"Source Port\"\n16-31: \"Destination\"",
                &["Source Port", "Destination"],
            ),
            ("kanban\n  Todo\n    [Write docs]", &["Todo", "Write docs"]),
            (
                "xychart-beta\ntitle \"Sales\"\nx-axis [jan, feb]\nbar [3, 6]",
                &["Sales", "jan"],
            ),
        ];
        let text_of = |svg: &str| -> String {
            let mut text = String::new();
            for part in svg.split('<').skip(1) {
                if let Some((_, content)) = part.split_once('>') {
                    text.push_str(content);
                }
            }
            text
        };
        for (source, expected) in diagrams {
            let diagram = assert_renders(source, &dark_theme());
            let svg = std::str::from_utf8(&diagram.svg).expect("svg should be utf-8");
            let text = text_of(svg).replace(char::is_whitespace, "");
            for expected in expected {
                let found = if expected.starts_with('>') {
                    svg.contains(expected)
                } else {
                    text.contains(&expected.replace(' ', ""))
                };
                assert!(found, "{expected} is missing from {source}: {svg}");
            }
        }
    }

    #[test]
    fn labels_are_measured_with_the_given_font() {
        let font = include_bytes!("../../../assets/fonts/inter/Inter-Regular.ttf");
        let width = |label: &str| {
            render(
                &format!("flowchart TD\nA[{label}]"),
                &light_theme(),
                Some(font),
            )
            .expect("diagram should render")
            .width
        };
        assert!(width("WWWWWWWWWW") > width("iiiiiiiiii") * 1.5);
        assert!(render("flowchart TD\nA[ok]", &light_theme(), Some(b"not a font")).is_ok());
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Weighted(usize);

    impl RetainedBytes for Weighted {
        fn retained_bytes(&self) -> usize {
            self.0
        }
    }

    #[test]
    fn requests_queue_once_and_track_their_owners() {
        let theme = light_theme();
        let mut cache = DiagramCache::<Weighted>::new();
        assert!(cache.begin_frame(&theme).is_empty());
        assert_eq!(cache.request("graph TD; A-->B", "row-0"), Lookup::Pending);
        assert_eq!(cache.request("graph TD; A-->B", "row-2"), Lookup::Pending);
        assert!(cache.take_new_requests());
        assert!(!cache.take_new_requests());
        let source = cache.next_job().expect("a job should be queued");
        let finished = cache
            .finish(source, &theme, Ok(Weighted(80)))
            .expect("theme is unchanged");
        assert_eq!(finished.owners, ["row-0", "row-2"]);
        assert!(finished.evicted.is_empty());
        assert_eq!(
            cache.request("graph TD; A-->B", "row-0"),
            Lookup::Ready(Weighted(80))
        );
        assert!(!cache.take_new_requests());
        assert!(cache.next_job().is_none());
    }

    #[test]
    fn requests_that_scrolled_away_are_dropped_before_rendering() {
        let theme = light_theme();
        let mut cache = DiagramCache::<Weighted>::new();
        cache.begin_frame(&theme);
        cache.request("a", "row");
        cache.begin_frame(&theme);
        cache.request("b", "row2");
        assert!(cache.next_job().is_some());
        cache.begin_frame(&theme);
        cache.request("b", "row2");
        assert_eq!(cache.next_job().as_deref(), Some("b"));
        cache.finish("b".into(), &theme, Err(RenderError::Failed));
        assert!(cache.next_job().is_none());
        assert_eq!(
            cache.request("b", "row2"),
            Lookup::Failed(RenderError::Failed)
        );
    }

    #[test]
    fn theme_changes_discard_diagrams_and_obsolete_results() {
        let light = light_theme();
        let dark = dark_theme();
        let mut cache = DiagramCache::<Weighted>::new();
        cache.begin_frame(&light);
        cache.request("a", "row");
        cache.finish("a".into(), &light, Ok(Weighted(80)));
        assert_eq!(cache.begin_frame(&dark).len(), 1);
        assert_eq!(cache.request("a", "row"), Lookup::Pending);
        assert!(cache.finish("a".into(), &light, Ok(Weighted(80))).is_none());
        assert_eq!(cache.request("a", "row"), Lookup::Pending);
    }

    #[test]
    fn eviction_spares_diagrams_painted_in_the_latest_frames() {
        let theme = light_theme();
        let mut cache = DiagramCache::<Weighted>::new();
        for index in 0..MAX_CACHE_ENTRIES {
            cache.begin_frame(&theme);
            let source = format!("graph {index}");
            cache.request(&source, &format!("row{index}"));
            cache.finish(source, &theme, Err(RenderError::Failed));
        }
        cache.begin_frame(&theme);
        cache.begin_frame(&theme);
        cache.request("graph 0", "row0");
        cache.request("fresh", "fresh");
        cache.finish("fresh".into(), &theme, Ok(Weighted(80)));
        assert_eq!(cache.entries.len(), MAX_CACHE_ENTRIES);
        assert!(cache.entries.contains_key("graph 0"));
        assert!(cache.entries.contains_key("fresh"));
        assert!(!cache.entries.contains_key("graph 1"));
    }

    #[test]
    fn eviction_keeps_retained_bytes_within_budget() {
        let theme = light_theme();
        let mut cache = DiagramCache::<Weighted>::new();
        cache.begin_frame(&theme);
        cache.request("old", "row");
        cache.finish("old".into(), &theme, Ok(Weighted(MAX_RETAINED_BYTES)));
        cache.begin_frame(&theme);
        cache.begin_frame(&theme);
        cache.request("new", "row");
        let finished = cache
            .finish("new".into(), &theme, Ok(Weighted(1)))
            .expect("theme is unchanged");
        assert_eq!(finished.evicted, [Weighted(MAX_RETAINED_BYTES)]);
        assert_eq!(cache.retained_bytes(), 1);
    }
}
