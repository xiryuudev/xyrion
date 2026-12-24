//! Native egui Markdown renderer.
//!
//! Renders CommonMark + GFM (tables, strikethrough, task lists, footnotes) into
//! native egui widgets inside the caller's [`egui::Ui`]. Nothing is fetched
//! from the network and no HTML is interpreted: raw HTML tags are dropped,
//! inline images become `[image: alt]` placeholders, and only `http`/`https`
//! links are allowed to open the system browser.
//!
//! Fenced `mermaid` blocks are rendered to SVG by `mermaid-rs-renderer`,
//! rasterised with `resvg` at 2x and cached as egui textures in
//! [`MarkdownCache`] (failures are cached too). Everything else is laid out
//! directly with egui, so the output reflows inside scroll areas and limited
//! widths.
//!
//! Public entry points:
//! - [`MarkdownCache::new`]
//! - [`render`]

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use eframe::egui::text::LayoutJob;
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Frame, Label,
    Layout, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Stroke, TextFormat, TextWrapMode, Ui,
    Vec2,
};
use egui_extras::syntax_highlighting::{highlight, CodeTheme};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

// ─────────────────────────────── palette ────────────────────────────────────
// Hard-coded dark palette matching `ui::theme` so this module is self-contained
// (the only caller-provided colour is the accent).

const TEXT: Color32 = Color32::from_rgb(226, 238, 250);
const STRONG: Color32 = Color32::WHITE;
const MUTED: Color32 = Color32::from_rgb(130, 155, 180);
const BORDER: Color32 = Color32::from_rgb(23, 46, 68);
const CODE_BG: Color32 = Color32::from_rgb(7, 15, 26);
const CODE_FG: Color32 = Color32::from_rgb(205, 222, 238);
const INLINE_CODE_BG: Color32 = Color32::from_rgb(20, 40, 62);
const INLINE_CODE_FG: Color32 = Color32::from_rgb(190, 225, 245);
const QUOTE_BG: Color32 = Color32::from_rgb(11, 22, 36);
const TABLE_HEAD_BG: Color32 = Color32::from_rgb(16, 31, 49);
const TABLE_ROW_BG: Color32 = Color32::from_rgb(10, 19, 32);
const TABLE_ROW_ALT: Color32 = Color32::from_rgb(8, 16, 27);
const SUCCESS: Color32 = Color32::from_rgb(52, 211, 153);

const BODY_SIZE: f32 = 13.5;
const CODE_SIZE: f32 = 12.5;
const TABLE_FONT: f32 = 13.0;
const CELL_PAD_X: f32 = 9.0;
const CELL_PAD_Y: f32 = 6.0;
const MAX_COL_W: f32 = 340.0;

/// Blend `color` with the given alpha (0..=1).
fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), a)
}

fn hash_str(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Available width for wrapping, guarded against non-finite values.
fn avail_width(ui: &Ui) -> f32 {
    let w = ui.available_width();
    if w.is_finite() {
        w.max(40.0)
    } else {
        640.0
    }
}

// ─────────────────────────────── cache ──────────────────────────────────────

#[derive(Clone)]
enum DiagramEntry {
    Ready {
        texture: egui::TextureHandle,
        /// Natural SVG size in points (before the 2x raster scale).
        size: Vec2,
    },
    Failed,
}

/// Per-chat cache of rasterised Mermaid diagrams and their failures.
///
/// Keyed by a hash of the Mermaid source. Keep one instance per rendered
/// conversation and pass it to [`render`] every frame; textures stay alive as
/// long as the cache holds them.
pub struct MarkdownCache {
    diagrams: HashMap<u64, DiagramEntry>,
}

impl MarkdownCache {
    pub fn new() -> Self {
        Self {
            diagrams: HashMap::new(),
        }
    }
}

impl Default for MarkdownCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Host callback for inline Markdown images (`![alt](source)`).
///
/// Implemented by `ui::media::MediaUi`: it resolves local paths/URLs, loads
/// the image in the background and draws it fit-to-width. Returning `false`
/// makes the renderer fall back to the classic `[image: alt]` placeholder.
pub trait InlineMediaHost {
    fn inline_image(
        &mut self,
        ui: &mut Ui,
        source: &str,
        alt: &str,
        max_width: f32,
        mctx: &crate::media::MediaCtx,
    ) -> bool;
}

/// Render CommonMark/GFM markdown into the current `ui`. `accent` is the theme
/// accent colour (used for links, list markers and blockquote bars).
///
/// Inline images are shown as the classic `[image: alt]` placeholder; use
/// [`render_with_media`] to render real images.
pub fn render(ui: &mut Ui, markdown: &str, cache: &mut MarkdownCache, accent: egui::Color32) {
    let blocks = parse_document(markdown);
    let mut renderer = Renderer {
        cache,
        accent,
        media: None,
        mctx: None,
    };
    renderer.blocks(ui, &blocks);
}

/// Like [`render`], but inline images (`![alt](path-or-url)`) are passed to
/// `media` (which loads and draws them). Fallback placeholder on `false`.
pub fn render_with_media(
    ui: &mut Ui,
    markdown: &str,
    cache: &mut MarkdownCache,
    accent: egui::Color32,
    media: &mut dyn InlineMediaHost,
    mctx: &crate::media::MediaCtx,
) {
    let blocks = parse_document(markdown);
    let mut renderer = Renderer {
        cache,
        accent,
        media: Some(media),
        mctx: Some(mctx),
    };
    renderer.blocks(ui, &blocks);
}

// ─────────────────────────────── AST ────────────────────────────────────────

#[derive(Debug, Clone)]
enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    Code {
        lang: String,
        code: String,
    },
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: u64,
        items: Vec<Vec<Block>>,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    Rule,
}

#[derive(Debug, Clone)]
enum Inline {
    Text(String),
    Code(String),
    SoftBreak,
    HardBreak,
    Image { alt: String, url: String },
    Task(bool),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strike(Vec<Inline>),
    Link { url: String, children: Vec<Inline> },
}

// ─────────────────────────────── parsing ────────────────────────────────────

fn parse_document(markdown: &str) -> Vec<Block> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    let events: Vec<Event<'_>> = Parser::new_ext(markdown, opts).collect();
    let mut idx = 0usize;
    parse_blocks(&events, &mut idx, &|_: &TagEnd| false, 0)
}

fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Consume the next event if it is an `End` tag (used after inline children).
fn eat_end(events: &[Event<'_>], idx: &mut usize) {
    if matches!(events.get(*idx), Some(Event::End(_))) {
        *idx += 1;
    }
}

/// Parse a sequence of block-level events until `stop` matches an `End` tag
/// (which is consumed) or the event stream ends.
fn parse_blocks(
    events: &[Event<'_>],
    idx: &mut usize,
    stop: &dyn Fn(&TagEnd) -> bool,
    depth: usize,
) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    if depth > 48 {
        // Defensive: never recurse without bound on pathological input.
        while *idx < events.len() {
            if let Event::End(end) = &events[*idx] {
                *idx += 1;
                if stop(end) {
                    break;
                }
            } else {
                *idx += 1;
            }
        }
        return blocks;
    }

    while *idx < events.len() {
        match &events[*idx] {
            Event::End(end) => {
                if stop(end) {
                    *idx += 1;
                    break;
                }
                *idx += 1;
            }
            Event::Start(Tag::Paragraph) => {
                *idx += 1;
                let inlines = parse_inlines(events, idx, depth + 1);
                if matches!(events.get(*idx), Some(Event::End(TagEnd::Paragraph))) {
                    *idx += 1;
                }
                blocks.push(Block::Paragraph(inlines));
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let level = heading_level_u8(*level);
                *idx += 1;
                let inlines = parse_inlines(events, idx, depth + 1);
                if matches!(events.get(*idx), Some(Event::End(TagEnd::Heading(_)))) {
                    *idx += 1;
                }
                blocks.push(Block::Heading { level, inlines });
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                    CodeBlockKind::Indented => String::new(),
                };
                *idx += 1;
                let mut code = String::new();
                while *idx < events.len() {
                    match &events[*idx] {
                        Event::Text(text) => {
                            code.push_str(text);
                            *idx += 1;
                        }
                        Event::End(TagEnd::CodeBlock) => {
                            *idx += 1;
                            break;
                        }
                        Event::Start(Tag::CodeBlock(_)) => break,
                        _ => {
                            *idx += 1;
                        }
                    }
                }
                blocks.push(Block::Code { lang, code });
            }
            Event::Start(Tag::BlockQuote(_)) => {
                *idx += 1;
                let inner = parse_blocks(
                    events,
                    idx,
                    &|e: &TagEnd| matches!(e, TagEnd::BlockQuote(_)),
                    depth + 1,
                );
                blocks.push(Block::Quote(inner));
            }
            Event::Start(Tag::List(start)) => {
                let ordered = start.is_some();
                let first = (*start).unwrap_or(1);
                *idx += 1;
                let mut items: Vec<Vec<Block>> = Vec::new();
                while *idx < events.len() {
                    match &events[*idx] {
                        Event::Start(Tag::Item) => {
                            *idx += 1;
                            let inner = parse_blocks(
                                events,
                                idx,
                                &|e: &TagEnd| matches!(e, TagEnd::Item),
                                depth + 1,
                            );
                            items.push(inner);
                        }
                        Event::End(TagEnd::List(_)) => {
                            *idx += 1;
                            break;
                        }
                        Event::End(_) => {
                            *idx += 1;
                            break;
                        }
                        _ => {
                            *idx += 1;
                        }
                    }
                }
                blocks.push(Block::List {
                    ordered,
                    start: first,
                    items,
                });
            }
            Event::Start(Tag::Table(aligns)) => {
                let aligns = aligns.clone();
                *idx += 1;
                let (head, rows) = parse_table(events, idx, depth + 1);
                blocks.push(Block::Table { aligns, head, rows });
            }
            Event::Start(Tag::HtmlBlock) => {
                // Raw HTML blocks are dropped entirely.
                *idx += 1;
                while *idx < events.len() {
                    if matches!(events[*idx], Event::End(TagEnd::HtmlBlock)) {
                        *idx += 1;
                        break;
                    }
                    *idx += 1;
                }
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                let label = label.to_string();
                *idx += 1;
                let mut inlines = vec![Inline::Text(format!("[^{}] ", label))];
                // Footnote bodies are usually a paragraph (sometimes a bare run
                // of inline events); fold the label into the first paragraph.
                if matches!(events.get(*idx), Some(Event::Start(Tag::Paragraph))) {
                    *idx += 1;
                }
                inlines.extend(parse_inlines(events, idx, depth + 1));
                if matches!(events.get(*idx), Some(Event::End(TagEnd::Paragraph))) {
                    *idx += 1;
                }
                blocks.push(Block::Paragraph(inlines));
            }
            Event::Start(_) => {
                // Unknown container: skip the opening tag and let its children
                // be parsed as ordinary blocks (best effort, never panics).
                *idx += 1;
            }
            Event::Rule => {
                *idx += 1;
                blocks.push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                let done = *done;
                *idx += 1;
                let mut inlines = vec![Inline::Task(done)];
                if matches!(events.get(*idx), Some(Event::Start(Tag::Paragraph))) {
                    // Loose list item: pulldown emits the marker before the
                    // paragraph wrapper; fold it into the paragraph start.
                    *idx += 1;
                    inlines.extend(parse_inlines(events, idx, depth + 1));
                    if matches!(events.get(*idx), Some(Event::End(TagEnd::Paragraph))) {
                        *idx += 1;
                    }
                } else {
                    inlines.extend(parse_inlines(events, idx, depth + 1));
                }
                blocks.push(Block::Paragraph(inlines));
            }
            _ => {
                // Inline events outside a paragraph (e.g. tight list items)
                // form an implicit paragraph.
                let before = *idx;
                let inlines = parse_inlines(events, idx, depth + 1);
                if *idx == before {
                    *idx += 1;
                } else if !inlines.is_empty() {
                    blocks.push(Block::Paragraph(inlines));
                }
            }
        }
    }

    blocks
}

/// Parse inline events until a non-inline `Start`/`End` tag or `Rule` is found.
fn parse_inlines(events: &[Event<'_>], idx: &mut usize, depth: usize) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    if depth > 48 {
        return out;
    }
    while *idx < events.len() {
        match &events[*idx] {
            Event::Text(text) => {
                out.push(Inline::Text(text.to_string()));
                *idx += 1;
            }
            Event::Code(code) => {
                out.push(Inline::Code(code.to_string()));
                *idx += 1;
            }
            Event::SoftBreak => {
                out.push(Inline::SoftBreak);
                *idx += 1;
            }
            Event::HardBreak => {
                out.push(Inline::HardBreak);
                *idx += 1;
            }
            Event::FootnoteReference(label) => {
                out.push(Inline::Text(format!("[^{}]", label)));
                *idx += 1;
            }
            Event::TaskListMarker(done) => {
                out.push(Inline::Task(*done));
                *idx += 1;
            }
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                out.push(Inline::Code(text.to_string()));
                *idx += 1;
            }
            Event::InlineHtml(_) | Event::Html(_) => {
                // Drop raw HTML tags; surrounding text is kept.
                *idx += 1;
            }
            Event::Start(Tag::Emphasis) => {
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                out.push(Inline::Emphasis(children));
            }
            Event::Start(Tag::Strong) => {
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                out.push(Inline::Strong(children));
            }
            Event::Start(Tag::Strikethrough) => {
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                out.push(Inline::Strike(children));
            }
            Event::Start(Tag::Superscript) | Event::Start(Tag::Subscript) => {
                // Not enabled, but be forgiving if they ever appear.
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                out.extend(children);
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                let url = dest_url.to_string();
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                out.push(Inline::Link { url, children });
            }
            Event::Start(Tag::Image { dest_url, .. }) => {
                let url = dest_url.to_string();
                *idx += 1;
                let children = parse_inlines(events, idx, depth + 1);
                eat_end(events, idx);
                let mut alt = String::new();
                flatten_text(&children, &mut alt);
                out.push(Inline::Image { alt, url });
            }
            Event::Start(_) | Event::End(_) | Event::Rule => break,
        }
    }
    out
}

fn flatten_text(inlines: &[Inline], out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text(text) | Inline::Code(text) => out.push_str(text),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::Task(done) => out.push_str(if *done { "[x] " } else { "[ ] " }),
            Inline::SoftBreak | Inline::HardBreak => out.push(' '),
            Inline::Emphasis(children) | Inline::Strong(children) | Inline::Strike(children) => {
                flatten_text(children, out);
            }
            Inline::Link { children, .. } => flatten_text(children, out),
        }
    }
}

/// Parse a GFM table body (after `Start(Table)` was consumed) until `End(Table)`.
fn parse_table(
    events: &[Event<'_>],
    idx: &mut usize,
    depth: usize,
) -> (Vec<Vec<Inline>>, Vec<Vec<Vec<Inline>>>) {
    let mut head: Vec<Vec<Inline>> = Vec::new();
    let mut rows: Vec<Vec<Vec<Inline>>> = Vec::new();
    let mut in_head = false;
    let mut current_row: Option<Vec<Vec<Inline>>> = None;

    while *idx < events.len() {
        match &events[*idx] {
            Event::Start(Tag::TableHead) => {
                in_head = true;
                *idx += 1;
            }
            Event::End(TagEnd::TableHead) => {
                in_head = false;
                *idx += 1;
            }
            Event::Start(Tag::TableRow) => {
                current_row = Some(Vec::new());
                *idx += 1;
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(row) = current_row.take() {
                    rows.push(row);
                }
                *idx += 1;
            }
            Event::Start(Tag::TableCell) => {
                *idx += 1;
                let cell = parse_inlines(events, idx, depth + 1);
                if matches!(events.get(*idx), Some(Event::End(TagEnd::TableCell))) {
                    *idx += 1;
                }
                if in_head {
                    head.push(cell);
                } else if let Some(row) = current_row.as_mut() {
                    row.push(cell);
                } else {
                    // Malformed table (cell outside a row): start an implicit row.
                    current_row = Some(vec![cell]);
                }
            }
            Event::End(TagEnd::Table) => {
                *idx += 1;
                break;
            }
            Event::End(_) | Event::Start(_) => {
                *idx += 1;
            }
            _ => {
                *idx += 1;
            }
        }
    }

    if let Some(row) = current_row.take() {
        if !row.is_empty() {
            rows.push(row);
        }
    }
    (head, rows)
}

// ─────────────────────────────── inline layout ──────────────────────────────

#[derive(Debug, Clone)]
struct LinkSpan {
    /// Byte range into the `LayoutJob` text.
    start: usize,
    end: usize,
    url: String,
}

#[derive(Clone)]
struct InlineStyle {
    size: f32,
    color: Color32,
    strong: bool,
    italic: bool,
    strike: bool,
    link: Option<String>,
}

fn text_format(style: &InlineStyle, accent: Color32) -> TextFormat {
    let is_link = style.link.is_some();
    let color = if is_link {
        accent
    } else if style.strong {
        STRONG
    } else {
        style.color
    };
    TextFormat {
        font_id: FontId::new(style.size, FontFamily::Proportional),
        color,
        italics: style.italic,
        underline: if is_link {
            Stroke::new(1.0, accent)
        } else {
            Stroke::NONE
        },
        strikethrough: if style.strike {
            Stroke::new(1.0, MUTED)
        } else {
            Stroke::NONE
        },
        ..Default::default()
    }
}

fn push_inlines(
    job: &mut LayoutJob,
    links: &mut Vec<LinkSpan>,
    inlines: &[Inline],
    style: &InlineStyle,
    accent: Color32,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                let start = job.text.len();
                let fmt = text_format(style, accent);
                job.append(text, 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::Code(code) => {
                let mut fmt = text_format(style, accent);
                fmt.font_id = FontId::new((style.size - 0.5).max(8.0), FontFamily::Monospace);
                fmt.color = INLINE_CODE_FG;
                fmt.background = INLINE_CODE_BG;
                fmt.background_margin = Margin::symmetric(3, 1);
                fmt.background_corner_radius = CornerRadius::same(4);
                fmt.background_stroke = Stroke::new(1.0, BORDER);
                fmt.expand_bg = 0.0;
                fmt.underline = Stroke::NONE;
                fmt.italics = false;
                let start = job.text.len();
                job.append(code, 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::Task(done) => {
                // ASCII checkbox: the bundled egui fonts have no U+2610/U+2611.
                let start = job.text.len();
                let mut fmt = text_format(style, accent);
                fmt.color = accent;
                job.append(if *done { "[x] " } else { "[ ] " }, 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::SoftBreak => {
                let start = job.text.len();
                let fmt = text_format(style, accent);
                job.append(" ", 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::HardBreak => {
                let start = job.text.len();
                let fmt = text_format(style, accent);
                job.append("\n", 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::Image { alt, .. } => {
                let label = if alt.trim().is_empty() {
                    "[image]".to_string()
                } else {
                    format!("[image: {}]", alt.trim())
                };
                let start = job.text.len();
                let mut fmt = text_format(style, accent);
                if style.link.is_none() && !style.strong {
                    fmt.color = MUTED;
                }
                job.append(&label, 0.0, fmt);
                let end = job.text.len();
                if let Some(url) = &style.link {
                    links.push(LinkSpan {
                        start,
                        end,
                        url: url.clone(),
                    });
                }
            }
            Inline::Emphasis(children) => {
                let mut child = style.clone();
                child.italic = true;
                push_inlines(job, links, children, &child, accent);
            }
            Inline::Strong(children) => {
                let mut child = style.clone();
                child.strong = true;
                push_inlines(job, links, children, &child, accent);
            }
            Inline::Strike(children) => {
                let mut child = style.clone();
                child.strike = true;
                push_inlines(job, links, children, &child, accent);
            }
            Inline::Link { url, children } => {
                let mut child = style.clone();
                child.link = Some(url.clone());
                push_inlines(job, links, children, &child, accent);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_inline_job(
    inlines: &[Inline],
    size: f32,
    base_color: Color32,
    accent: Color32,
    wrap_width: f32,
    force_strong: bool,
    halign: Align,
) -> (LayoutJob, Vec<LinkSpan>) {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    // Keep normal word wrapping (`break_anywhere = false`): epaint's line
    // breaker already emergency-breaks a token that cannot fit on a line
    // (long URLs/paths/inline code), and `render_inline_job` has a defensive
    // break-anywhere re-layout if a galley still exceeds the available width.
    // Setting break_anywhere here would split ordinary words mid-word at the
    // end of every line ("e / rror"), which looked broken in chat.
    job.wrap.break_anywhere = false;
    job.halign = halign;
    job.justify = false;
    job.first_row_min_height = 0.0;
    let mut links: Vec<LinkSpan> = Vec::new();
    let style = InlineStyle {
        size,
        color: base_color,
        strong: force_strong,
        italic: false,
        strike: false,
        link: None,
    };
    push_inlines(&mut job, &mut links, inlines, &style, accent);
    (job, links)
}

fn byte_at_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map(|(byte, _)| byte)
        .unwrap_or(text.len())
}

fn link_at<'a>(links: &'a [LinkSpan], byte: usize) -> Option<&'a LinkSpan> {
    links.iter().find(|l| byte >= l.start && byte < l.end)
}

/// Find the link under `rel` (position relative to the galley origin).
///
/// Walks the laid-out glyphs and maps their character offset back to the byte
/// ranges recorded while building the job, so wrapped links hit-test exactly
/// where the glyphs are painted (including spaces inside link text).
fn link_under_pointer<'a>(
    galley: &egui::Galley,
    links: &'a [LinkSpan],
    rel: Vec2,
) -> Option<&'a LinkSpan> {
    if links.is_empty() {
        return None;
    }
    let text = galley.job.text.as_str();
    let mut char_idx = 0usize;
    for placed in &galley.rows {
        let row_rect = placed.rect();
        let in_row = rel.y >= row_rect.top() && rel.y <= row_rect.bottom();
        if in_row {
            for glyph in &placed.row.glyphs {
                let gx = placed.pos.x + glyph.pos.x;
                if rel.x >= gx && rel.x < gx + glyph.advance_width {
                    return link_at(links, byte_at_char(text, char_idx));
                }
                char_idx += 1;
            }
        } else {
            char_idx += placed.row.glyphs.len();
        }
        // A row that came from an explicit `\n` omits the newline glyph.
        if placed.ends_with_newline {
            char_idx += 1;
        }
    }
    None
}

/// Open an `http`/`https` URL in the system browser; anything else is ignored.
fn open_url(url: &str) {
    let url = url.trim();
    if url.is_empty() {
        return;
    }
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return;
    }
    let _ = std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Lay out `job` with the current fonts, paint it, and make link runs clickable.
///
/// Prose is painted from an explicit galley rather than a `Label` so link hit
/// regions match the laid-out glyph positions exactly (including wrapped lines).
/// Code blocks use selectable `Label`s instead.
///
/// `embolden` double-paints the whole galley with a sub-pixel offset to fake a
/// bold weight: the bundled egui fonts ship no bold face, so headings and table
/// headers would otherwise differ from body text only by size/colour. (Inline
/// `**strong**` runs use the brighter [`STRONG`] colour because they share a
/// galley with regular-weight neighbours.)
fn render_inline_job(ui: &mut Ui, job: LayoutJob, links: &[LinkSpan], embolden: bool) {
    if job.text.trim().is_empty() {
        return;
    }
    // Normal word wrapping: epaint already emergency-breaks an over-long
    // token (long URL/path/inline code) when it cannot fit on a line. Do NOT
    // set break_anywhere here: that splits ordinary words mid-word at line
    // ends ("e / rror"), which looked broken in chat. The chat layout pins
    // each message row and bubble to the viewport so a wide child cannot push
    // right-aligned user bubbles past the window edge.
    let galley = ui.painter().layout_job(job);
    let size = galley.size();
    if size.x <= 0.0 || size.y <= 0.0 {
        return;
    }
    let sense = if links.is_empty() {
        Sense::hover()
    } else {
        Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    ui.painter().galley(rect.min, galley.clone(), TEXT);
    if embolden {
        ui.painter()
            .galley(rect.min + vec2(0.6, 0.0), galley.clone(), TEXT);
    }
    if links.is_empty() {
        return;
    }
    if let Some(pos) = response.hover_pos() {
        if rect.contains(pos) && link_under_pointer(&galley, links, pos - rect.min).is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
    }
    if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            if rect.contains(pos) {
                if let Some(link) = link_under_pointer(&galley, links, pos - rect.min) {
                    open_url(&link.url);
                }
            }
        }
    }
}

fn heading_size(level: u8) -> f32 {
    match level {
        1 => 22.0,
        2 => 19.0,
        3 => 16.5,
        4 => 15.0,
        5 => 14.0,
        _ => 13.0,
    }
}

fn is_task_item(item: &[Block]) -> bool {
    matches!(
        item.first(),
        Some(Block::Paragraph(inlines))
            if matches!(inlines.first(), Some(Inline::Task(_)))
    )
}

// ─────────────────────────────── table structs ──────────────────────────────

struct TableCellRender {
    galley: Option<Arc<egui::Galley>>,
    links: Vec<LinkSpan>,
    /// Text origin x relative to the table's left edge (already aligned).
    x: f32,
    /// Fake-bold: header cells are double-painted (see [`render_inline_job`]).
    embolden: bool,
}

struct TableRowRender {
    cells: Vec<TableCellRender>,
    height: f32,
}

fn table_link_at<'a>(
    row: &'a TableRowRender,
    row_rect: Rect,
    pos: Pos2,
    widths: &[f32],
) -> Option<&'a LinkSpan> {
    if !row_rect.contains(pos) {
        return None;
    }
    let rel_x = pos.x - row_rect.left();
    let mut x = 0.0f32;
    for (c, cell) in row.cells.iter().enumerate() {
        let col_w = widths.get(c).copied().unwrap_or(0.0);
        if rel_x >= x && rel_x < x + col_w {
            let galley = cell.galley.as_ref()?;
            let rel = pos - pos2(row_rect.left() + cell.x, row_rect.top() + CELL_PAD_Y);
            if rel.x < 0.0 || rel.y < 0.0 || rel.x > galley.size().x || rel.y > galley.size().y {
                return None;
            }
            return link_under_pointer(galley, &cell.links, rel);
        }
        x += col_w;
    }
    None
}

// ─────────────────────────────── renderer ───────────────────────────────────

struct Renderer<'a> {
    cache: &'a mut MarkdownCache,
    accent: Color32,
    media: Option<&'a mut dyn InlineMediaHost>,
    mctx: Option<&'a crate::media::MediaCtx>,
}

impl<'a> Renderer<'a> {
    fn blocks(&mut self, ui: &mut Ui, blocks: &[Block]) {
        for (i, block) in blocks.iter().enumerate() {
            if i > 0 {
                let gap = match block {
                    Block::Heading { level, .. } => {
                        if *level <= 2 {
                            10.0
                        } else {
                            7.0
                        }
                    }
                    Block::Code { .. } | Block::Table { .. } | Block::Quote(_) => 8.0,
                    _ => 6.0,
                };
                ui.add_space(gap);
            }
            self.block(ui, block);
        }
    }

    fn block(&mut self, ui: &mut Ui, block: &Block) {
        match block {
            Block::Heading { level, inlines } => self.heading(ui, *level, inlines),
            Block::Paragraph(inlines) => self.paragraph(ui, inlines),
            Block::Code { lang, code } => {
                if lang.eq_ignore_ascii_case("mermaid") {
                    self.mermaid_block(ui, code);
                } else {
                    plain_code_block(ui, code, lang);
                }
            }
            Block::Quote(children) => self.quote(ui, children),
            Block::List {
                ordered,
                start,
                items,
            } => self.list(ui, *ordered, *start, items),
            Block::Table { aligns, head, rows } => self.table(ui, aligns, head, rows),
            Block::Rule => {
                let width = avail_width(ui);
                let (rect, _) = ui.allocate_exact_size(vec2(width, 9.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        pos2(rect.left(), rect.center().y),
                        pos2(rect.right(), rect.center().y),
                    ],
                    Stroke::new(1.0, BORDER),
                );
            }
        }
    }

    fn heading(&mut self, ui: &mut Ui, level: u8, inlines: &[Inline]) {
        let width = avail_width(ui);
        let (job, links) = build_inline_job(
            inlines,
            heading_size(level),
            STRONG,
            self.accent,
            width,
            true,
            Align::LEFT,
        );
        render_inline_job(ui, job, &links, true);
        ui.add_space(if level <= 2 { 4.0 } else { 2.0 });
    }

    fn paragraph(&mut self, ui: &mut Ui, inlines: &[Inline]) {
        if inlines.iter().any(|i| matches!(i, Inline::Image { .. })) {
            self.paragraph_with_media(ui, inlines);
            return;
        }
        let width = avail_width(ui);
        let (job, links) = build_inline_job(
            inlines,
            BODY_SIZE,
            TEXT,
            self.accent,
            width,
            false,
            Align::LEFT,
        );
        render_inline_job(ui, job, &links, false);
    }

    /// Paragraph that contains one or more `![alt](source)` images: text runs
    /// render as normal labels, each image is drawn (fit-to-width) on its own
    /// line by the media host. Without a host (or when the host declines), the
    /// classic `[image: alt]` placeholder is kept.
    fn paragraph_with_media(&mut self, ui: &mut Ui, inlines: &[Inline]) {
        let accent = self.accent;
        let width = avail_width(ui);
        let mut chunk: Vec<Inline> = Vec::new();
        let flush_chunk = |ui: &mut Ui, chunk: &mut Vec<Inline>| {
            let has_content = chunk.iter().any(|i| match i {
                Inline::Text(t) => !t.trim().is_empty(),
                Inline::SoftBreak | Inline::HardBreak => false,
                Inline::Image { .. } => false,
                _ => true,
            });
            if has_content {
                let (job, links) =
                    build_inline_job(chunk, BODY_SIZE, TEXT, accent, width, false, Align::LEFT);
                render_inline_job(ui, job, &links, false);
            }
            chunk.clear();
        };
        for inline in inlines {
            match inline {
                Inline::Image { alt, url } => {
                    // Drop whitespace-only text runs around images so the image
                    // starts at the left margin.
                    flush_chunk(ui, &mut chunk);
                    let rendered = match (self.media.as_deref_mut(), self.mctx) {
                        (Some(host), Some(mctx)) => host.inline_image(ui, url, alt, width, mctx),
                        _ => false,
                    };
                    if !rendered {
                        let label = if alt.trim().is_empty() {
                            "[image]".to_string()
                        } else {
                            format!("[image: {}]", alt.trim())
                        };
                        ui.label(RichText::new(label).size(BODY_SIZE).color(MUTED));
                    }
                    ui.add_space(4.0);
                }
                other => chunk.push(other.clone()),
            }
        }
        flush_chunk(ui, &mut chunk);
    }

    fn quote(&mut self, ui: &mut Ui, blocks: &[Block]) {
        let accent = self.accent;
        let out = Frame::new()
            .fill(QUOTE_BG)
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin {
                left: 12,
                right: 10,
                top: 7,
                bottom: 7,
            })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.blocks(ui, blocks);
            });
        let rect = out.response.rect;
        let bar = Rect::from_min_max(
            pos2(rect.left() + 3.0, rect.top() + 4.0),
            pos2(rect.left() + 5.5, rect.bottom() - 4.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(1), with_alpha(accent, 0.85));
    }

    fn list(&mut self, ui: &mut Ui, ordered: bool, start: u64, items: &[Vec<Block>]) {
        let accent = self.accent;
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                ui.add_space(3.0);
            }
            if is_task_item(item) {
                // The checkbox is rendered inline as the first token; no bullet.
                self.blocks(ui, item);
                continue;
            }
            let marker = if ordered {
                format!("{}.", start.saturating_add(i as u64))
            } else {
                "•".to_string()
            };
            let marker_w = if ordered { 26.0 } else { 16.0 };
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.add_sized(
                    vec2(marker_w, 18.0),
                    Label::new(
                        RichText::new(marker)
                            .size(BODY_SIZE)
                            .color(with_alpha(accent, 0.95)),
                    ),
                );
                ui.vertical(|ui| {
                    self.blocks(ui, item);
                });
            });
        }
    }

    fn table(
        &mut self,
        ui: &mut Ui,
        aligns: &[Alignment],
        head: &[Vec<Inline>],
        rows: &[Vec<Vec<Inline>>],
    ) {
        let accent = self.accent;

        // GFM always emits a header; be forgiving if one is missing.
        let (head, body): (&[Vec<Inline>], &[Vec<Vec<Inline>>]) =
            if head.is_empty() && !rows.is_empty() {
                (&rows[0], &rows[1..])
            } else {
                (head, rows)
            };
        let ncols = head
            .len()
            .max(body.iter().map(|r| r.len()).max().unwrap_or(0));
        if ncols == 0 {
            return;
        }

        // Defensive fallback for absurdly wide tables: flatten each row to a
        // paragraph instead of allocating thousands of columns.
        if ncols > 32 {
            for (ri, row) in std::iter::once(head)
                .chain(body.iter().map(|r| r.as_slice()))
                .enumerate()
            {
                if ri > 0 {
                    ui.add_space(3.0);
                }
                let mut inlines: Vec<Inline> = Vec::new();
                for (ci, cell) in row.iter().enumerate() {
                    if ci > 0 {
                        inlines.push(Inline::Text("  |  ".to_string()));
                    }
                    inlines.extend(cell.iter().cloned());
                }
                self.paragraph(ui, &inlines);
            }
            return;
        }

        let align_at =
            |c: usize| -> Alignment { aligns.get(c).copied().unwrap_or(Alignment::None) };
        let avail = avail_width(ui);

        let mut all_rows: Vec<&[Vec<Inline>]> = Vec::with_capacity(body.len() + 1);
        all_rows.push(head);
        for row in body {
            all_rows.push(row.as_slice());
        }

        // Pass 1: natural column widths (unwrapped).
        let mut natural = vec![48.0f32; ncols];
        for (ri, row) in all_rows.iter().enumerate() {
            for (c, cell) in row.iter().enumerate().take(ncols) {
                if cell.is_empty() {
                    continue;
                }
                let (job, _) = build_inline_job(
                    cell,
                    TABLE_FONT,
                    if ri == 0 { STRONG } else { TEXT },
                    accent,
                    f32::INFINITY,
                    ri == 0,
                    Align::LEFT,
                );
                if job.text.trim().is_empty() {
                    continue;
                }
                let galley = ui.painter().layout_job(job);
                let w = galley.size().x + 2.0 * CELL_PAD_X;
                if w.is_finite() && w > natural[c] {
                    natural[c] = w.min(2000.0);
                }
            }
        }

        // Pass 2: final column widths. Fit into the available width when
        // possible (leaving half a point of slack so float rounding cannot
        // trigger a spurious horizontal scrollbar); otherwise cap columns and
        // let the horizontal scroll area handle the overflow.
        let total_natural: f32 = natural.iter().sum::<f32>().max(1.0);
        let widths: Vec<f32> = if total_natural <= avail {
            let target = (avail - 0.5).max(1.0);
            let scale = target / total_natural;
            natural.iter().map(|w| (w * scale).max(48.0)).collect()
        } else {
            natural.iter().map(|w| w.clamp(48.0, MAX_COL_W)).collect()
        };
        let total_w: f32 = widths.iter().sum::<f32>().max(1.0);

        // Build each cell galley at its final wrap width.
        let mut table_rows: Vec<TableRowRender> = Vec::with_capacity(all_rows.len());
        for (ri, row) in all_rows.iter().enumerate() {
            let is_head = ri == 0;
            let mut cells: Vec<TableCellRender> = Vec::with_capacity(ncols);
            let mut max_h = 0.0f32;
            let mut x = 0.0f32;
            for c in 0..ncols {
                let col_w = widths[c];
                let inner_w = (col_w - 2.0 * CELL_PAD_X).max(16.0);
                let (job, links) = match row.get(c) {
                    Some(inl) if !inl.is_empty() => build_inline_job(
                        inl,
                        TABLE_FONT,
                        if is_head { STRONG } else { TEXT },
                        accent,
                        inner_w,
                        is_head,
                        Align::LEFT,
                    ),
                    _ => (LayoutJob::default(), Vec::new()),
                };
                let galley = if job.text.trim().is_empty() {
                    None
                } else {
                    Some(ui.painter().layout_job(job))
                };
                let text_w = galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
                let text_h = galley.as_ref().map(|g| g.size().y).unwrap_or(0.0);
                let off = match align_at(c) {
                    Alignment::Center => ((inner_w - text_w) * 0.5).max(0.0),
                    Alignment::Right => (inner_w - text_w).max(0.0),
                    _ => 0.0,
                };
                cells.push(TableCellRender {
                    galley,
                    links,
                    x: x + CELL_PAD_X + off,
                    embolden: is_head,
                });
                if text_h.is_finite() {
                    max_h = max_h.max(text_h);
                }
                x += col_w;
            }
            let height = (max_h + 2.0 * CELL_PAD_Y).max(26.0);
            table_rows.push(TableRowRender { cells, height });
        }

        // Paint the table; scroll horizontally when it is wider than the ui.
        let scroll_id = ui.auto_id_with("md-table");
        ScrollArea::horizontal()
            .id_salt(scroll_id)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let line = Stroke::new(1.0, BORDER);
                let row_count = table_rows.len();
                for (ri, row) in table_rows.iter().enumerate() {
                    let is_head = ri == 0;
                    let has_links = row.cells.iter().any(|c| !c.links.is_empty());
                    let sense = if has_links {
                        Sense::click()
                    } else {
                        Sense::hover()
                    };
                    let (row_rect, response) =
                        ui.allocate_exact_size(vec2(total_w, row.height), sense);
                    let painter = ui.painter().clone();

                    let bg = if is_head {
                        TABLE_HEAD_BG
                    } else if ri % 2 == 0 {
                        TABLE_ROW_ALT
                    } else {
                        TABLE_ROW_BG
                    };
                    painter.rect_filled(row_rect, CornerRadius::ZERO, bg);

                    for cell in &row.cells {
                        if let Some(galley) = &cell.galley {
                            let pos = pos2(row_rect.left() + cell.x, row_rect.top() + CELL_PAD_Y);
                            painter.galley(pos, galley.clone(), TEXT);
                            if cell.embolden {
                                painter.galley(pos + vec2(0.6, 0.0), galley.clone(), TEXT);
                            }
                        }
                    }

                    // Grid lines: each row draws its top edge, its left/right
                    // edges, and the internal vertical separators; the last row
                    // also draws the bottom edge. Rows are contiguous, so each
                    // boundary is painted exactly once.
                    let top = row_rect.top() + 0.5;
                    let bottom = row_rect.bottom() - 0.5;
                    painter.line_segment(
                        [
                            pos2(row_rect.left() + 0.5, top),
                            pos2(row_rect.right() - 0.5, top),
                        ],
                        line,
                    );
                    painter.line_segment(
                        [
                            pos2(row_rect.left() + 0.5, row_rect.top()),
                            pos2(row_rect.left() + 0.5, row_rect.bottom()),
                        ],
                        line,
                    );
                    painter.line_segment(
                        [
                            pos2(row_rect.right() - 0.5, row_rect.top()),
                            pos2(row_rect.right() - 0.5, row_rect.bottom()),
                        ],
                        line,
                    );
                    let mut x = 0.0f32;
                    for c in 0..ncols.saturating_sub(1) {
                        x += widths[c];
                        painter.line_segment(
                            [
                                pos2(row_rect.left() + x, row_rect.top()),
                                pos2(row_rect.left() + x, row_rect.bottom()),
                            ],
                            line,
                        );
                    }
                    if ri + 1 == row_count {
                        painter.line_segment(
                            [
                                pos2(row_rect.left() + 0.5, bottom),
                                pos2(row_rect.right() - 0.5, bottom),
                            ],
                            line,
                        );
                    }

                    if has_links {
                        if let Some(pos) = response.hover_pos() {
                            if table_link_at(row, row_rect, pos, &widths).is_some() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                        }
                        if response.clicked() {
                            if let Some(pos) = response.interact_pointer_pos() {
                                if let Some(link) = table_link_at(row, row_rect, pos, &widths) {
                                    open_url(&link.url);
                                }
                            }
                        }
                    }
                }
            });
    }

    fn mermaid_block(&mut self, ui: &mut Ui, src: &str) {
        let src = src.trim_end_matches(|c: char| c == '\n' || c == '\r');
        let key = hash_str(src);
        let cached = self.cache.diagrams.get(&key).cloned();
        let entry = match cached {
            Some(entry) => entry,
            None => {
                let entry = match render_mermaid(ui.ctx(), src, key) {
                    Some((texture, size)) => DiagramEntry::Ready { texture, size },
                    None => DiagramEntry::Failed,
                };
                self.cache.diagrams.insert(key, entry.clone());
                entry
            }
        };

        match entry {
            DiagramEntry::Ready { texture, size } => {
                let avail = avail_width(ui);
                let natural_w = size.x.max(1.0);
                let natural_h = size.y.max(1.0);
                let mut scale = (avail / natural_w).min(1.0);
                if natural_h * scale > 2400.0 {
                    scale = 2400.0 / natural_h;
                }
                let disp = vec2((natural_w * scale).max(1.0), (natural_h * scale).max(1.0));
                let pad = ((ui.available_width() - disp.x) * 0.5).max(0.0);
                ui.horizontal(|ui| {
                    if pad > 0.5 {
                        ui.add_space(pad);
                    }
                    ui.add(egui::Image::new((texture.id(), disp)));
                });
                ui.add_space(6.0);
                let _ = egui::CollapsingHeader::new(
                    RichText::new("Source").size(11.5).monospace().color(MUTED),
                )
                .id_salt(ui.auto_id_with(("md-mermaid-src", key)))
                .default_open(false)
                .show(ui, |ui| {
                    plain_code_block(ui, src, "mermaid");
                });
            }
            DiagramEntry::Failed => {
                // Fall back to the plain code block (label still says "mermaid").
                plain_code_block(ui, src, "mermaid");
            }
        }
    }
}

// ─────────────────────────────── mermaid ────────────────────────────────────

fn mermaid_resolver() -> &'static resvg::usvg::FontdbResolver {
    static RESOLVER: OnceLock<resvg::usvg::FontdbResolver> = OnceLock::new();
    RESOLVER.get_or_init(|| resvg::usvg::FontdbResolver::system())
}

/// Render Mermaid source to a cached egui texture.
///
/// Pipeline: `mermaid_rs_renderer::render` → SVG string → `usvg::Tree` (system
/// fonts via `FontdbResolver`) → `resvg` → tiny-skia pixmap → `ColorImage` →
/// egui texture. Returns the texture and the SVG's natural point size.
fn render_mermaid(ctx: &egui::Context, src: &str, key: u64) -> Option<(egui::TextureHandle, Vec2)> {
    // The Mermaid renderer is third-party code: contain any panic so a single
    // bad diagram degrades to the plain code fallback instead of killing the UI.
    let raster = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rasterize_mermaid(src)))
        .ok()
        .flatten()?;
    let (image, size) = raster;
    let texture = ctx.load_texture(
        format!("mermaid-{key:016x}"),
        image,
        egui::TextureOptions::LINEAR,
    );
    Some((texture, size))
}

/// Rasterise Mermaid source to a premultiplied RGBA image plus its natural size.
fn rasterize_mermaid(src: &str) -> Option<(egui::ColorImage, Vec2)> {
    // Use the renderer's dark theme and match the Xyrion panel background so
    // diagrams blend into the chat/artifact surfaces instead of a white box.
    let mut theme = mermaid_rs_renderer::Theme::dark();
    theme.background = "#0d141b".to_string();
    theme.cluster_background = "#0f1c25".to_string();
    let options = mermaid_rs_renderer::RenderOptions {
        theme,
        ..Default::default()
    };
    let svg = mermaid_rs_renderer::render_with_options(src, options).ok()?;
    let tree = {
        let mut options = resvg::usvg::Options::default();
        options.font_family = "sans-serif".to_string();
        let mut resolvers = resvg::usvg::Resolvers::default();
        resolvers.font = mermaid_resolver();
        resvg::usvg::Tree::from_str(&svg, &options, &resolvers).ok()?
    };
    let size = tree.size();
    let w = size.width();
    let h = size.height();
    if !w.is_finite() || !h.is_finite() || w <= 0.5 || h <= 0.5 {
        return None;
    }

    // 2x raster scale, capped to ~1600px wide and 4096px tall so a broken or
    // enormous diagram cannot exhaust memory.
    let mut scale = 2.0f32;
    if w * scale > 1600.0 {
        scale = 1600.0 / w;
    }
    if h * scale > 4096.0 {
        scale = (4096.0 / h).min(scale);
    }
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let pw = ((w * scale).ceil() as i64).clamp(1, 1600) as u32;
    let ph = ((h * scale).ceil() as i64).clamp(1, 4096) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(pw, ph)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // tiny-skia pixmaps are premultiplied RGBA; mermaid draws an opaque
    // background rect (theme background), so the image is opaque.
    let image =
        egui::ColorImage::from_rgba_premultiplied([pw as usize, ph as usize], pixmap.data());
    Some((image, vec2(w, h)))
}

// ─────────────────────────────── code blocks ────────────────────────────────

/// Map a markdown info-string language to a token the `syntect` highlighter
/// resolves (it matches names case-sensitively or by file extension, so
/// `rust`/`python`/`typescript` need mapping). `None` → plain monospace.
fn highlight_token(lang: &str) -> Option<&'static str> {
    match lang.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some("rs"),
        "python" | "py" | "python3" => Some("py"),
        "javascript" | "js" | "jsx" | "mjs" | "cjs" => Some("js"),
        "typescript" | "ts" | "tsx" => Some("ts"),
        "bash" | "sh" | "shell" | "zsh" | "console" => Some("sh"),
        "c" | "h" => Some("c"),
        "c++" | "cpp" | "cc" | "cxx" | "hpp" => Some("cpp"),
        "c#" | "cs" | "csharp" => Some("cs"),
        "go" | "golang" => Some("go"),
        "java" => Some("java"),
        "kotlin" | "kt" => Some("kt"),
        "ruby" | "rb" => Some("rb"),
        "php" => Some("php"),
        "swift" => Some("swift"),
        "lua" => Some("lua"),
        "perl" | "pl" => Some("pl"),
        "r" => Some("r"),
        "yaml" | "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "json" | "jsonc" | "json5" => Some("json"),
        "xml" => Some("xml"),
        "html" | "htm" | "vue" | "svelte" => Some("html"),
        "css" | "scss" | "sass" | "less" => Some("css"),
        "sql" => Some("sql"),
        "markdown" | "md" => Some("md"),
        "makefile" | "make" => Some("Makefile"),
        "dockerfile" | "docker" => Some("Dockerfile"),
        "diff" | "patch" => Some("diff"),
        "ini" | "cfg" | "conf" => Some("ini"),
        "graphql" | "gql" => Some("graphql"),
        "dart" => Some("dart"),
        "scala" => Some("scala"),
        "haskell" | "hs" => Some("hs"),
        "elixir" | "ex" => Some("ex"),
        "clojure" | "clj" => Some("clj"),
        "vim" => Some("vim"),
        "batch" | "bat" | "cmd" => Some("bat"),
        "powershell" | "ps1" | "ps" => Some("ps1"),
        "zig" => Some("zig"),
        "nim" => Some("nim"),
        _ => None,
    }
}

fn plain_code_job(code: &str) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    job.append(
        code,
        0.0,
        TextFormat {
            font_id: FontId::new(CODE_SIZE, FontFamily::Monospace),
            color: CODE_FG,
            ..Default::default()
        },
    );
    job
}

/// Render a fenced/indented code block: dark rounded frame, language label,
/// Copy button with transient "Copied!" feedback, selectable highlighted code
/// in a horizontal scroll area, and a "Show all"/"Show less" toggle for long
/// blocks (> 30 lines shows the first 20 by default).
fn plain_code_block(ui: &mut Ui, code: &str, lang: &str) {
    let code = code.trim_end_matches(|c: char| c == '\n' || c == '\r');
    let lang_label = if lang.is_empty() { "text" } else { lang };
    let code_hash = hash_str(code);
    // Position-derived ids keep duplicate identical code blocks independent
    // (copy feedback, expand state and scroll offset do not leak between them).
    let block_id = ui.auto_id_with(("md-code", code_hash, lang));
    let copy_id = block_id.with("copy");
    let expand_id = block_id.with("expand");
    let scroll_id = block_id.with("scroll");

    let total_lines = code.lines().count();
    let collapsible = total_lines > 30;
    let expanded = collapsible
        && ui
            .ctx()
            .data_mut(|d| d.get_temp::<bool>(expand_id))
            .unwrap_or(false);
    let copied = ui
        .ctx()
        .data_mut(|d| d.get_temp::<Instant>(copy_id))
        .map(|t| t.elapsed() < Duration::from_millis(1500))
        .unwrap_or(false);
    if copied {
        // Re-evaluate once the "Copied!" window has elapsed so the label reverts
        // even if the pointer never moves again.
        ui.ctx().request_repaint_after(Duration::from_millis(1600));
    }

    let frame = Frame::new()
        .fill(CODE_BG)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 8));

    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);

        // Header: language label on the left, Copy button on the right.
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(lang_label)
                    .size(11.0)
                    .monospace()
                    .color(MUTED),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (label, color) = if copied {
                    ("Copied!", SUCCESS)
                } else {
                    ("Copy", TEXT)
                };
                let button =
                    egui::Button::new(RichText::new(label).size(11.0).color(color)).small();
                if ui.add(button).clicked() {
                    // v0.14: write through Wayland and verify, so the label only
                    // claims success when the clipboard really holds the text.
                    match crate::clipboard::copy_text(ui.ctx(), code) {
                        crate::clipboard::CopyOutcome::WaylandVerified
                        | crate::clipboard::CopyOutcome::EguiFallback => {
                            ui.ctx()
                                .data_mut(|d| d.insert_temp(copy_id, Instant::now()));
                        }
                        crate::clipboard::CopyOutcome::Failed => {
                            crate::overlay::toast_global(
                                crate::overlay::t_global("toast_copy_failed"),
                                true,
                            );
                        }
                    }
                    ui.ctx().request_repaint();
                }
            });
        });

        // Body: highlighted, selectable, no-wrap code in a horizontal scroll.
        let visible: String = if collapsible && !expanded {
            let mut preview = String::new();
            for (i, line) in code.lines().take(20).enumerate() {
                if i > 0 {
                    preview.push('\n');
                }
                preview.push_str(line);
            }
            preview
        } else {
            code.to_string()
        };

        if !visible.is_empty() {
            let mut job = match highlight_token(lang) {
                Some(token) => highlight(
                    ui.ctx(),
                    ui.style().as_ref(),
                    &CodeTheme::dark(CODE_SIZE),
                    &visible,
                    token,
                ),
                None => plain_code_job(&visible),
            };
            job.wrap.max_width = f32::INFINITY;
            ScrollArea::horizontal()
                .id_salt(scroll_id)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        Label::new(job)
                            .selectable(true)
                            .wrap_mode(TextWrapMode::Extend),
                    );
                });
        }

        if collapsible {
            ui.add_space(2.0);
            let toggle_label = if expanded { "Show less" } else { "Show all" };
            let toggle =
                egui::Button::new(RichText::new(toggle_label).size(11.0).color(MUTED)).small();
            if ui.add(toggle).clicked() {
                ui.ctx().data_mut(|d| d.insert_temp(expand_id, !expanded));
                ui.ctx().request_repaint();
            }
        }
    });
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    #[test]
    fn inline_jobs_keep_normal_word_wrapping_and_cap_finite_widths() {
        let long = format!("https://contoh.example.com/{}", "x".repeat(200));
        let inlines = vec![Inline::Text(long)];
        // Natural-width pass for table columns keeps long tokens unbroken for sizing.
        let (inf_job, _) = build_inline_job(
            &inlines,
            13.5,
            TEXT,
            Color32::from_rgb(34, 211, 238),
            f32::INFINITY,
            false,
            Align::LEFT,
        );
        assert!(!inf_job.wrap.break_anywhere);
        assert!(inf_job.wrap.max_width.is_infinite());
        // Finite wrap width (paragraph/heading/list/cell): normal word wrapping
        // (break_anywhere stays false; epaint emergency-breaks over-long tokens).
        let (fin_job, _) = build_inline_job(
            &inlines,
            13.5,
            TEXT,
            Color32::from_rgb(34, 211, 238),
            400.0,
            false,
            Align::LEFT,
        );
        assert!(!fin_job.wrap.break_anywhere);
        assert!((fin_job.wrap.max_width - 400.0).abs() < 0.01);
    }
}
