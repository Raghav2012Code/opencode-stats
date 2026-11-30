use std::path::PathBuf;
use std::sync::OnceLock;

use ab_glyph::{Font, FontArc, GlyphId, PxScale, ScaleFont};
use color_eyre::eyre::{Context, Result};
use image::imageops::{FilterType, blur, overlay, resize};
use image::{Rgba, RgbaImage};
use imageproc::drawing::{draw_filled_rect_mut, draw_text_mut};
use imageproc::rect::Rect as ImageRect;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};
use unicode_width::UnicodeWidthStr;

use crate::ui::theme::Theme;
use crate::ui::widgets::common::truncate_label;
use crate::utils::time::TimeRange;

const CARD_OUTER_MARGIN_X: u32 = 34;
const CARD_OUTER_MARGIN_Y: u32 = 30;
const CARD_INSET_X: u32 = 24;
const CARD_INSET_Y: u32 = 22;
const CARD_RADIUS: u32 = 28;
const CARD_BORDER_WIDTH: u32 = 2;
const FONT_SIZE: f32 = 24.0;
const MIN_LINE_GAP: u32 = 0;
const GLYPH_X_OFFSET: i32 = -1;
const GLYPH_Y_OFFSET: i32 = 1;
const SHADOW_PADDING_X: u32 = 52;
const SHADOW_PADDING_Y: u32 = 58;
const SHADOW_BLUR_SIGMA: f32 = 25.0;
const SHADOW_DOWNSCALE: u32 = 4;
const SHADOW_ALPHA: u8 = 72;
const SHADOW_OFFSET_Y: u32 = 14;
const HEATMAP_ALPHAS: [u8; 5] = [96, 175, 205, 230, 255];

static FONT_REGULAR: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/CascadiaCodeNF.ttf"
));

/// The base name everything a run writes shares: `oc-stats-<range>-<timestamp>`. Kept in
/// one place so the share card sorts beside the CSV and JSON exports.
pub fn artifact_prefix(range: TimeRange, timestamp: i64) -> String {
    format!("oc-stats-{}-{timestamp}", range.cli_name())
}

/// The share card file name for a run.
pub fn share_card_file_name(range: TimeRange, timestamp: i64) -> String {
    format!("{}.png", artifact_prefix(range, timestamp))
}

pub fn render_share_card(buffer: &Buffer, theme: &Theme) -> Result<RgbaImage> {
    let fonts = Fonts::load()?;
    let metrics = Metrics::new(&fonts.regular);
    let palette = ExportPalette::from_theme(theme);
    let content_buffer = trimmed_buffer(buffer);

    let terminal_width = u32::from(content_buffer.area.width) * metrics.cell_width;
    let terminal_height = u32::from(content_buffer.area.height) * metrics.cell_height;
    let card_width = terminal_width + CARD_INSET_X * 2;
    let card_height = terminal_height + CARD_INSET_Y * 2;
    let image_width = card_width + CARD_OUTER_MARGIN_X * 2 + SHADOW_PADDING_X * 2;
    let image_height = card_height + CARD_OUTER_MARGIN_Y * 2 + SHADOW_PADDING_Y * 2;

    let mut image = RgbaImage::from_pixel(image_width, image_height, TRANSPARENT);
    let card_x = CARD_OUTER_MARGIN_X + SHADOW_PADDING_X;
    let card_y = CARD_OUTER_MARGIN_Y + SHADOW_PADDING_Y;

    draw_shadow_layers(
        &mut image,
        card_x,
        card_y,
        card_width,
        card_height,
        &palette,
    );
    draw_filled_rounded_rect(
        &mut image,
        card_x,
        card_y,
        card_width,
        card_height,
        CARD_RADIUS,
        palette.card_border,
    );
    draw_filled_rounded_rect(
        &mut image,
        card_x + CARD_BORDER_WIDTH,
        card_y + CARD_BORDER_WIDTH,
        card_width - CARD_BORDER_WIDTH * 2,
        card_height - CARD_BORDER_WIDTH * 2,
        CARD_RADIUS.saturating_sub(CARD_BORDER_WIDTH),
        palette.card_background,
    );

    let terminal_x = card_x + CARD_INSET_X;
    let terminal_y = card_y + CARD_INSET_Y;
    draw_filled_rect_mut(
        &mut image,
        ImageRect::at(terminal_x as i32, terminal_y as i32)
            .of_size(terminal_width, terminal_height),
        palette.default_background,
    );

    draw_buffer_backgrounds(
        &mut image,
        &content_buffer,
        terminal_x,
        terminal_y,
        &metrics,
        &palette,
    );
    draw_buffer_text(
        &mut image,
        &content_buffer,
        terminal_x,
        terminal_y,
        &metrics,
        &palette,
        fonts,
    );

    Ok(image)
}

struct Fonts {
    regular: FontArc,
    fallbacks: Vec<FontArc>,
}

impl Fonts {
    fn load() -> Result<&'static Self> {
        static CACHE: OnceLock<std::result::Result<Fonts, String>> = OnceLock::new();
        CACHE
            .get_or_init(|| Self::load_uncached().map_err(|err| err.to_string()))
            .as_ref()
            .map_err(|msg| color_eyre::eyre::eyre!("{msg}"))
    }

    fn load_uncached() -> Result<Self> {
        let regular =
            FontArc::try_from_slice(FONT_REGULAR).wrap_err("failed to load regular export font")?;
        let fallbacks = load_fallback_fonts_from(&system_fallback_font_paths());
        Ok(Self { regular, fallbacks })
    }

    /// Returns the first font with a renderable glyph for `ch` (`GlyphId(0)` is `.notdef`).
    /// Returns `None` when neither the primary font nor any fallback font covers `ch`, so
    /// callers skip drawing instead of emitting a tofu box.
    fn font_for_char(&self, ch: char) -> Option<&FontArc> {
        if has_renderable_glyph(&self.regular, ch) {
            return Some(&self.regular);
        }
        self.fallbacks
            .iter()
            .find(|font| has_renderable_glyph(font, ch))
    }
}

fn has_renderable_glyph(font: &FontArc, ch: char) -> bool {
    let id = font.glyph_id(ch);
    if id == GlyphId(0) {
        return false;
    }
    ch.is_whitespace() || font.outline_glyph(id.with_scale(FONT_SIZE)).is_some()
}

fn system_fallback_font_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    #[cfg(target_os = "windows")]
    {
        let fonts_dir = std::env::var_os("WINDIR")
            .map(|windir| PathBuf::from(windir).join("Fonts"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Fonts"));
        for file in [
            "msyh.ttc",
            "YuGothM.ttc",
            "malgun.ttf",
            "seguiemj.ttf",
            "seguisym.ttf",
            "segoeui.ttf",
            "simsun.ttc",
        ] {
            paths.push(fonts_dir.join(file));
        }
    }

    #[cfg(target_os = "macos")]
    {
        for path in [
            "/System/Library/Fonts/PingFang.ttc",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
            "/System/Library/Fonts/STHeiti Medium.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
            "/System/Library/Fonts/Apple Symbols.ttf",
            "/System/Library/Fonts/Helvetica.ttc",
        ] {
            paths.push(PathBuf::from(path));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for path in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/truetype/noto/NotoEmoji-Regular.ttf",
            "/usr/share/fonts/noto/NotoEmoji-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
            "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        ] {
            paths.push(PathBuf::from(path));
        }
    }

    paths
}

fn load_fallback_fonts_from(paths: &[PathBuf]) -> Vec<FontArc> {
    paths
        .iter()
        .filter_map(|path| std::fs::read(path).ok())
        .filter_map(|bytes| FontArc::try_from_vec(bytes).ok())
        .collect()
}

struct Metrics {
    scale: PxScale,
    cell_width: u32,
    cell_height: u32,
    glyph_x_offset: i32,
    line_top_padding: i32,
}

impl Metrics {
    fn new(font: &FontArc) -> Self {
        let scale = PxScale::from(FONT_SIZE);
        let scaled = font.as_scaled(scale);
        let line_height = (scaled.ascent() - scaled.descent()).ceil().max(1.0) as u32;
        let line_gap = scaled.line_gap().ceil().max(MIN_LINE_GAP as f32) as u32;
        let cell_height = line_height + line_gap + 4;
        let line_top_padding = ((cell_height - line_height) / 2) as i32 + GLYPH_Y_OFFSET;
        let sample_width = scaled.h_advance(font.glyph_id('0')).round().max(1.0) as u32;
        Self {
            scale,
            cell_width: sample_width,
            cell_height,
            glyph_x_offset: GLYPH_X_OFFSET,
            line_top_padding,
        }
    }
}

struct ExportPalette {
    card_background: Rgba<u8>,
    card_border: Rgba<u8>,
    shadow: Rgba<u8>,
    default_foreground: Rgba<u8>,
    default_background: Rgba<u8>,
    heat_levels: [Rgba<u8>; 5],
}

impl ExportPalette {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            card_background: rgba_from_color(theme.card_background),
            card_border: rgba_from_color(theme.card_border),
            shadow: rgba_from_color(theme.card_shadow),
            default_foreground: rgba_from_color(theme.foreground),
            default_background: rgba_from_color(theme.card_background),
            heat_levels: std::array::from_fn(|level| {
                rgba_from_color(theme.heat_level(level as u8))
            }),
        }
    }
}

fn trimmed_buffer(buffer: &Buffer) -> Buffer {
    if buffer.area.height <= 3 || buffer.area.width <= 2 {
        return buffer.clone();
    }

    // The rule above the content and the hint row below it are the frame, not the
    // content: they go, and the card draws its own border instead. Every row between
    // them is content and stays - the closing sentence of the Overview is one of them.
    // An active `[view]` project badge rides the rule, so preserve it inside the card
    // before discarding row 0.
    let project_badge = extract_project_badge(buffer);
    let trimmed_height = buffer.area.height - 2;
    let trimmed_width = buffer.area.width - 2;
    let mut content = Vec::with_capacity(trimmed_width as usize * trimmed_height as usize);

    for y in 1..buffer.area.height - 1 {
        for x in 1..buffer.area.width - 1 {
            if let Some(cell) = buffer.cell((x, y)) {
                content.push(cell.clone());
            }
        }
    }

    let mut trimmed = Buffer {
        area: ratatui::layout::Rect::new(0, 0, trimmed_width, trimmed_height),
        content,
    };

    if let Some((badge, style)) = project_badge {
        trimmed = place_project_badge(trimmed, &badge, style);
    }

    trimmed
}

fn extract_project_badge(buffer: &Buffer) -> Option<(String, ratatui::style::Style)> {
    let mut row_text = String::new();
    let mut cell_starts = Vec::new();
    let mut skip = 0usize;

    for x in 0..buffer.area.width {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let Some(cell) = buffer.cell((x, 0)) else {
            continue;
        };
        let symbol = cell.symbol();
        cell_starts.push((row_text.len(), x));
        row_text.push_str(symbol);
        skip = UnicodeWidthStr::width(symbol).saturating_sub(1);
    }

    let start_byte = row_text.find("project: ")?;
    let after = &row_text[start_byte..];
    let badge = if let Some(end_byte) = after.find("  Loaded ") {
        after[..end_byte].trim_end()
    } else {
        after.trim_end()
    };
    if badge.len() <= "project: ".len() {
        return None;
    }

    let start_x = cell_starts
        .iter()
        .find_map(|&(byte_idx, x)| (byte_idx == start_byte).then_some(x))
        .unwrap_or(0);
    let style = buffer
        .cell((start_x, 0))
        .map(|cell| cell.style())
        .unwrap_or_default();
    Some((badge.to_string(), style))
}

fn place_project_badge(mut buffer: Buffer, badge: &str, style: ratatui::style::Style) -> Buffer {
    let fitted = truncate_label(badge, usize::from(buffer.area.width));
    let badge_width = UnicodeWidthStr::width(fitted.as_str());

    if buffer.area.height >= 2 && row_is_blank(&buffer, 1) {
        buffer.set_string(0, 1, &fitted, style);
        return buffer;
    }

    if buffer.area.height >= 1 && trailing_blank_columns(&buffer, 0) >= badge_width + 2 {
        let x = buffer.area.width.saturating_sub(badge_width as u16);
        buffer.set_string(x, 0, &fitted, style);
        return buffer;
    }

    // Fallback for compact synthetic buffers with no blank spacer row: prepend a row
    // instead of overwriting content.
    let width = buffer.area.width;
    let height = buffer.area.height + 1;
    let mut expanded = Buffer::empty(ratatui::layout::Rect::new(0, 0, width, height));
    expanded.set_string(0, 0, &fitted, style);
    for y in 0..buffer.area.height {
        for x in 0..width {
            if let (Some(src), Some(dst)) = (buffer.cell((x, y)), expanded.cell_mut((x, y + 1))) {
                *dst = src.clone();
            }
        }
    }
    expanded
}

fn row_is_blank(buffer: &Buffer, y: u16) -> bool {
    (0..buffer.area.width).all(|x| {
        buffer
            .cell((x, y))
            .is_none_or(|cell| cell.symbol().trim().is_empty())
    })
}

fn trailing_blank_columns(buffer: &Buffer, y: u16) -> usize {
    let mut blanks = 0usize;
    for x in (0..buffer.area.width).rev() {
        let is_blank = buffer
            .cell((x, y))
            .is_none_or(|cell| cell.symbol().trim().is_empty());
        if !is_blank {
            break;
        }
        blanks += 1;
    }
    blanks
}

fn draw_shadow_layers(
    image: &mut RgbaImage,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    palette: &ExportPalette,
) {
    let small_w = image.width().div_ceil(SHADOW_DOWNSCALE).max(1);
    let small_h = image.height().div_ceil(SHADOW_DOWNSCALE).max(1);
    let mut shadow = RgbaImage::from_pixel(small_w, small_h, TRANSPARENT);
    draw_filled_rounded_rect(
        &mut shadow,
        x / SHADOW_DOWNSCALE,
        (y + SHADOW_OFFSET_Y) / SHADOW_DOWNSCALE,
        (width / SHADOW_DOWNSCALE).max(1),
        (height / SHADOW_DOWNSCALE).max(1),
        CARD_RADIUS / SHADOW_DOWNSCALE,
        with_alpha(palette.shadow, SHADOW_ALPHA),
    );

    let blurred_small = blur(&shadow, SHADOW_BLUR_SIGMA / SHADOW_DOWNSCALE as f32);
    let blurred = resize(
        &blurred_small,
        image.width(),
        image.height(),
        FilterType::Triangle,
    );
    overlay(image, &blurred, 0, 0);
}

fn draw_buffer_backgrounds(
    image: &mut RgbaImage,
    buffer: &Buffer,
    origin_x: u32,
    origin_y: u32,
    metrics: &Metrics,
    palette: &ExportPalette,
) {
    for y in 0..buffer.area.height {
        for x in 0..buffer.area.width {
            let Some(cell) = buffer.cell((x, y)) else {
                continue;
            };
            let bg = color_to_rgba(cell.bg, palette.default_background);
            if bg == palette.default_background {
                continue;
            }

            let px = origin_x + u32::from(x) * metrics.cell_width;
            let py = origin_y + u32::from(y) * metrics.cell_height;
            draw_filled_rect_mut(
                image,
                ImageRect::at(px as i32, py as i32)
                    .of_size(metrics.cell_width, metrics.cell_height),
                bg,
            );
        }
    }
}

fn draw_buffer_text(
    image: &mut RgbaImage,
    buffer: &Buffer,
    origin_x: u32,
    origin_y: u32,
    metrics: &Metrics,
    palette: &ExportPalette,
    fonts: &Fonts,
) {
    let has_partial_quadrants = buffer_has_partial_quadrants(buffer);

    for y in 0..buffer.area.height {
        let mut skip = 0usize;
        for x in 0..buffer.area.width {
            if skip > 0 {
                skip -= 1;
                continue;
            }

            let Some(cell) = buffer.cell((x, y)) else {
                continue;
            };
            let symbol = cell.symbol();
            if symbol.trim().is_empty() {
                continue;
            }

            let cell_span = UnicodeWidthStr::width(symbol).max(1) as u32;
            let fg = color_to_rgba(cell.fg, palette.default_foreground);
            let px = origin_x + u32::from(x) * metrics.cell_width;
            let py = origin_y + u32::from(y) * metrics.cell_height;

            if let Some(level) =
                heatmap_cell_level(buffer, x, y, symbol, fg, palette, has_partial_quadrants)
            {
                draw_heatmap_cell(image, px, py, metrics, fg, level);
                skip = cell_span.saturating_sub(1) as usize;
                continue;
            }

            if let Some(pattern) = quadrant_pattern(symbol) {
                draw_quadrant_cell(image, px, py, metrics, fg, pattern);
                skip = cell_span.saturating_sub(1) as usize;
                continue;
            }

            draw_symbol(
                image,
                px,
                py,
                cell_span,
                metrics,
                fg,
                cell.modifier.contains(Modifier::BOLD),
                fonts,
                symbol,
            );

            skip = cell_span.saturating_sub(1) as usize;
        }
    }
}

fn draw_symbol(
    image: &mut RgbaImage,
    px: u32,
    py: u32,
    cell_span: u32,
    metrics: &Metrics,
    fg: Rgba<u8>,
    bold: bool,
    fonts: &Fonts,
    symbol: &str,
) {
    let draw_x = px as i32 + metrics.glyph_x_offset;
    let draw_y = py as i32 + metrics.line_top_padding;

    if symbol
        .chars()
        .all(|ch| has_renderable_glyph(&fonts.regular, ch))
    {
        draw_text_mut(
            image,
            fg,
            draw_x,
            draw_y,
            metrics.scale,
            &fonts.regular,
            symbol,
        );
        if bold {
            draw_text_mut(
                image,
                fg,
                draw_x + 1,
                draw_y,
                metrics.scale,
                &fonts.regular,
                symbol,
            );
        }
        return;
    }

    let mut cursor_x = draw_x;
    let max_width = (cell_span * metrics.cell_width) as f32;
    let regular_ascent = fonts.regular.as_scaled(metrics.scale).ascent();

    for ch in symbol.chars() {
        let Some(font) = fonts.font_for_char(ch) else {
            continue;
        };

        let is_primary = std::ptr::eq(font, &fonts.regular);
        let (scale, char_y) = if is_primary {
            (metrics.scale, draw_y)
        } else {
            let scaled = font.as_scaled(metrics.scale);
            let advance = scaled.h_advance(font.glyph_id(ch)).max(1.0);
            let fit = if advance > max_width {
                max_width / advance
            } else {
                1.0
            };
            let adjusted_scale = PxScale::from(FONT_SIZE * fit);
            let fallback_ascent = font.as_scaled(adjusted_scale).ascent();
            let baseline_shift = (regular_ascent - fallback_ascent).round() as i32;
            (adjusted_scale, draw_y + baseline_shift)
        };

        let mut utf8 = [0u8; 4];
        let text = ch.encode_utf8(&mut utf8);
        draw_text_mut(image, fg, cursor_x, char_y, scale, font, text);
        if bold {
            draw_text_mut(image, fg, cursor_x + 1, char_y, scale, font, text);
        }
        cursor_x += font.as_scaled(scale).h_advance(font.glyph_id(ch)).round() as i32;
    }
}

fn buffer_has_partial_quadrants(buffer: &Buffer) -> bool {
    buffer
        .content()
        .iter()
        .any(|cell| matches!(quadrant_pattern(cell.symbol()), Some(1..=14)))
}

fn is_shade_char(symbol: &str) -> bool {
    matches!(symbol, "░" | "▒" | "▓")
}

fn is_adjacent_to_shade(buffer: &Buffer, x: u16, y: u16) -> bool {
    let min_x = x.saturating_sub(1);
    let max_x = (x + 1).min(buffer.area.width.saturating_sub(1));
    let min_y = y.saturating_sub(1);
    let max_y = (y + 1).min(buffer.area.height.saturating_sub(1));

    for ny in min_y..=max_y {
        for nx in min_x..=max_x {
            if nx == x && ny == y {
                continue;
            }
            if let Some(neighbor) = buffer.cell((nx, ny))
                && is_shade_char(neighbor.symbol())
            {
                return true;
            }
        }
    }
    false
}

/// Identifies heatmap grid and legend cells so all five intensity levels (`·`, `░`, `▒`,
/// `▓`, `█`) share uniform swatch geometry, while leaving middle-dot text separators and
/// line-chart quadrant blocks on their text/quadrant paths.
fn heatmap_cell_level(
    buffer: &Buffer,
    x: u16,
    y: u16,
    symbol: &str,
    fg: Rgba<u8>,
    palette: &ExportPalette,
    has_partial_quadrants: bool,
) -> Option<u8> {
    match symbol {
        "·" if fg == palette.heat_levels[0] || is_adjacent_to_shade(buffer, x, y) => Some(0),
        "░" => Some(1),
        "▒" => Some(2),
        "▓" => Some(3),
        "█" if !has_partial_quadrants
            && (fg == palette.heat_levels[4] || is_adjacent_to_shade(buffer, x, y)) =>
        {
            Some(4)
        }
        _ => None,
    }
}

fn draw_heatmap_cell(
    image: &mut RgbaImage,
    x: u32,
    y: u32,
    metrics: &Metrics,
    color: Rgba<u8>,
    level: u8,
) {
    let inset_x = if metrics.cell_width > 2 {
        (metrics.cell_width / 10).max(1)
    } else {
        0
    };
    let inset_y = if metrics.cell_height > 4 {
        (metrics.cell_height / 10).max(1)
    } else {
        0
    };
    let width = metrics.cell_width.saturating_sub(inset_x * 2).max(1);
    let height = metrics.cell_height.saturating_sub(inset_y * 2).max(1);
    let radius = (width / 4).min(3);
    let alpha = HEATMAP_ALPHAS[usize::from(level).min(HEATMAP_ALPHAS.len() - 1)];

    draw_filled_rounded_rect(
        image,
        x + inset_x,
        y + inset_y,
        width,
        height,
        radius,
        with_alpha(color, alpha),
    );
}

/// The four quadrants a quadrant glyph fills, row-major: top-left, top-right,
/// bottom-left, bottom-right. The chart draws its line with quadrants, so filling these
/// here keeps strokes solid across cell boundaries instead of showing the font's own spacing.
fn quadrant_pattern(symbol: &str) -> Option<u8> {
    let mut chars = symbol.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }

    ratatui::symbols::pixel::QUADRANTS
        .iter()
        .position(|&quadrant| quadrant == ch)
        .map(|index| index as u8)
}

fn draw_quadrant_cell(
    image: &mut RgbaImage,
    x: u32,
    y: u32,
    metrics: &Metrics,
    color: Rgba<u8>,
    pattern: u8,
) {
    let left = metrics.cell_width / 2;
    let top = metrics.cell_height / 2;
    for row in 0..2u32 {
        for column in 0..2u32 {
            if pattern & (1 << (column + row * 2)) == 0 {
                continue;
            }

            draw_filled_rect_mut(
                image,
                ImageRect::at((x + column * left) as i32, (y + row * top) as i32).of_size(
                    if column == 0 {
                        left
                    } else {
                        metrics.cell_width - left
                    },
                    if row == 0 {
                        top
                    } else {
                        metrics.cell_height - top
                    },
                ),
                color,
            );
        }
    }
}

fn draw_filled_rounded_rect(
    image: &mut RgbaImage,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    radius: u32,
    color: Rgba<u8>,
) {
    if width == 0 || height == 0 {
        return;
    }

    let shape = rounded_rect_image(width, height, radius, color);
    overlay(image, &shape, x as i64, y as i64);
}

fn rounded_rect_image(width: u32, height: u32, radius: u32, color: Rgba<u8>) -> RgbaImage {
    let mut pixmap = Pixmap::new(width, height).expect("rounded rect size must be non-zero");
    let radius = radius.min(width / 2).min(height / 2);

    let mut paint = Paint::default();
    paint.set_color_rgba8(color[0], color[1], color[2], color[3]);

    let path = if radius == 0 {
        PathBuilder::from_rect(
            Rect::from_xywh(0.0, 0.0, width as f32, height as f32)
                .expect("rounded rect bounds must be valid"),
        )
    } else {
        rounded_rect_path(width, height, radius)
    };

    pixmap.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::identity(),
        None,
    );
    pixmap_to_rgba_image(pixmap)
}

fn rounded_rect_path(width: u32, height: u32, radius: u32) -> tiny_skia::Path {
    let w = width as f32;
    let h = height as f32;
    let r = radius as f32;
    let k = 0.552_284_8 * r;

    let mut builder = PathBuilder::new();
    builder.move_to(r, 0.0);
    builder.line_to(w - r, 0.0);
    builder.cubic_to(w - r + k, 0.0, w, r - k, w, r);
    builder.line_to(w, h - r);
    builder.cubic_to(w, h - r + k, w - r + k, h, w - r, h);
    builder.line_to(r, h);
    builder.cubic_to(r - k, h, 0.0, h - r + k, 0.0, h - r);
    builder.line_to(0.0, r);
    builder.cubic_to(0.0, r - k, r - k, 0.0, r, 0.0);
    builder.close();
    builder.finish().expect("rounded rect path must be valid")
}

fn pixmap_to_rgba_image(pixmap: Pixmap) -> RgbaImage {
    let mut data = Vec::with_capacity((pixmap.width() * pixmap.height() * 4) as usize);
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        data.extend_from_slice(&[color.red(), color.green(), color.blue(), color.alpha()]);
    }

    RgbaImage::from_raw(pixmap.width(), pixmap.height(), data)
        .expect("pixmap size must match raw buffer")
}

fn color_to_rgba(color: Color, default: Rgba<u8>) -> Rgba<u8> {
    match color {
        Color::Reset => default,
        Color::Black => Rgba([0, 0, 0, 255]),
        Color::Red => Rgba([205, 49, 49, 255]),
        Color::Green => Rgba([13, 188, 121, 255]),
        Color::Yellow => Rgba([229, 229, 16, 255]),
        Color::Blue => Rgba([36, 114, 200, 255]),
        Color::Magenta => Rgba([188, 63, 188, 255]),
        Color::Cyan => Rgba([17, 168, 205, 255]),
        Color::Gray => Rgba([204, 204, 204, 255]),
        Color::DarkGray => Rgba([118, 118, 118, 255]),
        Color::LightRed => Rgba([241, 76, 76, 255]),
        Color::LightGreen => Rgba([35, 209, 139, 255]),
        Color::LightYellow => Rgba([245, 245, 67, 255]),
        Color::LightBlue => Rgba([59, 142, 234, 255]),
        Color::LightMagenta => Rgba([214, 112, 214, 255]),
        Color::LightCyan => Rgba([41, 184, 219, 255]),
        Color::White => Rgba([255, 255, 255, 255]),
        Color::Rgb(r, g, b) => Rgba([r, g, b, 255]),
        Color::Indexed(index) => xterm_index_to_rgba(index),
    }
}

const TRANSPARENT: Rgba<u8> = Rgba([0, 0, 0, 0]);

fn rgba_from_color(color: Color) -> Rgba<u8> {
    color_to_rgba(color, Rgba([0, 0, 0, 255]))
}

fn with_alpha(color: Rgba<u8>, alpha: u8) -> Rgba<u8> {
    Rgba([color[0], color[1], color[2], alpha])
}

fn xterm_index_to_rgba(index: u8) -> Rgba<u8> {
    const ANSI: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 49, 49],
        [13, 188, 121],
        [229, 229, 16],
        [36, 114, 200],
        [188, 63, 188],
        [17, 168, 205],
        [229, 229, 229],
        [102, 102, 102],
        [241, 76, 76],
        [35, 209, 139],
        [245, 245, 67],
        [59, 142, 234],
        [214, 112, 214],
        [41, 184, 219],
        [255, 255, 255],
    ];

    if index < 16 {
        let [r, g, b] = ANSI[index as usize];
        return Rgba([r, g, b, 255]);
    }

    if index >= 232 {
        let gray = 8 + (index - 232) * 10;
        return Rgba([gray, gray, gray, 255]);
    }

    let palette_index = index - 16;
    let r = palette_index / 36;
    let g = (palette_index % 36) / 6;
    let b = palette_index % 6;
    let component = |value: u8| if value == 0 { 0 } else { value * 40 + 55 };
    Rgba([component(r), component(g), component(b), 255])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trim_drops_the_frame_and_keeps_every_content_row() {
        // The rule above the content and the hint row below it are the frame: they go.
        // The last line of the content is not a frame row, so it stays.
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 6, 5));
        for y in 0..5 {
            buffer.set_string(1, y, format!("row{y}"), ratatui::style::Style::default());
        }

        let trimmed = trimmed_buffer(&buffer);

        assert_eq!(trimmed.area.height, 3);
        assert_eq!(trimmed.area.width, 4);
        let text: String = trimmed.content().iter().map(|cell| cell.symbol()).collect();
        assert!(
            !text.contains("row0"),
            "the rule above the content goes: {text:?}"
        );
        assert!(text.contains("row1"), "{text:?}");
        assert!(
            text.contains("row3"),
            "the last content row stays: {text:?}"
        );
        assert!(
            !text.contains("row4"),
            "the hint row below it goes: {text:?}"
        );
    }

    #[test]
    fn quadrant_glyphs_fill_exact_cells_so_the_line_joins() {
        assert_eq!(quadrant_pattern("█"), Some(0b1111));
        assert_eq!(quadrant_pattern("▀"), Some(0b0011));
        assert_eq!(quadrant_pattern("▄"), Some(0b1100));
        assert_eq!(quadrant_pattern("▚"), Some(0b1001));
        assert!(quadrant_pattern("░").is_none());
        assert!(quadrant_pattern("▀▀").is_none());

        let metrics = Metrics {
            scale: PxScale::from(1.0),
            cell_width: 6,
            cell_height: 8,
            glyph_x_offset: 0,
            line_top_padding: 0,
        };
        let color = Rgba([255, 255, 255, 255]);
        let mut image = RgbaImage::new(metrics.cell_width, metrics.cell_height);

        draw_quadrant_cell(&mut image, 0, 0, &metrics, color, 0b0011);
        draw_quadrant_cell(&mut image, 0, 0, &metrics, color, 0b1100);

        assert!(
            image.pixels().all(|pixel| pixel[3] == 255),
            "top and bottom halves cover the cell with no seam"
        );

        let mut top_only = RgbaImage::new(metrics.cell_width, metrics.cell_height);
        draw_quadrant_cell(&mut top_only, 0, 0, &metrics, color, 0b0011);
        assert!(top_only.get_pixel(0, metrics.cell_height / 2 - 1)[3] == 255);
        assert!(top_only.get_pixel(0, metrics.cell_height / 2)[3] == 0);
    }

    #[test]
    fn all_five_heatmap_levels_share_uniform_cell_geometry_and_match_legend() {
        use ratatui::style::Style;

        let theme = Theme::builtin_dark();
        let palette = ExportPalette::from_theme(&theme);
        let fonts = Fonts::load().unwrap();
        let metrics = Metrics::new(&fonts.regular);

        let glyphs = ['·', '░', '▒', '▓', '█'];
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 22, 6));
        for (level, ch) in glyphs.iter().enumerate() {
            buffer.set_string(
                2 + level as u16,
                2,
                ch.to_string(),
                Style::default().fg(theme.heat_level(level as u8)),
            );
        }
        buffer.set_string(1, 3, "Less ", theme.muted_style());
        for (level, ch) in glyphs.iter().enumerate() {
            buffer.set_string(
                6 + (level as u16) * 2,
                3,
                ch.to_string(),
                Style::default().fg(theme.heat_level(level as u8)),
            );
        }
        buffer.set_string(15, 3, " More", theme.muted_style());

        let image = render_share_card(&buffer, &theme).unwrap();
        let terminal_x = CARD_OUTER_MARGIN_X + SHADOW_PADDING_X + CARD_INSET_X;
        let terminal_y = CARD_OUTER_MARGIN_Y + SHADOW_PADDING_Y + CARD_INSET_Y;

        let cell_shape = |tx: u32, ty: u32| {
            let ox = terminal_x + tx * metrics.cell_width;
            let oy = terminal_y + ty * metrics.cell_height;
            let mut min_x = metrics.cell_width;
            let mut min_y = metrics.cell_height;
            let mut max_x = 0u32;
            let mut max_y = 0u32;
            let mut count = 0usize;
            for dy in 0..metrics.cell_height {
                for dx in 0..metrics.cell_width {
                    if *image.get_pixel(ox + dx, oy + dy) != palette.default_background {
                        min_x = min_x.min(dx);
                        min_y = min_y.min(dy);
                        max_x = max_x.max(dx);
                        max_y = max_y.max(dy);
                        count += 1;
                    }
                }
            }
            (min_x, min_y, max_x, max_y, count)
        };

        let expected_shape = cell_shape(1, 1);
        assert!(expected_shape.4 > 0, "level 0 tile must be visible");

        let mut center_colors = Vec::new();
        for level in 0..5u32 {
            let grid_x = 1 + level;
            let legend_x = 5 + level * 2;
            assert_eq!(
                cell_shape(grid_x, 1),
                expected_shape,
                "heatmap level {level} must share identical tile geometry"
            );
            assert_eq!(
                cell_shape(legend_x, 2),
                expected_shape,
                "legend swatch {level} must share identical tile geometry"
            );

            let gx = terminal_x + grid_x * metrics.cell_width;
            let gy = terminal_y + metrics.cell_height;
            let lx = terminal_x + legend_x * metrics.cell_width;
            let ly = terminal_y + 2 * metrics.cell_height;
            for dy in 0..metrics.cell_height {
                for dx in 0..metrics.cell_width {
                    assert_eq!(
                        image.get_pixel(gx + dx, gy + dy),
                        image.get_pixel(lx + dx, ly + dy),
                        "legend swatch {level} must match grid cell {level}"
                    );
                }
            }

            center_colors
                .push(*image.get_pixel(gx + metrics.cell_width / 2, gy + metrics.cell_height / 2));
        }

        for i in 0..center_colors.len() {
            for j in (i + 1)..center_colors.len() {
                assert_ne!(
                    center_colors[i], center_colors[j],
                    "levels {i} and {j} must render distinct intensities"
                );
            }
        }

        // Middle-dot text separators and line-chart blocks must stay off the heatmap path.
        let mut plain_buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 12, 1));
        plain_buf.set_string(0, 0, "1 · streak 1", Style::default().fg(theme.foreground));
        assert!(
            heatmap_cell_level(
                &plain_buf,
                2,
                0,
                "·",
                palette.default_foreground,
                &palette,
                false,
            )
            .is_none()
        );
        assert!(
            heatmap_cell_level(
                &plain_buf,
                0,
                0,
                "█",
                palette.heat_levels[4],
                &palette,
                true
            )
            .is_none()
        );
    }

    #[derive(Debug)]
    struct MissingCharFont {
        inner: FontArc,
        blocked: char,
    }

    impl Font for MissingCharFont {
        fn units_per_em(&self) -> Option<f32> {
            self.inner.units_per_em()
        }

        fn ascent_unscaled(&self) -> f32 {
            self.inner.ascent_unscaled()
        }

        fn descent_unscaled(&self) -> f32 {
            self.inner.descent_unscaled()
        }

        fn line_gap_unscaled(&self) -> f32 {
            self.inner.line_gap_unscaled()
        }

        fn glyph_id(&self, c: char) -> GlyphId {
            if c == self.blocked {
                GlyphId(0)
            } else {
                self.inner.glyph_id(c)
            }
        }

        fn h_advance_unscaled(&self, id: GlyphId) -> f32 {
            self.inner.h_advance_unscaled(id)
        }

        fn h_side_bearing_unscaled(&self, id: GlyphId) -> f32 {
            self.inner.h_side_bearing_unscaled(id)
        }

        fn v_advance_unscaled(&self, id: GlyphId) -> f32 {
            self.inner.v_advance_unscaled(id)
        }

        fn v_side_bearing_unscaled(&self, id: GlyphId) -> f32 {
            self.inner.v_side_bearing_unscaled(id)
        }

        fn kern_unscaled(&self, first: GlyphId, second: GlyphId) -> f32 {
            self.inner.kern_unscaled(first, second)
        }

        fn outline(&self, id: GlyphId) -> Option<ab_glyph::Outline> {
            self.inner.outline(id)
        }

        fn glyph_count(&self) -> usize {
            self.inner.glyph_count()
        }

        fn codepoint_ids(&self) -> ab_glyph::CodepointIdIter<'_> {
            self.inner.codepoint_ids()
        }

        fn glyph_raster_image2(
            &self,
            id: GlyphId,
            pixel_size: u16,
        ) -> Option<ab_glyph::v2::GlyphImage<'_>> {
            self.inner.glyph_raster_image2(id, pixel_size)
        }
    }

    #[test]
    fn fonts_are_cached_and_fallback_selection_handles_missing_and_non_ascii_glyphs() {
        let first = Fonts::load().unwrap();
        let second = Fonts::load().unwrap();
        assert!(
            std::ptr::eq(first, second),
            "Fonts::load must reuse cached FontArc instances"
        );

        let regular = FontArc::try_from_slice(FONT_REGULAR).unwrap();
        let test_fonts = Fonts {
            regular: FontArc::new(MissingCharFont {
                inner: regular.clone(),
                blocked: 'A',
            }),
            fallbacks: vec![regular],
        };

        let selected_a = test_fonts
            .font_for_char('A')
            .expect("fallback supplies missing glyph");
        assert!(!std::ptr::eq(selected_a, &test_fonts.regular));

        let selected_b = test_fonts
            .font_for_char('B')
            .expect("primary supplies present glyph");
        assert!(std::ptr::eq(selected_b, &test_fonts.regular));

        assert!(
            test_fonts.font_for_char('\u{10FFFD}').is_none(),
            "uncovered codepoints return None instead of drawing .notdef"
        );

        // Uncovered non-ASCII codepoints never emit `.notdef` tofu boxes on the PNG.
        let theme = Theme::builtin_dark();
        let palette = ExportPalette::from_theme(&theme);
        let metrics = Metrics::new(&first.regular);
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 6, 4));
        buffer.set_string(1, 1, "\u{10FFFD}", ratatui::style::Style::default());
        let image = render_share_card(&buffer, &theme).unwrap();
        let terminal_x = CARD_OUTER_MARGIN_X + SHADOW_PADDING_X + CARD_INSET_X;
        let terminal_y = CARD_OUTER_MARGIN_Y + SHADOW_PADDING_Y + CARD_INSET_Y;
        for dy in 0..metrics.cell_height {
            for dx in 0..metrics.cell_width {
                assert_eq!(
                    *image.get_pixel(terminal_x + dx, terminal_y + dy),
                    palette.default_background,
                    "uncovered character must not render a tofu box"
                );
            }
        }

        if let Some(cjk_font) = first.font_for_char('中') {
            assert!(!std::ptr::eq(cjk_font, &first.regular));
            let mut cjk_buf = Buffer::empty(ratatui::layout::Rect::new(0, 0, 6, 4));
            cjk_buf.set_string(1, 1, "中", ratatui::style::Style::default());
            let cjk_image = render_share_card(&cjk_buf, &theme).unwrap();
            let has_ink = (0..metrics.cell_height).any(|dy| {
                (0..metrics.cell_width * 2).any(|dx| {
                    *cjk_image.get_pixel(terminal_x + dx, terminal_y + dy)
                        != palette.default_background
                })
            });
            assert!(has_ink, "CJK fallback font must render visible ink");
        }
    }

    #[test]
    fn trimmed_buffer_preserves_active_project_filter() {
        let mut buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 70, 5));
        buffer.set_string(
            0,
            0,
            "─────────────────────────────────  project: demo  Loaded 12:34:56",
            ratatui::style::Style::default(),
        );
        buffer.set_string(
            1,
            1,
            " Overview   Models   Providers   Sessions",
            ratatui::style::Style::default(),
        );
        buffer.set_string(1, 3, "Total tokens: 42", ratatui::style::Style::default());
        buffer.set_string(1, 4, "tab pages · q quit", ratatui::style::Style::default());

        let trimmed = trimmed_buffer(&buffer);
        assert_eq!(trimmed.area.height, 3);
        let text: String = trimmed.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("project: demo"), "{text:?}");
        assert!(text.contains("Overview"), "{text:?}");
        assert!(text.contains("Total tokens: 42"), "{text:?}");
        assert!(!text.contains("Loaded 12:34:56"), "{text:?}");
        assert!(!text.contains("tab pages"), "{text:?}");

        let mut wide_buffer = Buffer::empty(ratatui::layout::Rect::new(0, 0, 70, 5));
        wide_buffer.set_string(
            0,
            0,
            "─────────────────────────────────  project: 项目  Loaded 12:34:56",
            ratatui::style::Style::default(),
        );
        wide_buffer.set_string(1, 1, " Overview", ratatui::style::Style::default());
        wide_buffer.set_string(1, 3, "Total tokens: 42", ratatui::style::Style::default());
        let wide_trimmed = trimmed_buffer(&wide_buffer);
        let wide_text: String = wide_trimmed
            .content()
            .iter()
            .filter_map(|cell| (!cell.symbol().is_empty()).then_some(cell.symbol()))
            .collect();
        assert!(wide_text.contains("project:"), "{wide_text:?}");
        assert!(wide_text.contains('项'), "{wide_text:?}");
        assert!(wide_text.contains('目'), "{wide_text:?}");
        assert_eq!(
            wide_trimmed.cell((9, 1)).map(|c| c.symbol()),
            Some("项"),
            "wide characters must not be padded with extra spaces"
        );
        assert_eq!(
            wide_trimmed.cell((11, 1)).map(|c| c.symbol()),
            Some("目"),
            "wide characters must stay adjacent"
        );

        // Even without a blank spacer row, the project badge is kept instead of dropped.
        let mut compact = Buffer::empty(ratatui::layout::Rect::new(0, 0, 40, 5));
        compact.set_string(
            0,
            0,
            "────────  project: demo  Loaded 12:34:56",
            ratatui::style::Style::default(),
        );
        compact.set_string(1, 1, "Overview", ratatui::style::Style::default());
        compact.set_string(1, 2, "row2", ratatui::style::Style::default());
        compact.set_string(1, 3, "row3", ratatui::style::Style::default());
        let compact_trimmed = trimmed_buffer(&compact);
        let compact_text: String = compact_trimmed
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(compact_text.contains("project: demo"), "{compact_text:?}");
        assert!(compact_text.contains("row2"), "{compact_text:?}");
    }
}
