use gpui::{App, Bounds, Hsla, Pixels, SharedString, TransformationMatrix, Window, point, size};
use ratex_layout::LayoutOptions;
use ratex_svg::{SvgColorSyntax, SvgOptions};
use ratex_types::math_style::MathStyle;
use std::panic::{AssertUnwindSafe, catch_unwind};
use util::ResultExt as _;

const MAX_FORMULA_BYTES: usize = 8 * 1024;
const SVG_UNITS_PER_EM: f64 = 40.;
/// Room around the drawing, since some glyphs reach past the box they are measured by.
const SVG_PADDING: f64 = 4.;
const PADDING_EM: f32 = (SVG_PADDING / SVG_UNITS_PER_EM) as f32;
/// How much larger formulas are than the text around them, which is what KaTeX uses. Its font
/// looks small next to most text fonts.
pub(crate) const FORMULA_SCALE: f32 = 1.21;

/// A formula as SVG for a web page, with the box it takes in the text, in `em`.
#[derive(Debug)]
pub struct FormulaSvg {
    /// Black, the default, is drawn in `currentColor`, so the formula takes the text's color;
    /// colors the TeX sets are kept.
    pub svg: String,
    pub width: f32,
    pub height: f32,
    /// How far the box reaches below the baseline, for `vertical-align`.
    pub depth: f32,
}

/// Draws a TeX formula for a web page, at the size the preview draws formulas next to text.
/// Returns `None` for TeX that is invalid or that isn't supported.
pub fn formula_svg(tex: &str, display: bool) -> Option<FormulaSvg> {
    let formula = Formula::render(tex, display)?;
    let svg = String::from_utf8(formula.svg)
        .ok()?
        .replace("\"rgb(0,0,0)\"", "\"currentColor\"");
    Some(FormulaSvg {
        svg,
        width: (formula.width + PADDING_EM * 2.) * FORMULA_SCALE,
        height: (formula.height + formula.depth + PADDING_EM * 2.) * FORMULA_SCALE,
        depth: (formula.depth + PADDING_EM) * FORMULA_SCALE,
    })
}

/// A drawn TeX formula. All sizes are relative to its font size.
#[derive(Debug, PartialEq)]
pub(crate) struct Formula {
    /// Names the drawing in the cache of rendered SVGs
    key: SharedString,
    svg: Vec<u8>,
    pub width: f32,
    /// Extent above the baseline
    pub height: f32,
    /// Extent below the baseline
    pub depth: f32,
}

impl Formula {
    /// Returns `None` for TeX that is invalid or that isn't supported.
    pub(crate) fn render(tex: &str, display: bool) -> Option<Self> {
        if tex.len() > MAX_FORMULA_BYTES {
            return None;
        }
        catch_unwind(AssertUnwindSafe(|| Self::render_unguarded(tex, display))).ok()?
    }

    fn render_unguarded(tex: &str, display: bool) -> Option<Self> {
        let nodes = ratex_parser::parser::parse(tex).ok()?;
        let layout = ratex_layout::layout(
            &nodes,
            &LayoutOptions {
                style: if display {
                    MathStyle::Display
                } else {
                    MathStyle::Text
                },
                ..Default::default()
            },
        );
        ratex_layout::validate_layout(&layout).ok()?;
        let drawing = ratex_layout::to_display_list(&layout);
        let (width, height, depth) = (
            drawing.width as f32,
            drawing.height as f32,
            drawing.depth as f32,
        );
        let is_drawable = [width, height, depth].iter().all(|size| size.is_finite())
            && width > 0.
            && height + depth > 0.;
        if !is_drawable {
            return None;
        }
        let svg = ratex_svg::render_to_svg_with_color_syntax(
            &drawing,
            &SvgOptions {
                font_size: SVG_UNITS_PER_EM,
                padding: SVG_PADDING,
                embed_glyphs: true,
                ..Default::default()
            },
            SvgColorSyntax::Rgb,
        );
        let style = if display { "display" } else { "inline" };
        Some(Self {
            key: format!("markdown-formula/{style}/{tex}").into(),
            svg: svg.into_bytes(),
            width,
            height,
            depth,
        })
    }

    pub(crate) fn paint(
        &self,
        left: Pixels,
        baseline: Pixels,
        font_size: Pixels,
        color: Hsla,
        window: &mut Window,
        cx: &App,
    ) {
        let padding = font_size * PADDING_EM;
        let bounds = Bounds {
            origin: point(left - padding, baseline - font_size * self.height - padding),
            size: size(
                font_size * self.width + padding * 2.,
                font_size * (self.height + self.depth) + padding * 2.,
            ),
        };
        window
            .paint_svg(
                bounds,
                self.key.clone(),
                Some(&self.svg),
                TransformationMatrix::unit(),
                color,
                cx,
            )
            .log_err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_formulas_without_needing_fonts() {
        for tex in [
            r"e^{i\pi} + 1 = 0",
            r"\int_0^1 x^2 \, dx = \frac{1}{3}",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"\begin{aligned} a &= b + c \\ &= d \end{aligned}",
            r"\sum_{n=1}^{\infty} \frac{1}{n^2} = \frac{\pi^2}{6}",
            r"\sqrt[3]{x} \le \mathbb{R} \cdot \text{if } x \to \infty",
        ] {
            let formula = Formula::render(tex, true).expect(tex);
            let svg = String::from_utf8(formula.svg).expect("SVG should be UTF-8");
            assert!(svg.contains("<path"), "{tex}: {svg}");
            assert!(!svg.contains("<text"), "{tex}: {svg}");
        }
    }

    #[test]
    fn formulas_for_pages_take_the_text_color() {
        let formula = formula_svg(r"x^2 + \color{red}{y}", false).expect("formula should draw");
        assert!(formula.svg.contains("currentColor"), "{}", formula.svg);
        assert!(!formula.svg.contains("rgb(0,0,0)"), "{}", formula.svg);
        assert!(formula.svg.contains("rgb(255,0,0)"), "{}", formula.svg);
        assert!(formula.depth > 0. && formula.height > formula.depth && formula.width > 0.);
    }

    #[test]
    fn display_formulas_are_taller() {
        let tex = r"\sum_{n=1}^{k} \frac{1}{n}";
        let inline = Formula::render(tex, false).expect("formula should draw");
        let display = Formula::render(tex, true).expect("formula should draw");
        assert!(display.height + display.depth > inline.height + inline.depth);
        assert_ne!(display.key, inline.key);
    }

    #[test]
    fn rejects_what_cannot_be_drawn() {
        for tex in ["", r"\frac{1", r"\notacommand", "}"] {
            assert_eq!(Formula::render(tex, false), None, "{tex}");
        }
        assert_eq!(
            Formula::render(&"x".repeat(MAX_FORMULA_BYTES + 1), true),
            None
        );
        assert_eq!(Formula::render(&"{".repeat(5000), true), None);
    }
}
