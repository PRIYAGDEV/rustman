//! Syntax highlighting of response bodies through syntect.
//!
//! [`json_layout_job`] converts a (JSON) response body into an
//! [`egui::text::LayoutJob`] whose sections carry syntect's colours. Loading the
//! syntax definitions and the themes is expensive, so both live in process-wide
//! [`OnceLock`]s and are initialised the first time a body is highlighted —
//! never per frame.
//!
//! The job never wraps: `wrap.max_width` is infinite so a long single-line body
//! scrolls horizontally instead of collapsing into a tall column of fragments.
//!
//! Two guards keep huge responses cheap:
//! * bodies larger than [`MAX_HIGHLIGHT_BYTES`] skip syntect entirely and become
//!   one plain monospace section;
//! * at most [`MAX_STYLED_SECTIONS`] styled sections are produced, and whatever
//!   is left is appended as one plain section.

use std::sync::OnceLock;

use eframe::egui;

use syntect::easy::HighlightLines;
use syntect::highlighting::{Color, FontStyle, Style, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// Bodies larger than this (in bytes) are rendered as plain text: highlighting a
/// multi-megabyte response costs far more than it is worth.
const MAX_HIGHLIGHT_BYTES: usize = 256 * 1024;

/// Upper bound on the number of styled sections in a single layout job. Every
/// section is a separate layout entry, so a pathological body would otherwise
/// blow up galley layout; the remainder is appended as one plain section.
const MAX_STYLED_SECTIONS: usize = 20_000;

/// Preferred themes, in order, for dark and light egui visuals.
const DARK_THEME_PREFERENCE: [&str; 3] =
    ["base16-ocean.dark", "base16-eighties.dark", "Solarized (dark)"];
const LIGHT_THEME_PREFERENCE: [&str; 3] =
    ["InspiredGitHub", "base16-ocean.light", "Solarized (light)"];

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<ThemeSet> = OnceLock::new();

/// Builds a monospace layout job for `text` using the JSON syntax definition.
///
/// Colours follow the current egui visuals: a dark syntect theme in dark mode, a
/// light one in light mode. The plain-text fallback colour is the widget's own
/// text colour, so unhighlighted bodies still read correctly.
pub fn json_layout_job(ui: &egui::Ui, text: &str) -> egui::text::LayoutJob {
    layout_job_for(ui, text, "JSON", &["json"])
}

/// Builds a monospace layout job using the first syntax that matches `name` or
/// one of `extensions`, falling back to plain text when neither is found.
pub fn layout_job_for(
    ui: &egui::Ui,
    text: &str,
    name: &str,
    extensions: &[&str],
) -> egui::text::LayoutJob {
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let fallback_color = ui.visuals().text_color();
    let syntaxes = syntax_set();
    let syntax = syntaxes
        .find_syntax_by_name(name)
        .or_else(|| {
            extensions
                .iter()
                .find_map(|extension| syntaxes.find_syntax_by_extension(extension))
        })
        .unwrap_or_else(|| syntaxes.find_syntax_plain_text());

    layout_job(
        text,
        ui.visuals().dark_mode,
        font_id,
        fallback_color,
        syntax,
    )
}

/// Like [`layout_job_for`], but wrapped at `wrap_width`.
///
/// Text editors must hand egui a galley that respects the width they were given.
/// An unbounded job makes the widget measure itself as infinitely wide, so it
/// grows a little every frame and pushes everything to its right off screen.
pub fn editor_layout_job(
    ui: &egui::Ui,
    text: &str,
    name: &str,
    extensions: &[&str],
    wrap_width: f32,
) -> egui::text::LayoutJob {
    with_wrap(layout_job_for(ui, text, name, extensions), wrap_width)
}

/// Bounds a layout job to `wrap_width` so a text editor cannot grow sideways.
fn with_wrap(mut job: egui::text::LayoutJob, wrap_width: f32) -> egui::text::LayoutJob {
    job.wrap.max_width = if wrap_width.is_finite() {
        wrap_width.max(1.0)
    } else {
        f32::INFINITY
    };
    job
}

/// Highlighting core, free of any [`egui::Ui`] so it can be unit-tested.
///
/// `dark_mode` selects the theme, `font_id` is applied to every section and
/// `fallback_color` is used for plain sections and for syntect colours that
/// carry no alpha.
fn layout_job(
    text: &str,
    dark_mode: bool,
    font_id: egui::FontId,
    fallback_color: egui::Color32,
    syntax: &SyntaxReference,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    // No wrapping: long lines scroll instead of wrapping.
    job.wrap.max_width = f32::INFINITY;

    if text.is_empty() {
        return job;
    }

    // Performance guard: never hand a huge body to the highlighter.
    if text.len() > MAX_HIGHLIGHT_BYTES {
        append_plain(&mut job, text, &font_id, fallback_color);
        return job;
    }

    let syntaxes = syntax_set();
    let Some(theme) = theme_for(theme_set(), dark_mode) else {
        // Missing theme: degrade to plain text rather than fail.
        append_plain(&mut job, text, &font_id, fallback_color);
        return job;
    };

    let mut highlighter = HighlightLines::new(syntax, theme);
    // Bytes of `text` already covered by a section.
    let mut styled_bytes = 0usize;
    // Sections produced by the highlighter (plain fallbacks are not counted).
    let mut styled_sections = 0usize;
    let mut truncated = false;

    for line in LinesWithEndings::from(text) {
        if styled_sections >= MAX_STYLED_SECTIONS {
            truncated = true;
            break;
        }

        let ranges = match highlighter.highlight_line(line, syntaxes) {
            Ok(ranges) => ranges,
            Err(_) => {
                // Be conservative: leave the rest of the body plain.
                truncated = true;
                break;
            }
        };

        let mut line_bytes = 0usize;
        for (style, token) in ranges {
            if token.is_empty() {
                continue;
            }
            if styled_sections >= MAX_STYLED_SECTIONS {
                truncated = true;
                break;
            }
            job.append(token, 0.0, text_format(style, &font_id, fallback_color));
            styled_sections += 1;
            line_bytes += token.len();
            // Counted per token, so a mid-line cut leaves the plain tail starting
            // at the first byte that was not styled.
            styled_bytes += token.len();
        }

        if truncated {
            break;
        }

        // Defensive: if syntect ever failed to cover the whole line, stop here so
        // the plain tail below starts at the first unstyled byte.
        if line_bytes < line.len() {
            truncated = true;
            break;
        }
    }

    if truncated && styled_bytes < text.len() {
        append_plain(&mut job, &text[styled_bytes..], &font_id, fallback_color);
    }

    job
}

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn theme_set() -> &'static ThemeSet {
    THEME_SET.get_or_init(ThemeSet::load_defaults)
}

/// Picks a theme matching the egui visuals, with graceful degradation.
fn theme_for(themes: &ThemeSet, dark_mode: bool) -> Option<&Theme> {
    let preferred: &[&str] = if dark_mode {
        &DARK_THEME_PREFERENCE
    } else {
        &LIGHT_THEME_PREFERENCE
    };

    for name in preferred {
        if let Some(theme) = themes.themes.get(*name) {
            return Some(theme);
        }
    }

    // Fall back to any theme whose name has the right polarity, then to anything.
    let needle = if dark_mode { "dark" } else { "light" };
    themes
        .themes
        .iter()
        .find(|(name, _)| name.to_ascii_lowercase().contains(needle))
        .map(|(_, theme)| theme)
        .or_else(|| themes.themes.values().next())
}

fn append_plain(
    job: &mut egui::text::LayoutJob,
    text: &str,
    font_id: &egui::FontId,
    color: egui::Color32,
) {
    if text.is_empty() {
        return;
    }
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: font_id.clone(),
            color,
            ..Default::default()
        },
    );
}

fn text_format(
    style: Style,
    font_id: &egui::FontId,
    fallback_color: egui::Color32,
) -> egui::TextFormat {
    let mut format = egui::TextFormat {
        font_id: font_id.clone(),
        color: to_color32(style.foreground).unwrap_or(fallback_color),
        ..Default::default()
    };

    if style.font_style.contains(FontStyle::ITALIC) {
        format.italics = true;
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        format.underline = egui::Stroke::new(1.0_f32, format.color);
    }
    // `FontStyle::BOLD` is ignored: the default monospace family has no bold
    // face, so pretending otherwise would only produce a mismatched layout.

    format
}

/// syntect colours are straight (un)alpha; a zero alpha means "unset", which the
/// caller replaces with the widget's text colour.
fn to_color32(color: Color) -> Option<egui::Color32> {
    if color.a == 0 {
        return None;
    }
    Some(egui::Color32::from_rgba_unmultiplied(
        color.r, color.g, color.b, color.a,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn font() -> egui::FontId {
        egui::FontId::monospace(12.0)
    }

    fn json_syntax_ref() -> &'static SyntaxReference {
        syntax_set()
            .find_syntax_by_name("JSON")
            .expect("the default syntax set ships JSON")
    }

    fn fallback() -> egui::Color32 {
        egui::Color32::from_rgb(0xc0, 0xc0, 0xc0)
    }

    /// Re-assembles the text covered by the job's sections.
    fn joined(job: &egui::text::LayoutJob) -> String {
        job.sections
            .iter()
            .map(|section| &job.text[section.byte_range.clone()])
            .collect()
    }

    #[test]
    fn json_sample_yields_multiple_colored_sections() {
        let sample = "{\n  \"name\": \"rustman\",\n  \"count\": 42,\n  \"ok\": true,\n  \
                      \"items\": [1, 2, null],\n  \"nested\": { \"k\": \"v\" }\n}\n";

        let job = layout_job(sample, true, font(), fallback(), json_syntax_ref());

        assert!(
            job.sections.len() > 1,
            "expected several highlighted sections, got {}",
            job.sections.len()
        );
        assert_eq!(job.text, sample, "job text must equal the input exactly");
        assert_eq!(joined(&job), sample, "sections must cover the input exactly");
        assert_eq!(job.wrap.max_width, f32::INFINITY);
        assert!(job.sections.iter().all(|s| s.format.font_id == font()));

        let colors: HashSet<egui::Color32> =
            job.sections.iter().map(|s| s.format.color).collect();
        assert!(
            colors.len() > 1,
            "expected more than one colour, got {colors:?}"
        );
    }

    #[test]
    fn dark_and_light_visuals_pick_different_themes() {
        let dark = theme_for(theme_set(), true).expect("a dark theme");
        let light = theme_for(theme_set(), false).expect("a light theme");
        assert!(
            !std::ptr::eq(dark, light),
            "dark and light modes must not share a theme"
        );

        // Both modes must still produce a highlighted job.
        let sample = "{\n  \"a\": 1\n}";
        for dark_mode in [true, false] {
            let job = layout_job(sample, dark_mode, font(), fallback(), json_syntax_ref());
            assert!(job.sections.len() > 1, "dark_mode={dark_mode}");
            assert_eq!(joined(&job), sample, "dark_mode={dark_mode}");
        }
    }

    #[test]
    fn awkward_input_is_preserved_verbatim() {
        // Malformed JSON, non-ASCII text, CRLF endings, whitespace-only and
        // newline-only bodies must all come back byte-for-byte.
        for sample in [
            "plain text, not JSON: héllo — 日本語 🙂\n{\"broken\": ",
            "{\r\n  \"a\": \"b\"\r\n}\r\n",
            "   ",
            "\n\n",
        ] {
            let job = layout_job(sample, true, font(), fallback(), json_syntax_ref());
            assert_eq!(job.text, sample, "job text for {sample:?}");
            assert_eq!(joined(&job), sample, "sections for {sample:?}");
        }
    }

    #[test]
    fn empty_input_yields_an_empty_job() {
        let job = layout_job("", true, font(), fallback(), json_syntax_ref());
        assert!(job.sections.is_empty());
        assert!(job.text.is_empty());
        // Still a usable job: it must not constrain the galley width.
        assert_eq!(job.wrap.max_width, f32::INFINITY);
    }

    #[test]
    fn oversized_body_is_a_single_plain_section() {
        let big = format!(
            "{{\"payload\": \"{}\"}}",
            "a".repeat(MAX_HIGHLIGHT_BYTES + 1024)
        );
        assert!(big.len() > MAX_HIGHLIGHT_BYTES);

        let job = layout_job(&big, true, font(), fallback(), json_syntax_ref());

        assert_eq!(job.sections.len(), 1, "oversized bodies get no highlighting");
        assert_eq!(job.sections[0].byte_range, 0..big.len());
        assert_eq!(job.sections[0].format.color, fallback());
        assert_eq!(job.sections[0].format.font_id, font());
        assert_eq!(job.text, big);
        assert_eq!(job.wrap.max_width, f32::INFINITY);
    }

    #[test]
    fn editor_jobs_are_bounded_to_the_editor_width() {
        let job = with_wrap(layout_job("fn main() {}", true, font(), fallback(), json_syntax_ref()), 240.0);
        assert_eq!(job.wrap.max_width, 240.0);

        let unmeasured = with_wrap(layout_job("x", true, font(), fallback(), json_syntax_ref()), f32::NAN);
        assert_eq!(unmeasured.wrap.max_width, f32::INFINITY);

        let tiny = with_wrap(layout_job("x", true, font(), fallback(), json_syntax_ref()), 0.0);
        assert_eq!(tiny.wrap.max_width, 1.0);
    }

    #[test]
    fn section_cap_keeps_text_intact() {
        // ~60 KiB of tiny tokens: below the byte cap, far above the section cap.
        let mut big = String::from("[");
        for _ in 0..30_000 {
            big.push_str("1,");
        }
        big.push('1');
        big.push(']');
        assert!(big.len() <= MAX_HIGHLIGHT_BYTES);

        let job = layout_job(&big, true, font(), fallback(), json_syntax_ref());

        assert!(
            job.sections.len() >= MAX_STYLED_SECTIONS,
            "expected the cap to be reached, got {} sections",
            job.sections.len()
        );
        assert!(
            job.sections.len() <= MAX_STYLED_SECTIONS + 1,
            "cap not honoured: {} sections",
            job.sections.len()
        );
        assert_eq!(job.text, big);
        assert_eq!(joined(&job), big, "the plain tail must not drop text");
    }
}
