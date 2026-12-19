//! The [`EditorElement`]: lays out and paints only the visible view lines.

use std::hash::Hash;
use std::ops::Range;

use gpui::{
    App, AvailableSpace, BorderStyle, Bounds, ContentMask, Corners, CursorStyle as MouseCursor,
    DispatchPhase, Edges, Element, ElementId, ElementInputHandler, Entity, Font, FontStyle,
    FontWeight, GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement,
    LayoutId, MouseDownEvent, MouseMoveEvent, ParentElement as _, PathBuilder, Pixels, ShapedLine,
    SharedString, Style, Styled as _, TextAlign, TextRun, UnderlineStyle, Window, fill, font,
    point, px, quad, relative, size,
};
use text::{PointUtf16, Rope};

use crate::cursor::Selection;
use crate::decorations::{DecorationId, InjectedText};
use crate::editor::CodeEditor;
use crate::options::{
    CursorStyle, EditorOptions, LineNumbers, RenderLineHighlight, ShowFoldingControls,
};
use crate::theme::{EditorColors, Theme, TokenStyle};
use crate::view::view_lines::{ViewLine, ViewLines, WrapSettings, utf16_to_byte};
use crate::widgets::{ContentWidgetPreference, OverlayPosition};

/// Minimum scrollbar slider length.
const MIN_SLIDER: f32 = 20.;
/// Monaco's `.scroll-decoration` height and shadow size.
const SCROLL_SHADOW_HEIGHT: f32 = 6.;
/// Monaco `.mtkcontrol` (`viewLines.css`): `rgb(255, 255, 255)` text.
pub(crate) const CONTROL_CHARACTER_FOREGROUND: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 1.,
    a: 1.,
};
/// Monaco `.mtkcontrol` background, `rgb(150, 0, 0)`.
pub(crate) const CONTROL_CHARACTER_BACKGROUND: Hsla = Hsla {
    h: 0.,
    s: 1.,
    l: 150. / 255. / 2.,
    a: 1.,
};

/// One shaped view line: a (possibly wrapped) segment of a model row.
#[derive(Clone)]
pub(crate) struct LineLayout {
    pub view_line: u32,
    pub row: u32,
    /// UTF-16 columns of the model row on this view line.
    pub columns: Range<u32>,
    pub is_last_segment: bool,
    /// Columns past `columns.end` that aren't drawn (Monaco
    /// `stopRenderingLineAfter`); they map to its end.
    pub overflow: u32,
    /// Visible column width of the line's content, including the
    /// continuation indent; tabs count to the next tab stop and wide
    /// characters as two columns. Used for block selection geometry.
    pub visible_columns: u32,
    /// Boundaries where a character's visible width differs from its UTF-16
    /// width, as `(visible_column, view_column)` pairs; empty when the two
    /// columns coincide for every character. See
    /// [`LineLayout::x_for_visible_column`].
    visible_breaks: Vec<(u32, u32)>,
    /// X of the first column (continuation indent).
    pub indent_x: Pixels,
    pub shaped: ChunkedLine,
    /// Byte index into the shaped text for each column in `columns`,
    /// inclusive of the end.
    pub display_index: Vec<usize>,
    /// Display byte ranges of control characters, drawn in Monaco's
    /// `mtkcontrol` style.
    pub controls: Vec<Range<usize>>,
    /// Injected (decoration before/after) text.
    pub injected: Vec<InjectedLayout>,
    /// The smallest view column (the continuation indent).
    pub view_start: u32,
    /// Byte index into the shaped text for each view column from
    /// `view_start` (Monaco's view columns, injected text included),
    /// inclusive of the end; empty when the line shows no injected text,
    /// where it's `display_index` (see [`LineLayout::view_index`]).
    pub view_index: Vec<usize>,
}

/// Injected text on a laid out line.
#[derive(Clone)]
pub(crate) struct InjectedLayout {
    /// Its host data (Monaco `attachedData`).
    pub attached_data: Option<crate::decorations::AttachedData>,
    /// Display byte range (of the part shown, when it wraps).
    pub range: Range<usize>,
    pub background: Option<Hsla>,
    pub swatch: Option<Hsla>,
    /// Its box (an inlay hint's spacers, padding and corners).
    pub text_box: Option<crate::decorations::InjectedTextBox>,
    /// The decoration it comes from, if any (Monaco's mouse target
    /// `injectedText`).
    pub decoration: Option<DecorationId>,
    /// Monaco's `mtkoverflow` "Show more" chip, styled as a button.
    pub chip: bool,
}

/// Monaco `.mtkoverflow`'s box: `padding: 4px` inside a 1px border (which
/// takes its room even when `contrastBorder` leaves it uncolored), and a
/// 2px radius.
const OVERFLOW_CHIP_BOX: crate::decorations::InjectedTextBox =
    crate::decorations::InjectedTextBox {
        margin: (px(0.), px(0.)),
        padding: (px(5.), px(5.)),
        padding_y: px(5.),
        corner_radius: (px(2.), px(2.)),
    };

impl InjectedLayout {
    /// The x range of its background on `shaped` (its box less the
    /// margins), relative to the line's text start.
    pub fn background_range(&self, shaped: &ChunkedLine) -> Range<Pixels> {
        let (left, right) = self.text_box.map_or((px(0.), px(0.)), |b| b.margin);
        shaped.x_for_index(self.range.start) + left..shaped.x_for_index(self.range.end) - right
    }

    /// Its box (Monaco's inline box: the text's height plus its padding,
    /// centered like the text) on a line at `origin` (the text start, the
    /// line top), if it has one.
    pub fn box_bounds(
        &self,
        shaped: &ChunkedLine,
        origin: gpui::Point<Pixels>,
        line_height: Pixels,
    ) -> Option<Bounds<Pixels>> {
        let text_box = self.text_box?;
        let x = self.background_range(shaped);
        let height = shaped.text_height(self.range.start) + text_box.padding_y * 2.;
        Some(Bounds::new(
            point(origin.x + x.start, origin.y + (line_height - height) / 2.),
            size(x.end - x.start, height),
        ))
    }
}

impl LineLayout {
    pub fn x_for_column(&self, column: u32) -> Pixels {
        let column = column.clamp(self.columns.start, self.columns.end);
        let ix = ((column - self.columns.start) as usize).min(self.display_index.len() - 1);
        self.indent_x + self.shaped.x_for_index(self.display_index[ix])
    }

    pub fn column_for_x(&self, x: Pixels) -> u32 {
        let ix = self.shaped.closest_index_for_x(x - self.indent_x);
        let col = self.display_index.partition_point(|&d| d < ix);
        let col = col.min(self.display_index.len() - 1);
        // Never land between the halves of a surrogate pair.
        let col = if col > 0 && self.display_index[col] == self.display_index[col - 1] {
            col - 1
        } else {
            col
        };
        self.columns.start + col as u32
    }

    /// The x of view column `column` (Monaco's view columns, injected text
    /// included; clamped to the line).
    pub fn x_for_view_column(&self, column: u32) -> Pixels {
        let view_index = self.view_index();
        let ix = (column.saturating_sub(self.view_start) as usize).min(view_index.len() - 1);
        self.indent_x + self.shaped.x_for_index(view_index[ix])
    }

    /// The view column closest to `x` (Monaco's view position under the
    /// mouse, before normalizing): it may be in injected text.
    pub fn view_column_for_x(&self, x: Pixels) -> u32 {
        let ix = self.shaped.closest_index_for_x(x - self.indent_x);
        let view_index = self.view_index();
        let col = view_index.partition_point(|&d| d < ix);
        let col = col.min(view_index.len() - 1);
        // Never land between the halves of a surrogate pair.
        let col = if col > 0 && view_index[col] == view_index[col - 1] {
            col - 1
        } else {
            col
        };
        self.view_start + col as u32
    }

    /// Monaco `_getGraphemeAwarePosition`: the view columns of the
    /// grapheme at view column `column` (from its start, which is before
    /// `column` inside a grapheme), or `None` at the end of the line.
    pub fn grapheme_view_columns(&self, column: u32) -> Option<Range<u32>> {
        let view_index = self.view_index();
        let ix = column.checked_sub(self.view_start)? as usize;
        if ix + 1 >= view_index.len() {
            return None;
        }
        let bytes = self.shaped.grapheme_at(view_index[ix]);
        let (start, end) = if bytes.is_empty() {
            (ix, ix + 1)
        } else {
            (
                view_index.partition_point(|&d| d < bytes.start).min(ix),
                view_index
                    .partition_point(|&d| d < bytes.end)
                    .clamp(ix + 1, view_index.len() - 1),
            )
        };
        Some(self.view_start + start as u32..self.view_start + end as u32)
    }

    /// The largest view column on this line.
    pub fn view_end(&self) -> u32 {
        self.view_start + self.view_index().len() as u32 - 1
    }

    /// Byte index into the shaped text for each view column from
    /// `view_start`, inclusive of the end. Without injected text, view
    /// columns are the model columns shown.
    pub fn view_index(&self) -> &[usize] {
        if self.view_index.is_empty() {
            &self.display_index
        } else {
            &self.view_index
        }
    }

    /// Width up to the end of the text on this line.
    pub fn width(&self) -> Pixels {
        self.indent_x + self.shaped.width
    }

    /// X of visible column `column` (0-based cells counted from the line's
    /// left edge, with continuation indentation, tabs to tab stops and wide
    /// characters as two columns). Past the end of the content the missing
    /// columns use `em_width` from the line's end, so every row of a block
    /// selection has the same rectangle width.
    pub fn x_for_visible_column(
        &self,
        column: u32,
        space_width: Pixels,
        em_width: Pixels,
    ) -> Pixels {
        let indent = self.view_start;
        if column < indent {
            return space_width * column as f32;
        }
        if column >= self.visible_columns {
            return self.width() + em_width * (column - self.visible_columns) as f32;
        }
        let breaks = &self.visible_breaks;
        let next_ix = breaks.partition_point(|&(visible, _)| visible <= column);
        if let Some(&(prev_visible, prev_view)) = next_ix.checked_sub(1).map(|ix| &breaks[ix]) {
            if prev_visible == column {
                return self.x_for_view_column(prev_view);
            }
            if let Some(&(next_visible, next_view)) = breaks.get(next_ix) {
                let visible_delta = next_visible - prev_visible;
                if visible_delta == next_view.saturating_sub(prev_view) {
                    return self.x_for_view_column(prev_view + (column - prev_visible));
                }
                // Inside a tab or a wide character: interpolate between its
                // cell edges, keeping the rectangle on the cell grid.
                let start_x = self.x_for_view_column(prev_view);
                let end_x = self.x_for_view_column(next_view);
                let fraction = (column - prev_visible) as f32 / visible_delta as f32;
                return start_x + (end_x - start_x) * fraction;
            }
            return self.x_for_view_column(prev_view + (column - prev_visible));
        }
        self.x_for_view_column(column)
    }

    /// Whether `point` displays on this line.
    pub fn contains(&self, point: PointUtf16) -> bool {
        point.row == self.row
            && self.columns.start <= point.column
            && (point.column < self.columns.end
                || (point.column <= self.columns.end + self.overflow && self.is_last_segment))
    }
}

/// Per-row shaped line reuse across frames.
///
/// Cursor/selection moves and edits repaint the visible rows, but most rows
/// have identical text, highlights, decorations, injected text and font
/// metrics. Caching each row's `LineLayout` avoids re-shaping every visible
/// line on every frame; only rows whose inputs changed are shaped again.
pub(crate) struct LineLayoutCache {
    base: Option<LineRenderBase>,
    entries: std::collections::HashMap<u64, LineLayout>,
    used: std::collections::HashSet<u64>,
    numbers: std::collections::HashMap<u64, ShapedLine>,
    used_numbers: std::collections::HashSet<u64>,
    frames: u32,
    hits: u64,
    misses: u64,
    number_hits: u64,
    number_misses: u64,
}

impl Default for LineLayoutCache {
    fn default() -> Self {
        Self {
            base: None,
            entries: std::collections::HashMap::new(),
            used: std::collections::HashSet::new(),
            numbers: std::collections::HashMap::new(),
            used_numbers: std::collections::HashSet::new(),
            frames: 0,
            hits: 0,
            misses: 0,
            number_hits: 0,
            number_misses: 0,
        }
    }
}

struct LineRenderBase {
    model_id: gpui::EntityId,
    /// Kept alive so a later theme allocation cannot reuse the pointer.
    theme: std::sync::Arc<Theme>,
    options: EditorOptions,
    tab_size: u32,
    metrics: LineMetricsKey,
}

#[derive(Clone, PartialEq)]
struct LineMetricsKey {
    font: Font,
    font_size: Pixels,
    line_height: Pixels,
    em_width: Pixels,
    space_width: Pixels,
    max_digit_width: Pixels,
    full_width_cell: Option<Pixels>,
    letter_spacing: Pixels,
    render_control_characters: bool,
    pixel_ratio: f32,
}

impl LineMetricsKey {
    fn from_metrics(metrics: &TextMetrics) -> Self {
        Self {
            font: metrics.font.clone(),
            font_size: metrics.font_size,
            line_height: metrics.line_height,
            em_width: metrics.em_width,
            space_width: metrics.space_width,
            max_digit_width: metrics.max_digit_width,
            full_width_cell: metrics.full_width_cell,
            letter_spacing: metrics.letter_spacing,
            render_control_characters: metrics.render_control_characters,
            pixel_ratio: metrics.pixel_ratio,
        }
    }
}

impl LineRenderBase {
    fn matches(
        &self,
        model_id: gpui::EntityId,
        theme: &std::sync::Arc<Theme>,
        options: &EditorOptions,
        tab_size: u32,
        metrics: &LineMetricsKey,
    ) -> bool {
        self.model_id == model_id
            && std::sync::Arc::ptr_eq(&self.theme, theme)
            && self.tab_size == tab_size
            && self.metrics == *metrics
            && &self.options == options
    }
}

impl LineLayoutCache {
    fn begin_frame(&mut self, base: LineRenderBase) {
        let same = self.base.as_ref().is_some_and(|old| {
            old.matches(
                base.model_id,
                &base.theme,
                &base.options,
                base.tab_size,
                &base.metrics,
            )
        });
        if !same {
            self.entries.clear();
            self.numbers.clear();
            self.base = Some(base);
        }
        self.used.clear();
        self.used_numbers.clear();
    }

    fn finish_frame(&mut self) {
        let used = std::mem::take(&mut self.used);
        self.entries.retain(|key, _| used.contains(key));
        let used_numbers = std::mem::take(&mut self.used_numbers);
        self.numbers.retain(|key, _| used_numbers.contains(key));
        self.frames = self.frames.wrapping_add(1);
        if perf_enabled() && self.frames.is_multiple_of(100) {
            tracing::info!(
                target: "zpad_perf",
                hits = self.hits,
                misses = self.misses,
                entries = self.entries.len(),
                number_hits = self.number_hits,
                number_misses = self.number_misses,
                "perf phase: editor line cache"
            );
            self.hits = 0;
            self.misses = 0;
            self.number_hits = 0;
            self.number_misses = 0;
        }
    }

    fn get_line(&mut self, key: u64, build: impl FnOnce() -> LineLayout) -> LineLayout {
        if let Some(cached) = self.entries.get(&key) {
            self.used.insert(key);
            self.hits = self.hits.wrapping_add(1);
            return cached.clone();
        }
        let line = build();
        self.entries.insert(key, line.clone());
        self.used.insert(key);
        self.misses = self.misses.wrapping_add(1);
        line
    }

    fn get_number(&mut self, key: u64, build: impl FnOnce() -> ShapedLine) -> ShapedLine {
        if let Some(cached) = self.numbers.get(&key) {
            self.used_numbers.insert(key);
            self.number_hits = self.number_hits.wrapping_add(1);
            return cached.clone();
        }
        let shaped = build();
        self.numbers.insert(key, shaped.clone());
        self.used_numbers.insert(key);
        self.number_misses = self.number_misses.wrapping_add(1);
        shaped
    }
}

/// Whether opt-in performance phase logging is enabled (`ZPAD_PERF=1`).
fn perf_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ZPAD_PERF").is_some())
}

#[derive(Default)]
struct EditorPhasePerf {
    prepaint: std::collections::VecDeque<f32>,
    paint: std::collections::VecDeque<f32>,
}

fn record_editor_phase(prepaint: bool, elapsed: std::time::Duration) {
    if !perf_enabled() {
        return;
    }
    static STATS: std::sync::OnceLock<std::sync::Mutex<EditorPhasePerf>> =
        std::sync::OnceLock::new();
    let stats = STATS.get_or_init(|| std::sync::Mutex::new(EditorPhasePerf::default()));
    let Ok(mut stats) = stats.lock() else {
        return;
    };
    let ms = elapsed.as_secs_f32() * 1000.0;
    if prepaint {
        if stats.prepaint.len() >= 256 {
            stats.prepaint.pop_front();
        }
        stats.prepaint.push_back(ms);
    } else {
        if stats.paint.len() >= 256 {
            stats.paint.pop_front();
        }
        stats.paint.push_back(ms);
    }
    if stats.prepaint.len() + stats.paint.len() < 100 {
        return;
    }
    let percentile = |values: &[f32], fraction: f32| -> f32 {
        let index = ((values.len() - 1) as f32 * fraction).round() as usize;
        values[index.min(values.len() - 1)]
    };
    for (label, samples) in [
        ("prepaint", &stats.prepaint),
        ("paint", &stats.paint),
    ] {
        if samples.is_empty() {
            continue;
        }
        let mut values: Vec<f32> = samples.iter().copied().collect();
        values.sort_by(f32::total_cmp);
        tracing::info!(
            target: "zpad_perf",
            phase = label,
            samples = values.len(),
            p50_ms = percentile(&values, 0.50),
            p95_ms = percentile(&values, 0.95),
            p99_ms = percentile(&values, 0.99),
            max_ms = *values.last().unwrap_or(&0.0),
            "perf phase: editor"
        );
    }
    stats.prepaint.clear();
    stats.paint.clear();
}

fn hash_px(hash: &mut impl std::hash::Hasher, value: Pixels) {
    f32::from(value).to_bits().hash(hash);
}

fn hash_color(hash: &mut impl std::hash::Hasher, color: Hsla) {
    color.h.to_bits().hash(hash);
    color.s.to_bits().hash(hash);
    color.l.to_bits().hash(hash);
    color.a.to_bits().hash(hash);
}

fn hash_opt_color(hash: &mut impl std::hash::Hasher, color: Option<Hsla>) {
    match color {
        Some(color) => {
            true.hash(hash);
            hash_color(hash, color);
        }
        None => false.hash(hash),
    }
}

fn hash_token_style(hash: &mut impl std::hash::Hasher, style: &TokenStyle) {
    hash_opt_color(hash, style.foreground);
    style.bold.hash(hash);
    style.italic.hash(hash);
    style.underline.hash(hash);
    style.strikethrough.hash(hash);
    match style.opacity {
        Some(opacity) => {
            true.hash(hash);
            opacity.to_bits().hash(hash);
        }
        None => false.hash(hash),
    }
}

fn hash_decoration_font(hash: &mut impl std::hash::Hasher, font: &DecorationFont) {
    font.family.as_ref().map(SharedString::as_ref).hash(hash);
    match font.size {
        Some(size) => {
            true.hash(hash);
            hash_px(hash, size);
        }
        None => false.hash(hash),
    }
    match font.weight {
        Some(weight) => {
            true.hash(hash);
            weight.0.to_bits().hash(hash);
        }
        None => false.hash(hash),
    }
    font.style.hash(hash);
}

fn hash_injected_text(hash: &mut impl std::hash::Hasher, injected: &InjectedText) {
    injected.content.hash(hash);
    hash_token_style(hash, &injected.style);
    hash_opt_color(hash, injected.background);
    hash_opt_color(hash, injected.swatch);
    injected
        .font_family
        .as_ref()
        .map(SharedString::as_ref)
        .hash(hash);
    match injected.font_size {
        Some(size) => {
            true.hash(hash);
            hash_px(hash, size);
        }
        None => false.hash(hash),
    }
    match injected.text_box {
        Some(text_box) => {
            true.hash(hash);
            hash_px(hash, text_box.margin.0);
            hash_px(hash, text_box.margin.1);
            hash_px(hash, text_box.padding.0);
            hash_px(hash, text_box.padding.1);
            hash_px(hash, text_box.padding_y);
            hash_px(hash, text_box.corner_radius.0);
            hash_px(hash, text_box.corner_radius.1);
        }
        None => false.hash(hash),
    }
    match injected.underline {
        Some(underline) => {
            true.hash(hash);
            hash_color(hash, underline.color);
            underline.wavy.hash(hash);
        }
        None => false.hash(hash),
    }
    match &injected.tokens {
        Some(tokens) => {
            true.hash(hash);
            tokens.len().hash(hash);
            for (range, style) in tokens.iter() {
                range.start.hash(hash);
                range.end.hash(hash);
                hash_token_style(hash, style);
            }
        }
        None => false.hash(hash),
    }
    let stops = match injected.cursor_stops {
        crate::decorations::InjectedTextCursorStops::Both => 0u8,
        crate::decorations::InjectedTextCursorStops::Right => 1,
        crate::decorations::InjectedTextCursorStops::Left => 2,
        crate::decorations::InjectedTextCursorStops::None => 3,
    };
    stops.hash(hash);
    let attached = match &injected.attached_data {
        Some(data) => {
            let ptr = data.0.as_ref() as *const (dyn std::any::Any + Send + Sync) as *const () as usize;
            Some(ptr)
        }
        None => None,
    };
    attached.hash(hash);
}

#[allow(clippy::too_many_arguments)]
fn hash_line_layout_inputs(
    segment: &RowSegment,
    row_text: &str,
    row_highlights: &[(Range<usize>, TokenStyle)],
    fonts: &[(Range<usize>, DecorationFont)],
    injections: &[Injection],
    marked: Option<&(Range<u32>, Option<Range<u32>>, Hsla)>,
) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    segment.view_line.hash(&mut hash);
    segment.row.hash(&mut hash);
    segment.columns.start.hash(&mut hash);
    segment.columns.end.hash(&mut hash);
    segment.start_visible_column.hash(&mut hash);
    segment.indent.hash(&mut hash);
    segment.is_last_segment.hash(&mut hash);
    segment.overflow.hash(&mut hash);
    segment.offsets.start.hash(&mut hash);
    segment.offsets.end.hash(&mut hash);
    row_text.hash(&mut hash);
    row_highlights.len().hash(&mut hash);
    for (range, style) in row_highlights {
        range.start.hash(&mut hash);
        range.end.hash(&mut hash);
        hash_token_style(&mut hash, style);
    }
    fonts.len().hash(&mut hash);
    for (range, font) in fonts {
        range.start.hash(&mut hash);
        range.end.hash(&mut hash);
        hash_decoration_font(&mut hash, font);
    }
    injections.len().hash(&mut hash);
    for (column, after, injected, decoration) in injections {
        column.hash(&mut hash);
        after.hash(&mut hash);
        hash_injected_text(&mut hash, injected);
        decoration.map(|id| id.0).hash(&mut hash);
    }
    match marked {
        Some((range, active, color)) => {
            true.hash(&mut hash);
            range.start.hash(&mut hash);
            range.end.hash(&mut hash);
            match active {
                Some(active) => {
                    true.hash(&mut hash);
                    active.start.hash(&mut hash);
                    active.end.hash(&mut hash);
                }
                None => false.hash(&mut hash),
            }
            hash_color(&mut hash, *color);
        }
        None => false.hash(&mut hash),
    }
    hash.finish()
}

fn hash_line_number_inputs(label: &str, color: Hsla) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    label.hash(&mut hash);
    hash_color(&mut hash, color);
    hash.finish()
}

/// Monaco `IndentGuidesOverlay.prepareRender`: a guide without a column
/// is `visible_column - 1` spaces (`fontInfo.spaceWidth`) past the line's
/// start. Only `_maxIndentLeft` uses the typical half-width.
pub(crate) fn guide_left(metrics: &TextMetrics, visible_column: i64) -> Pixels {
    metrics.space_width * (visible_column - 1) as f32
}

/// `font` with tabular figures (CSS `font-variant-numeric: tabular-nums`,
/// the OpenType `tnum` feature), its other features kept.
pub(crate) fn tabular_figures(font: &Font) -> Font {
    let mut features: Vec<(String, u32)> = font
        .features
        .0
        .iter()
        .filter(|(tag, _)| tag != "tnum")
        .cloned()
        .collect();
    features.push(("tnum".into(), 1));
    Font {
        features: gpui::FontFeatures(std::sync::Arc::new(features)),
        ..font.clone()
    }
}

/// Text style shared by everything the element shapes.
#[derive(Clone)]
pub(crate) struct TextMetrics {
    pub font: Font,
    /// [`font`](Self::font) with tabular figures, for line numbers (Monaco's
    /// `.line-numbers { font-variant-numeric: tabular-nums }`).
    pub number_font: Font,
    pub font_size: Pixels,
    pub line_height: Pixels,
    /// Monaco `typicalHalfwidthCharacterWidth`: the width of `n`, a column
    /// for wrapping, rulers and `scrollBeyondLastColumn`.
    pub em_width: Pixels,
    /// A space's width: wrapped lines' indentation.
    pub space_width: Pixels,
    /// The widest digit's width (Monaco `maxDigitWidth`), for the line
    /// numbers' width.
    pub max_digit_width: Pixels,
    /// Everything measured from the font.
    pub measurements: std::sync::Arc<FontMeasurements>,
    /// The window's scale factor (Monaco `pixelRatio`).
    pub pixel_ratio: f32,
    /// Show control characters as their Unicode control pictures.
    pub render_control_characters: bool,
    /// Monaco `effectiveFullwidthCharacterWidth: 'twoCells'`: the cell
    /// full-width characters are centered in (two spaces wide), with a
    /// monospace font.
    pub full_width_cell: Option<Pixels>,
    /// Monaco `letterSpacing`: room after each character of the text,
    /// included in the widths above.
    pub letter_spacing: Pixels,
}

impl TextMetrics {
    /// The metrics for `options`, measuring the font only when `cached`
    /// was measured from another one.
    pub fn new(
        options: &EditorOptions,
        cached: &mut Option<std::sync::Arc<FontMeasurements>>,
        window: &mut Window,
    ) -> Self {
        let font = Font {
            weight: options.font_weight,
            features: options.font_ligatures.features(),
            ..font(options.font_family.clone())
        };
        let font_size = options.font_size;
        let letter_spacing = options.letter_spacing;
        // Monaco measures ligatures for `isMonospace` when they're on.
        let ligatures_off =
            options.font_ligatures.font_feature_settings() == crate::options::FontLigatures::OFF;
        let measurements = match cached {
            Some(measured) if measured.is_for(&font, font_size, ligatures_off, letter_spacing) => {
                measured.clone()
            }
            _ => {
                let measured = std::sync::Arc::new(FontMeasurements::measure(
                    &font,
                    font_size,
                    ligatures_off,
                    letter_spacing,
                    window,
                ));
                *cached = Some(measured.clone());
                measured
            }
        };
        // Monaco `effectiveFullwidthCharacterWidth`: two cells only with a
        // monospace font.
        let two_cells = options.fullwidth_character_width
            == crate::options::FullwidthCharacterWidth::TwoCells
            && measurements.is_monospace;
        Self {
            number_font: tabular_figures(&font),
            font,
            font_size,
            line_height: crate::font_zoom::effective_line_height(options),
            em_width: measurements.typical_halfwidth_character_width,
            space_width: measurements.space_width,
            max_digit_width: measurements.max_digit_width,
            pixel_ratio: window.scale_factor(),
            render_control_characters: options.render_control_characters,
            full_width_cell: two_cells.then_some(measurements.space_width * 2.),
            letter_spacing,
            measurements,
        }
    }
}

/// What Monaco reads from the editor font (`FontMeasurementsImpl.
/// _actualReadFontInfo`), each character measured alone, with the letter
/// spacing after it (Monaco measures in an element with the editor's
/// `letter-spacing`). The editor keeps the last one and measures again when
/// the font, its size, its features or the letter spacing change.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FontMeasurements {
    font: Font,
    font_size: Pixels,
    ligatures_off: bool,
    letter_spacing: Pixels,
    /// The width of `n` (Monaco `typicalHalfwidthCharacterWidth`).
    pub typical_halfwidth_character_width: Pixels,
    /// The width of `ｍ` (Monaco `typicalFullwidthCharacterWidth`).
    pub typical_fullwidth_character_width: Pixels,
    /// The width of a space (Monaco `spaceWidth`).
    pub space_width: Pixels,
    /// The width of `·` (Monaco `middotWidth`).
    pub middot_width: Pixels,
    /// The width of `⸱` (Monaco `wsmiddotWidth`).
    pub wsmiddot_width: Pixels,
    /// The widest digit's width (Monaco `maxDigitWidth`).
    pub max_digit_width: Pixels,
    /// Monaco `isMonospace`: a space, the digits, `→`, `·` and `|/-_ilm%`
    /// (also italic and bold) are as wide as `n`, and with ligatures on,
    /// `fi`, `<=`, `=>` and `===` are as wide as that many `n`s (see
    /// [`widths_are_monospace`]).
    pub is_monospace: bool,
    /// Monaco `canUseHalfwidthRightwardsArrow`: `￫` keeps a monospace font
    /// monospace and is no wider than `→`.
    pub can_use_halfwidth_rightwards_arrow: bool,
}

impl FontMeasurements {
    fn is_for(
        &self,
        font: &Font,
        font_size: Pixels,
        ligatures_off: bool,
        letter_spacing: Pixels,
    ) -> bool {
        self.font == *font
            && self.font_size == font_size
            && self.ligatures_off == ligatures_off
            && self.letter_spacing == letter_spacing
    }

    fn measure(
        font: &Font,
        font_size: Pixels,
        ligatures_off: bool,
        letter_spacing: Pixels,
        window: &mut Window,
    ) -> Self {
        let italic = Font {
            style: FontStyle::Italic,
            ..font.clone()
        };
        let bold = Font {
            weight: FontWeight::BOLD,
            ..font.clone()
        };
        let text_system = window.text_system().clone();
        let width_of = |text: &str, font: &Font| {
            text_system
                .shape_line(
                    text.to_string().into(),
                    font_size,
                    &[run(text.len(), font, gpui::black())],
                    None,
                )
                .width
                + letter_spacing * text.chars().count() as f32
        };
        let width = |ch: char, font: &Font| width_of(ch.encode_utf8(&mut [0; 4]), font);
        let typical_halfwidth_character_width = width('n', font);
        let space_width = width(' ', font);
        let digits: Vec<Pixels> = ('0'..='9').map(|digit| width(digit, font)).collect();
        let rightwards_arrow = width('\u{2192}', font);
        let halfwidth_rightwards_arrow = width('\u{ffeb}', font);
        let middot_width = width('\u{b7}', font);
        // Monaco's monospace test, against the width of `n`: measured lazily,
        // as the test stops at the first probe that fails.
        let reference = typical_halfwidth_character_width;
        let one = |width: Pixels| (1, width);
        let probes = [space_width]
            .into_iter()
            .chain(digits.iter().copied())
            .chain([rightwards_arrow, middot_width])
            .map(one)
            .chain(
                "|/-_ilm%"
                    .chars()
                    .flat_map(|ch| [font, &italic, &bold].map(|font| one(width(ch, font)))),
            )
            .chain(
                MONOSPACE_LIGATURE_TEST_STRINGS
                    .iter()
                    .filter(|_| !ligatures_off)
                    .map(|text| (text.len(), width_of(text, font))),
            );
        let is_monospace = widths_are_monospace(reference, probes);
        let can_use_halfwidth_rightwards_arrow = !(is_monospace
            && halfwidth_rightwards_arrow != reference)
            && halfwidth_rightwards_arrow <= rightwards_arrow;
        Self {
            font: font.clone(),
            font_size,
            ligatures_off,
            letter_spacing,
            typical_halfwidth_character_width,
            typical_fullwidth_character_width: width('\u{ff4d}', font),
            space_width,
            middot_width,
            wsmiddot_width: width('\u{2e31}', font),
            max_digit_width: digits.into_iter().fold(px(0.), Pixels::max),
            is_monospace,
            can_use_halfwidth_rightwards_arrow,
        }
    }
}

/// The strings Monaco's monospace test measures with ligatures on
/// (`monospaceLigatureTestStrings`, microsoft/vscode#341778): a font whose
/// ligatures keep them as wide as their characters is still monospace.
const MONOSPACE_LIGATURE_TEST_STRINGS: [&str; 4] = ["fi", "<=", "=>", "==="];

/// Monaco's `isMonospace` (`FontMeasurementsImpl._actualReadFontInfo`):
/// every probe, `(length, width)`, is `length` times `reference` wide,
/// within 0.005px.
fn widths_are_monospace(
    reference: Pixels,
    probes: impl IntoIterator<Item = (usize, Pixels)>,
) -> bool {
    let reference = f32::from(reference);
    probes.into_iter().all(|(length, width)| {
        let diff = reference * length as f32 - f32::from(width);
        (-0.005..=0.005).contains(&diff)
    })
}

#[cfg(test)]
mod monospace_tests {
    use super::*;

    /// Monaco `fontMeasurements.test.ts`, `classifies ... ligatures`: every
    /// probe is 8px per character but `probe`, which is `difference` wider,
    /// and every ligature string is measured.
    fn classify(probe: &str, difference: f32) -> bool {
        let reference = px(8.);
        let singles = std::iter::repeat_n((1, reference), 36);
        let ligatures = MONOSPACE_LIGATURE_TEST_STRINGS.iter().map(|text| {
            let width = 8. * text.len() as f32 + if *text == probe { difference } else { 0. };
            (text.len(), px(width))
        });
        widths_are_monospace(reference, singles.chain(ligatures))
    }

    #[test]
    fn classifies_ligatures_by_their_width() {
        assert_eq!(MONOSPACE_LIGATURE_TEST_STRINGS, ["fi", "<=", "=>", "==="]);
        for probe in MONOSPACE_LIGATURE_TEST_STRINGS {
            // Width-preserving, then narrower and wider just inside and just
            // outside the tolerance.
            for (difference, is_monospace) in [
                (0., true),
                (-0.004, true),
                (0.004, true),
                (-0.006, false),
                (0.006, false),
            ] {
                assert_eq!(
                    classify(probe, difference),
                    is_monospace,
                    "{probe} {difference}"
                );
            }
        }
    }

    /// A single character just off the reference width is monospace within
    /// the tolerance, as Monaco's 0.005 now applies to every probe.
    #[test]
    fn single_characters_share_the_tolerance() {
        let reference = px(8.);
        assert!(widths_are_monospace(reference, [(1, px(8.004))]));
        assert!(!widths_are_monospace(reference, [(1, px(8.006))]));
        assert!(widths_are_monospace(reference, []));
    }
}

/// The editor font's character advances in columns (Monaco measures them
/// in the DOM for `wrappingStrategy: advanced`).
pub(crate) struct CharWidths {
    text_system: std::sync::Arc<gpui::TextSystem>,
    font: Font,
    font_id: gpui::FontId,
    font_size: Pixels,
    letter_spacing: Pixels,
    column_width: Pixels,
    ascii: [f32; 128],
    max_ascii: f32,
    /// Full-width characters' columns with `fullwidthCharacterWidth:
    /// 'twoCells'`.
    full_width_columns: Option<f32>,
    other: std::sync::Mutex<std::collections::HashMap<char, f32>>,
}

impl CharWidths {
    fn new(metrics: &TextMetrics, cx: &App) -> Self {
        let text_system = cx.text_system().clone();
        let font_id = text_system.resolve_font(&metrics.font);
        let mut this = Self {
            text_system,
            font: metrics.font.clone(),
            font_id,
            font_size: metrics.font_size,
            letter_spacing: metrics.letter_spacing,
            column_width: metrics.em_width.max(px(1.)),
            ascii: [0.; 128],
            max_ascii: 0.,
            full_width_columns: metrics
                .full_width_cell
                .map(|cell| cell / metrics.em_width.max(px(1.))),
            other: Default::default(),
        };
        for code in 32..128u8 {
            let columns = this.measure(code as char);
            this.ascii[code as usize] = columns;
            this.max_ascii = this.max_ascii.max(columns);
        }
        this
    }

    /// The widths for `metrics`, reusing `cached` when it's for the same
    /// font.
    pub(crate) fn for_metrics(
        cached: &Option<std::sync::Arc<Self>>,
        metrics: &TextMetrics,
        cx: &App,
    ) -> std::sync::Arc<Self> {
        match cached {
            Some(widths)
                if widths.font == metrics.font
                    && widths.font_size == metrics.font_size
                    && widths.letter_spacing == metrics.letter_spacing
                    && widths.column_width == metrics.em_width.max(px(1.))
                    && widths.full_width_columns.is_some() == metrics.full_width_cell.is_some() =>
            {
                widths.clone()
            }
            _ => std::sync::Arc::new(Self::new(metrics, cx)),
        }
    }

    fn measure(&self, ch: char) -> f32 {
        let advance = self
            .text_system
            .advance(self.font_id, self.font_size, ch)
            .map_or(self.column_width - self.letter_spacing, |size| size.width);
        (advance + self.letter_spacing) / self.column_width
    }
}

impl crate::view::line_breaks::MeasureChar for CharWidths {
    fn columns(&self, ch: char) -> f32 {
        if (ch as u32) < 128 {
            return self.ascii[ch as usize];
        }
        if let Some(columns) = self.full_width_columns
            && crate::cursor::strings::is_full_width_character(ch as u32)
        {
            return columns;
        }
        let mut other = self.other.lock().unwrap_or_else(|e| e.into_inner());
        *other.entry(ch).or_insert_with(|| self.measure(ch))
    }

    fn max_ascii_columns(&self) -> f32 {
        self.max_ascii
    }
}

fn run(len: usize, font: &Font, color: Hsla) -> TextRun {
    TextRun {
        len,
        font: font.clone(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

/// Gives each run of only spaces a neighboring run's color, where that's
/// all that tells them apart, so GPUI shapes them as one font run (it
/// starts a new one, with its own sized font, at every color change).
/// Spaces paint nothing, so this doesn't change how the line looks; runs
/// with an underline, strikethrough or background keep their color.
fn color_blank_runs_like_neighbors(display: &str, runs: &mut [TextRun]) {
    let plain = |run: &TextRun| {
        run.underline.is_none() && run.strikethrough.is_none() && run.background_color.is_none()
    };
    let mut start = 0;
    for ix in 0..runs.len() {
        let end = start + runs[ix].len;
        let blank = display
            .get(start..end)
            .is_some_and(|text| !text.is_empty() && text.bytes().all(|b| b == b' '));
        start = end;
        if !blank || !plain(&runs[ix]) {
            continue;
        }
        let like = |other: &TextRun| plain(other) && other.font == runs[ix].font;
        let color = ix
            .checked_sub(1)
            .map(|prev| &runs[prev])
            .filter(|prev| like(prev))
            .or_else(|| runs.get(ix + 1).filter(|next| like(next)))
            .map(|neighbor| neighbor.color);
        if let Some(color) = color {
            runs[ix].color = color;
        }
    }
}

/// Monaco `isControlCharacter` (`viewLineRenderer.ts`): C0 controls other
/// than tab, DEL, and the Unicode directional formatting characters (LRE,
/// RLE, PDF, LRO, RLO, LRI, RLI, FSI, PDI, LRM, RLM and ALM).
pub(crate) fn is_control_character(ch: char) -> bool {
    matches!(
        ch,
        '\u{0}'..='\u{8}'
            | '\u{a}'..='\u{1f}'
            | '\u{7f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200e}'..='\u{200f}'
            | '\u{61c}'
    )
}

/// What Monaco's `_renderLine` draws instead of a character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Substitute {
    /// A C0 control or DEL as its Unicode control picture (`␇`), one
    /// column wide, in `mtkcontrol` style.
    Picture(char),
    /// A directional formatting character as the text `[U+202E]`, eight
    /// columns wide, in `mtkcontrol` style, so it can't reorder the line.
    Hex(u32),
    /// The BOM, line and paragraph separators and NEL as U+FFFD (whatever
    /// `renderControlCharacters` says), and NUL without it (Monaco's
    /// `&#00;`, which HTML shows as U+FFFD).
    Replacement,
}

impl Substitute {
    /// Columns it takes (Monaco's `producedCharacters`).
    pub(crate) fn columns(self) -> usize {
        match self {
            Substitute::Hex(_) => 8,
            Substitute::Picture(_) | Substitute::Replacement => 1,
        }
    }
}

/// How Monaco renders `ch` (`viewLineRenderer.ts` `_renderLine`), if not as
/// itself: with `render_control_characters`, control characters (see
/// [`is_control_character`]) show as control pictures or `[U+XXXX]`.
pub(crate) fn substitute(ch: char, render_control_characters: bool) -> Option<Substitute> {
    match ch {
        '\u{feff}' | '\u{2028}' | '\u{2029}' | '\u{85}' => Some(Substitute::Replacement),
        '\u{0}' if !render_control_characters => Some(Substitute::Replacement),
        _ if !render_control_characters || !is_control_character(ch) => None,
        '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + ch as u32).map(Substitute::Picture),
        '\u{7f}' => Some(Substitute::Picture('\u{2421}')),
        _ => Some(Substitute::Hex(ch as u32)),
    }
}

/// Monaco `strings.getCharContainingOffset` in UTF-8: the byte range of the
/// grapheme holding byte `offset` of `text` (`None` at or past the end, or
/// off a character boundary).
pub(crate) fn grapheme_containing(text: &str, offset: usize) -> Option<Range<usize>> {
    use unicode_segmentation::GraphemeCursor;
    if offset >= text.len() || !text.is_char_boundary(offset) {
        return None;
    }
    let end = GraphemeCursor::new(offset, text.len(), true)
        .next_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(text.len());
    let start = GraphemeCursor::new(end, text.len(), true)
        .prev_boundary(text, 0)
        .ok()
        .flatten()
        .unwrap_or(0);
    Some(start..end)
}

/// Lines longer than this (bytes) are shaped in chunks ending at
/// delimiters: an edit reshapes its chunk, and GPUI's layout cache keeps
/// the others.
const SHAPE_WHOLE_MAX: usize = 1024;

/// The shortest chunk (bytes, before its closing delimiter).
const SHAPE_CHUNK_MIN: usize = 128;

/// About one byte in this many, past [`SHAPE_CHUNK_MIN`], picks a cut.
const SHAPE_CHUNK_PICK: usize = 128;

/// The longest run (bytes) without a picked cut before one is forced at
/// the next delimiter.
const SHAPE_CHUNK_MAX: usize = 512;

/// Random values per byte for [`shape_chunk_bounds`]' rolling (gear) hash.
const GEAR: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut ix = 0;
    while ix < 256 {
        // splitmix64
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[ix] = z ^ (z >> 31);
        ix += 1;
    }
    table
};

/// Where a long line's text is cut into chunks to shape (byte offsets,
/// from 0 to `display.len()`), each cut just after a delimiter.
///
/// The cuts are content-defined: past [`SHAPE_CHUNK_MIN`] bytes, a byte
/// is picked (about one in [`SHAPE_CHUNK_PICK`]) by a hash of the 64
/// bytes ending at it, and the cut goes after the first delimiter from
/// there. A picked byte depends only on the text just before it, not on
/// where the previous cut fell, so after an edit the cuts fall back into
/// step within a chunk or two: the chunks after those come back with the
/// same text, and GPUI's layout cache keeps them. A run with no picked
/// byte for [`SHAPE_CHUNK_MAX`] bytes is cut at the next delimiter.
fn shape_chunk_bounds(display: &str) -> Vec<usize> {
    let mut bounds = vec![0];
    let len = display.len();
    if len > SHAPE_WHOLE_MAX {
        let is_delimiter = |b: u8| matches!(b, b' ' | b';' | b',' | b'}' | b')' | b'>');
        // The top bits of the gear hash, all clear about one byte in
        // `SHAPE_CHUNK_PICK`.
        let mask = !(u64::MAX >> SHAPE_CHUNK_PICK.trailing_zeros());
        let bytes = display.as_bytes();
        let mut hash = 0u64;
        let mut last = 0;
        // Whether the next delimiter cuts.
        let mut armed = false;
        for (ix, &b) in bytes.iter().enumerate() {
            hash = (hash << 1).wrapping_add(GEAR[b as usize]);
            let size = ix + 1 - last;
            if size >= SHAPE_CHUNK_MIN && hash & mask == 0 || size >= SHAPE_CHUNK_MAX {
                armed = true;
            }
            if armed && is_delimiter(b) {
                armed = false;
                let end = ix + 1;
                if end < len {
                    bounds.push(end);
                    last = end;
                }
            }
        }
    }
    bounds.push(len);
    bounds
}

/// A line's text shaped in chunks laid end to end (one chunk for most
/// lines), with [`ShapedLine`]'s API in display byte offsets.
#[derive(Clone)]
pub(crate) struct ChunkedLine {
    /// (display byte offset, x, shaped text) of each chunk.
    chunks: Vec<(usize, Pixels, ShapedLine)>,
    /// Room left before each chunk's text (an injected text box's margin
    /// and padding); empty when no chunk has any.
    leads: Vec<Pixels>,
    /// The total width.
    pub width: Pixels,
    /// Full-width characters fitted to two cells (Monaco `twoCells`): their
    /// display byte range and the cell's left edge, in order.
    cells: Vec<(Range<usize>, Pixels)>,
    /// The cells' width.
    cell_width: Pixels,
}

/// Injected text shaped on its own: in its own font size (centered on the
/// line when painted), or with room before and after it.
struct ShapeBox {
    range: Range<usize>,
    size: Option<Pixels>,
    lead: Pixels,
    trail: Pixels,
}

impl ChunkedLine {
    /// Shapes `display` in `font_size`, except the `boxes`, each shaped on
    /// its own in its size, with its room before and after, and
    /// `letter_spacing` after each character. A box's
    /// [`Self::x_for_index`] range includes that room.
    fn shape(
        display: String,
        font_size: Pixels,
        letter_spacing: Pixels,
        full_width_cell: Option<Pixels>,
        boxes: &[ShapeBox],
        runs: &[TextRun],
        window: &mut Window,
    ) -> Self {
        let mut bounds = shape_chunk_bounds(&display);
        if !boxes.is_empty() {
            for shape_box in boxes {
                bounds.extend([shape_box.range.start, shape_box.range.end]);
            }
            bounds.sort_unstable();
            bounds.dedup();
        }
        let mut chunks = Vec::with_capacity(bounds.len() - 1);
        let mut leads = Vec::new();
        let mut cells = Vec::new();
        let mut x = px(0.);
        let mut run_ix = 0;
        let mut run_offset = 0;
        for pair in bounds.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            // The runs covering `start..end`.
            let mut chunk_runs = Vec::new();
            let mut pos = start;
            while pos < end && run_ix < runs.len() {
                let run = &runs[run_ix];
                let run_end = run_offset + run.len;
                let take = run_end.min(end) - pos;
                chunk_runs.push(TextRun {
                    len: take,
                    ..run.clone()
                });
                pos += take;
                if run_end <= end {
                    run_offset = run_end;
                    run_ix += 1;
                }
            }
            let shape_box = boxes
                .iter()
                .find(|b| b.range.start <= start && end <= b.range.end);
            let size = shape_box.and_then(|b| b.size).unwrap_or(font_size);
            let (lead, trail) = shape_box.map_or((px(0.), px(0.)), |b| {
                (
                    if b.range.start == start {
                        b.lead
                    } else {
                        px(0.)
                    },
                    if b.range.end == end { b.trail } else { px(0.) },
                )
            });
            if lead > px(0.) && leads.is_empty() {
                leads = vec![px(0.); chunks.len()];
            }
            if !leads.is_empty() {
                leads.push(lead);
            }
            x += lead;
            let mut shaped = window.text_system().shape_line(
                SharedString::from(display[start..end].to_string()),
                size,
                &chunk_runs,
                None,
            );
            space_letters(&mut shaped, letter_spacing);
            if let Some(cell) = full_width_cell.filter(|_| size == font_size) {
                for (range, left) in fit_full_width_to_cells(&mut shaped, cell) {
                    cells.push((start + range.start..start + range.end, x + left));
                }
            }
            let width = shaped.width;
            chunks.push((start, x, shaped));
            x += width + trail;
        }
        Self {
            chunks,
            leads,
            width: x,
            cells,
            cell_width: full_width_cell.unwrap_or_default(),
        }
    }

    /// The two-cell box of the full-width character at display byte
    /// `index`, if fitted.
    fn cell_at(&self, index: usize) -> Option<&(Range<usize>, Pixels)> {
        let ix = self.cells.partition_point(|(range, _)| range.start < index);
        self.cells.get(ix).filter(|(range, _)| range.start == index)
    }

    /// The chunk holding display byte `index`.
    fn chunk(&self, index: usize) -> usize {
        self.chunks
            .partition_point(|(start, _, _)| *start <= index)
            .saturating_sub(1)
    }

    pub fn x_for_index(&self, index: usize) -> Pixels {
        // Monaco `getColumnLeft` with `useTwoCellFullwidthCharacters`: a
        // centered full-width character starts at its cell's left edge.
        if let Some((_, left)) = self.cell_at(index) {
            return *left;
        }
        let ix = self.chunk(index);
        let (start, x, shaped) = &self.chunks[ix];
        // A box's range takes in the room before and after its text.
        if index == *start
            && let Some(lead) = self.leads.get(ix)
        {
            return *x - *lead;
        }
        if ix + 1 == self.chunks.len() && index - start >= shaped.len {
            return self.width;
        }
        *x + shaped.x_for_index(index - start)
    }

    /// Monaco `strings.getCharContainingOffset`: the display byte range of
    /// the grapheme holding display byte `index` (empty at the end).
    pub fn grapheme_at(&self, index: usize) -> Range<usize> {
        let (start, _, shaped) = &self.chunks[self.chunk(index)];
        grapheme_containing(&shaped.text, index - start)
            .map_or(index..index, |range| start + range.start..start + range.end)
    }

    /// The height of the text at display byte `index` (its font's ascent
    /// and descent), which painting centers on the line.
    pub fn text_height(&self, index: usize) -> Pixels {
        let (_, _, shaped) = &self.chunks[self.chunk(index)];
        shaped.ascent + shaped.descent
    }

    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        // In a two-cell box, the nearer edge.
        let cell = self
            .cells
            .partition_point(|(_, left)| *left <= x)
            .checked_sub(1)
            .and_then(|ix| self.cells.get(ix))
            .filter(|(_, left)| x < *left + self.cell_width);
        if let Some((range, left)) = cell {
            return if x < *left + self.cell_width / 2. {
                range.start
            } else {
                range.end
            };
        }
        let ix = self
            .chunks
            .partition_point(|(_, chunk_x, _)| *chunk_x <= x)
            .saturating_sub(1);
        let (start, chunk_x, shaped) = &self.chunks[ix];
        let x = x - *chunk_x;
        let mut index = shaped.closest_index_for_x(x);
        // Past the last glyph's left edge GPUI gives the chunk's end, so a
        // click on the left half of a chunk's last character takes its start
        // instead, as for any other character.
        if index == shaped.len
            && let Some(last) = shaped
                .runs
                .iter()
                .flat_map(|run| &run.glyphs)
                .max_by(|a, b| f32::from(a.position.x).total_cmp(&f32::from(b.position.x)))
            && x < (last.position.x + shaped.width) / 2.
        {
            index = last.index;
        }
        start + index
    }

    /// Paints just the glyphs of display bytes `range` in `color`, where
    /// [`Self::paint`] would put them (the character inside a block
    /// cursor).
    pub fn paint_glyphs(
        &self,
        range: Range<usize>,
        origin: gpui::Point<Pixels>,
        line_height: Pixels,
        color: Hsla,
        window: &mut Window,
    ) {
        for (start, x, shaped) in &self.chunks {
            if *start >= range.end || *start + shaped.len <= range.start {
                continue;
            }
            // As `ShapedLine::paint` places them.
            let padding_top = (line_height - shaped.ascent - shaped.descent) / 2.;
            let baseline = point(origin.x + *x, origin.y + padding_top + shaped.ascent);
            for run in &shaped.runs {
                for glyph in &run.glyphs {
                    if !range.contains(&(start + glyph.index)) {
                        continue;
                    }
                    let at = baseline + glyph.position;
                    if glyph.is_emoji {
                        window
                            .paint_emoji(at, run.font_id, glyph.id, shaped.font_size)
                            .ok();
                    } else {
                        window
                            .paint_glyph(at, run.font_id, glyph.id, shaped.font_size, color)
                            .ok();
                    }
                }
            }
        }
    }

    pub fn paint(
        &self,
        origin: gpui::Point<Pixels>,
        line_height: Pixels,
        align: TextAlign,
        align_width: Option<Pixels>,
        window: &mut Window,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        for (_, x, shaped) in &self.chunks {
            shaped.paint(
                point(origin.x + *x, origin.y),
                line_height,
                align,
                align_width,
                window,
                cx,
            )?;
        }
        Ok(())
    }
}

/// Monaco `useTwoCellFullwidthCharacters` (`splitFullWidthCharacters` and
/// the `mtkfullwidth` parts in `viewLineRenderer.ts`): moves each
/// full-width character's glyph to the middle of a `cell`-wide box and the
/// glyphs after it along. Returns the boxes as (byte range, left edge).
/// Lines with right-to-left glyphs, and characters drawn with several
/// glyphs, are left alone, as Monaco leaves RTL parts and multi code point
/// characters.
/// CSS `letter-spacing`: moves `shaped`'s glyphs apart by `spacing` after
/// each character, and after the last, as browsers do. A character is a
/// cluster of glyphs from one byte offset, so a ligature or a base with its
/// combining marks gets it once. Nothing changes when `spacing` is 0.
pub(crate) fn space_letters(shaped: &mut ShapedLine, spacing: Pixels) {
    if spacing == px(0.) || shaped.runs.iter().all(|run| run.glyphs.is_empty()) {
        return;
    }
    // The glyphs in visual order: (run, glyph, x, byte index).
    let mut glyphs: Vec<(usize, usize, Pixels, usize)> = shaped
        .runs
        .iter()
        .enumerate()
        .flat_map(|(r, run)| {
            run.glyphs
                .iter()
                .enumerate()
                .map(move |(g, glyph)| (r, g, glyph.position.x, glyph.index))
        })
        .collect();
    glyphs.sort_by(|a, b| f32::from(a.2).total_cmp(&f32::from(b.2)));
    let mut runs = shaped.runs.clone();
    let mut shift = px(0.);
    let mut previous = None;
    for (r, g, x, index) in glyphs {
        if previous.is_some_and(|previous| previous != index) {
            shift += spacing;
        }
        previous = Some(index);
        runs[r].glyphs[g].position.x = x + shift;
    }
    let layout = gpui::LineLayout {
        font_size: shaped.font_size,
        width: shaped.width + shift + spacing,
        ascent: shaped.ascent,
        descent: shaped.descent,
        runs,
        len: shaped.len,
    };
    // `ShapedLine` derefs to its `Arc<LineLayout>`.
    **shaped = std::sync::Arc::new(layout);
}

fn fit_full_width_to_cells(shaped: &mut ShapedLine, cell: Pixels) -> Vec<(Range<usize>, Pixels)> {
    use crate::cursor::strings::is_full_width_character;
    let text = shaped.text.clone();
    if !text.chars().any(|ch| is_full_width_character(ch as u32)) {
        return Vec::new();
    }
    // The glyphs in visual order: (run, glyph, x, byte index).
    let mut glyphs: Vec<(usize, usize, Pixels, usize)> = shaped
        .runs
        .iter()
        .enumerate()
        .flat_map(|(r, run)| {
            run.glyphs
                .iter()
                .enumerate()
                .map(move |(g, glyph)| (r, g, glyph.position.x, glyph.index))
        })
        .collect();
    glyphs.sort_by(|a, b| f32::from(a.2).total_cmp(&f32::from(b.2)));
    if glyphs.windows(2).any(|w| w[1].3 < w[0].3) {
        return Vec::new();
    }
    let mut runs = shaped.runs.clone();
    let mut cells = Vec::new();
    let mut shift = px(0.);
    for (k, &(r, g, x, index)) in glyphs.iter().enumerate() {
        let next = glyphs.get(k + 1);
        let next_x = next.map_or(shaped.width, |n| n.2);
        let next_index = next.map_or(text.len(), |n| n.3);
        let ch = text[index..].chars().next();
        let fits = ch.filter(|ch| {
            is_full_width_character(*ch as u32) && next_index == index + ch.len_utf8()
        });
        let position = &mut runs[r].glyphs[g].position.x;
        if let Some(ch) = fits {
            let advance = next_x - x;
            let left = x + shift;
            *position = left + (cell - advance) / 2.;
            cells.push((index..index + ch.len_utf8(), left));
            shift += cell - advance;
        } else {
            *position = x + shift;
        }
    }
    if cells.is_empty() {
        return cells;
    }
    let layout = gpui::LineLayout {
        font_size: shaped.font_size,
        width: shaped.width + shift,
        ascent: shaped.ascent,
        descent: shaped.descent,
        runs,
        len: shaped.len,
    };
    // `ShapedLine` derefs to its `Arc<LineLayout>`.
    **shaped = std::sync::Arc::new(layout);
    cells
}

/// Monaco `ViewLayout._computeContentWidth` when wrapping at the viewport:
/// the widest line, plus the vertical scrollbar's width when a line is
/// wider than the viewport by more than a character and the minimap is on
/// the right. Returned less the vertical scrollbar (the text area's width
/// doesn't include it), so lines that fit the wrapping column leave nothing
/// to scroll.
fn wrapped_content_width(
    max_line_width: Pixels,
    text_width: Pixels,
    vertical_scrollbar_width: Pixels,
    em_width: Pixels,
    minimap_right: bool,
) -> Pixels {
    // Monaco's `layoutInfo.contentWidth` includes the vertical scrollbar.
    let viewport_width = text_width + vertical_scrollbar_width;
    let scroll_width = if minimap_right && max_line_width > viewport_width + em_width {
        max_line_width + vertical_scrollbar_width
    } else {
        max_line_width
    };
    scroll_width - vertical_scrollbar_width
}

/// Monaco `renderOverflowingCharCount`.
pub(crate) fn overflow_size(units: u32) -> String {
    let n = units as f64;
    if units < 1024 {
        format!("{units} chars")
    } else if units < 1024 * 1024 {
        format!("{:.1} KB", n / 1024.)
    } else {
        format!("{:.1} MB", n / 1024. / 1024.)
    }
}

/// The visible columns `ch` takes at `visible_column`, as Monaco's
/// `_renderLine` counts them: a tab to the next tab stop, a full-width
/// character 2, and anything else one per UTF-16 unit (an astral emoji 2).
#[inline]
fn char_visible_columns(ch: char, visible_column: usize, tab_size: usize) -> usize {
    if ch == '\t' {
        tab_size - visible_column % tab_size
    } else if crate::cursor::strings::is_full_width_character(ch as u32) {
        2
    } else {
        ch.len_utf16()
    }
}

/// What to shape for one view line.
#[derive(Clone)]
pub(crate) struct RowSegment {
    pub view_line: u32,
    pub row: u32,
    pub columns: Range<u32>,
    pub start_visible_column: u32,
    pub indent: u32,
    pub is_last_segment: bool,
    /// UTF-16 units past Monaco's `stopRenderingLineAfter`, not shown.
    pub overflow: u32,
    /// The offsets of the row with its injected text on this view line
    /// (see [`SegmentInfo::offsets`](crate::view::view_lines::SegmentInfo)).
    pub offsets: Range<u32>,
}

/// Injected text being laid out: display range, its injection and the
/// byte offset in its content of the part shown (all of it unless it
/// wraps).
type Injected<'a> = (Range<usize>, &'a Injection, usize);

/// Text to inject on a row: UTF-16 column, whether it's `after` a range
/// (else `before` one), the text, and its decoration.
pub(crate) type Injection = (u32, bool, InjectedText, Option<DecorationId>);

/// Tracks the visible column of each view column while a view line's content
/// is walked, recording only boundaries where a character's visible width
/// differs from its UTF-16 width (tabs, wide characters, some emoji). This
/// keeps block selection geometry cheap on ordinary monospace lines.
struct VisibleColumnMap {
    visible: u32,
    view: u32,
    breaks: Vec<(u32, u32)>,
}

impl VisibleColumnMap {
    fn new(indent: u32) -> Self {
        Self {
            visible: indent,
            view: indent,
            breaks: Vec::new(),
        }
    }

    fn push_char(&mut self, ch: char, tab_size: u32) {
        let view_len = ch.len_utf16() as u32;
        let width = if ch == '\t' {
            tab_size - self.visible % tab_size
        } else if crate::cursor::strings::is_full_width_character(ch as u32)
            || crate::cursor::strings::is_emoji_imprecise(ch as u32)
        {
            2
        } else {
            1
        };
        if width != view_len {
            let start = (self.visible, self.view);
            if self.breaks.last() != Some(&start) {
                self.breaks.push(start);
            }
            self.view += view_len;
            self.visible += width;
            let end = (self.visible, self.view);
            if self.breaks.last() != Some(&end) {
                self.breaks.push(end);
            }
        } else {
            self.view += view_len;
            self.visible += width;
        }
    }
}

/// Shapes one view line. `highlights` are styled spans in row-relative byte
/// offsets, sorted and non-overlapping. `marked` is an IME composition range
/// in UTF-16 columns of the row, drawn underlined 1px, with the IME's
/// selected part (its active clause) 2px (Monaco
/// `edit-context-composition-secondary` / `-primary`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn layout_segment<'a>(
    full: &str,
    segment: &RowSegment,
    tab_size: u32,
    metrics: &TextMetrics,
    color: Hsla,
    highlights: &[(Range<usize>, TokenStyle)],
    fonts: &[(Range<usize>, DecorationFont)],
    injections: &'a [Injection],
    marked: Option<(Range<u32>, Option<Range<u32>>, Hsla)>,
    window: &mut Window,
) -> LineLayout {
    let byte_start = utf16_to_byte(full, segment.columns.start);
    let byte_end = utf16_to_byte(full, segment.columns.end);
    let line = &full[byte_start..byte_end];
    let tab_size = tab_size.max(1) as usize;
    let mut display = String::with_capacity(line.len());
    let mut display_index = Vec::with_capacity(line.len() + 1);
    // Only lines showing injected text (not just the overflow chip) need
    // their own view column index.
    let has_injected = injections.len() > usize::from(segment.overflow > 0);
    let mut view_index = Vec::with_capacity(if has_injected { line.len() + 1 } else { 0 });
    // (row byte offset, display offset) for each char start.
    let mut char_starts = Vec::with_capacity(line.len());
    let mut visible_column = segment.start_visible_column as usize;
    let mut visible_map = VisibleColumnMap::new(segment.indent);
    // (display range, injection, byte offset of the shown part in its
    // content) of injected text.
    let mut injected: Vec<Injected> = Vec::new();
    // Display ranges of control characters (Monaco `mtkcontrol`).
    let mut controls: Vec<Range<usize>> = Vec::new();
    // The overflow chip ("Show more") is the last injection, and isn't in
    // the view columns.
    let chip = (segment.overflow > 0).then(|| injections.len().saturating_sub(1));
    // Where each injection starts in the row with its injected text (Monaco's
    // offsets in input with injections), in display order.
    let mut injection_starts = Vec::with_capacity(injections.len());
    let mut injected_before = 0;
    for (ix, (column, _, text, _)) in injections.iter().enumerate() {
        injection_starts.push(column + injected_before);
        if chip != Some(ix) {
            injected_before += text.content.encode_utf16().count() as u32;
        }
    }
    // Injected text is clipped to the view line's offsets when the row
    // wraps (it may wrap mid-text).
    let whole_row = segment.offsets.start == 0 && segment.is_last_segment;
    let shown = if whole_row {
        0..u32::MAX
    } else {
        segment.offsets.clone()
    };
    let mut injection_ix = 0;
    let mut chip_start = None;
    // Emits the injections at `column` (in display order: `after` ones
    // first) shown on this view line and returns where the column itself
    // displays: before `after` text (it ends a decorated range) or after
    // `before` text (it starts one).
    let mut inject_at = |column: u32,
                         injection_ix: &mut usize,
                         display: &mut String,
                         view_index: &mut Vec<usize>,
                         visible_column: &mut usize,
                         visible_map: &mut VisibleColumnMap,
                         injected: &mut Vec<Injected<'a>>|
     -> usize {
        let position_before = display.len();
        let mut has_after = false;
        while *injection_ix < injections.len() && injections[*injection_ix].0 <= column {
            let ix = *injection_ix;
            *injection_ix += 1;
            let injection = &injections[ix];
            let (at, after, text, _) = injection;
            if *at != column {
                continue;
            }
            if chip == Some(ix) {
                chip_start = Some(display.len());
                let start = display.len();
                display.push_str(&text.content);
                injected.push((start..display.len(), injection, 0));
                has_after = true;
                continue;
            }
            let start = injection_starts[ix];
            let len = text.content.encode_utf16().count() as u32;
            let from = start.max(shown.start);
            let to = (start + len).min(shown.end);
            let empty_here = len == 0 && shown.contains(&start)
                || len == 0 && start == shown.end && segment.is_last_segment;
            if from >= to && !empty_here {
                continue;
            }
            let (from, to) = if from >= to {
                (start, start)
            } else {
                (from, to)
            };
            let content = &text.content;
            let byte_from = utf16_to_byte(content, from - start);
            let byte_to = utf16_to_byte(content, to - start);
            has_after |= *after;
            let display_start = display.len();
            for (byte, ch) in content[byte_from..byte_to].char_indices() {
                for _ in 0..ch.len_utf16() {
                    view_index.push(display_start + byte);
                }
                *visible_column += char_visible_columns(ch, *visible_column, tab_size);
                visible_map.push_char(ch, tab_size as u32);
            }
            display.push_str(&content[byte_from..byte_to]);
            injected.push((display_start..display.len(), injection, byte_from));
        }
        if has_after {
            position_before
        } else {
            display.len()
        }
    };
    let mut column = segment.columns.start;
    for (byte, ch) in line.char_indices() {
        // Most characters have no injected text before them.
        let position = if injections
            .get(injection_ix)
            .is_some_and(|(at, ..)| *at <= column)
        {
            inject_at(
                column,
                &mut injection_ix,
                &mut display,
                &mut view_index,
                &mut visible_column,
                &mut visible_map,
                &mut injected,
            )
        } else {
            display.len()
        };
        visible_map.push_char(ch, tab_size as u32);
        column += ch.len_utf16() as u32;
        display_index.push(position);
        for _ in 1..ch.len_utf16() {
            display_index.push(display.len());
        }
        if has_injected {
            for _ in 0..ch.len_utf16() {
                view_index.push(display.len());
            }
        }
        char_starts.push((byte_start + byte, display.len()));
        if ch == '\t' {
            let spaces = tab_size - visible_column % tab_size;
            display.extend(std::iter::repeat_n(' ', spaces));
            visible_column += spaces;
        } else if let Some(substitute) = substitute(ch, metrics.render_control_characters) {
            // Monaco `renderControlCharacters`: `\u{7}` shows as `␇` and
            // U+202E as `[U+202E]`, in `mtkcontrol` style.
            let start = display.len();
            match substitute {
                Substitute::Picture(picture) => display.push(picture),
                Substitute::Hex(code) => {
                    use std::fmt::Write as _;
                    write!(display, "[U+{code:04X}]").ok();
                }
                Substitute::Replacement => display.push('\u{fffd}'),
            }
            if substitute != Substitute::Replacement {
                controls.push(start..display.len());
            }
            visible_column += substitute.columns();
        } else {
            display.push(ch);
            visible_column += char_visible_columns(ch, visible_column, tab_size);
        }
    }
    let end_position = inject_at(
        column,
        &mut injection_ix,
        &mut display,
        &mut view_index,
        &mut visible_column,
        &mut visible_map,
        &mut injected,
    );
    display_index.push(end_position);
    if has_injected {
        view_index.push(chip_start.unwrap_or(display.len()));
    }
    let display_len = display.len();
    let to_display = |byte: usize| -> usize {
        if byte >= byte_end {
            return display_len;
        }
        if byte <= byte_start {
            return 0;
        }
        let ix = char_starts.partition_point(|&(b, _)| b < byte);
        char_starts.get(ix).map_or(display_len, |&(_, d)| d)
    };
    let column_to_display = |column: u32| -> usize {
        let column = column.clamp(segment.columns.start, segment.columns.end);
        display_index[((column - segment.columns.start) as usize).min(display_index.len() - 1)]
    };

    let marked_display = marked.as_ref().and_then(|(range, _, underline)| {
        let start = column_to_display(range.start);
        let end = column_to_display(range.end);
        (end > start).then_some((start..end, *underline))
    });
    let active_display = marked.as_ref().and_then(|(_, active, _)| {
        let active = active.as_ref()?;
        let start = column_to_display(active.start);
        let end = column_to_display(active.end);
        (end > start).then_some(start..end)
    });
    let styled: Vec<(Range<usize>, TokenStyle)> = highlights
        .iter()
        .map(|(range, style)| (to_display(range.start)..to_display(range.end), *style))
        .filter(|(range, _)| !range.is_empty())
        .collect();
    let fonts: Vec<(Range<usize>, &DecorationFont)> = fonts
        .iter()
        .map(|(range, font)| (to_display(range.start)..to_display(range.end), font))
        .filter(|(range, _)| !range.is_empty())
        .collect();
    let mut bounds = vec![0, display_len];
    for (range, _) in &styled {
        bounds.extend([range.start, range.end]);
    }
    for (range, _) in &fonts {
        bounds.extend([range.start, range.end]);
    }
    for (range, (_, _, text, _), content_start) in &injected {
        bounds.extend([range.start, range.end]);
        // Monaco's injected text `tokens`.
        for (token, _) in text.tokens.iter().flat_map(|tokens| tokens.iter()) {
            let at = |offset: usize| {
                (range.start + offset.saturating_sub(*content_start)).clamp(range.start, range.end)
            };
            bounds.extend([at(token.start), at(token.end)]);
        }
    }
    for range in &controls {
        bounds.extend([range.start, range.end]);
    }
    if let Some((range, _)) = &marked_display {
        bounds.extend([range.start, range.end]);
    }
    if let Some(range) = &active_display {
        bounds.extend([range.start, range.end]);
    }
    bounds.sort_unstable();
    bounds.dedup();

    let mut runs = Vec::new();
    let mut span_ix = 0;
    for pair in bounds.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end || end > display_len {
            continue;
        }
        while span_ix < styled.len() && styled[span_ix].0.end <= start {
            span_ix += 1;
        }
        let injected_at = injected
            .iter()
            .find(|(range, _, _)| range.start <= start && end <= range.end);
        let injected_text = injected_at.map(|(_, (_, _, text, _), _)| text);
        let style = injected_at
            .map(|(range, (_, _, text, _), content_start)| {
                let from = content_start + start - range.start;
                injected_text_style(text, from..from + end - start)
            })
            .or_else(|| {
                styled
                    .get(span_ix)
                    .filter(|(range, _)| range.start <= start)
                    .map(|(_, style)| *style)
            })
            .unwrap_or_default();
        let mut font = metrics.font.clone();
        if let Some(family) = injected_text.and_then(|text| text.font_family.clone()) {
            font.family = family;
        }
        // A decoration's font (Monaco `fontFamily`, `fontWeight`,
        // `fontStyle`); token styles' bold and italic still apply.
        if injected_text.is_none()
            && let Some((_, decoration_font)) = fonts
                .iter()
                .rev()
                .find(|(range, _)| range.start <= start && end <= range.end)
        {
            if let Some(family) = &decoration_font.family {
                font.family = family.clone();
            }
            if let Some(weight) = decoration_font.weight {
                font.weight = weight;
            }
            if let Some(style) = decoration_font.style {
                font.style = style;
            }
        }
        if style.bold {
            font.weight = FontWeight::BOLD;
        }
        if style.italic {
            font.style = FontStyle::Italic;
        }
        let mut foreground = style.foreground.unwrap_or(color);
        if let Some(opacity) = style.opacity {
            foreground.a *= opacity;
        }
        // Monaco `.mtkcontrol`: white on dark red, replacing the token's
        // class.
        let is_control = injected_text.is_none()
            && controls
                .iter()
                .any(|range| range.start <= start && end <= range.end);
        if is_control {
            font = metrics.font.clone();
            foreground = CONTROL_CHARACTER_FOREGROUND;
        }
        let mut text_run = run(end - start, &font, foreground);
        let is_marked = marked_display
            .as_ref()
            .is_some_and(|(range, _)| range.start <= start && end <= range.end);
        if is_marked || style.underline {
            text_run.underline = Some(UnderlineStyle {
                color: Some(
                    marked_display
                        .as_ref()
                        .filter(|_| is_marked)
                        .map_or(text_run.color, |(_, underline)| *underline),
                ),
                thickness: if is_marked
                    && active_display
                        .as_ref()
                        .is_some_and(|range| range.start <= start && end <= range.end)
                {
                    px(2.)
                } else {
                    px(1.)
                },
                wavy: false,
            });
        }
        if let Some(underline) = injected_text.and_then(|text| text.underline) {
            text_run.underline = Some(UnderlineStyle {
                color: Some(underline.color),
                thickness: px(1.),
                wavy: underline.wavy,
            });
        }
        if style.strikethrough {
            text_run.strikethrough = Some(gpui::StrikethroughStyle {
                thickness: px(1.),
                color: Some(text_run.color),
            });
        }
        runs.push(text_run);
    }
    color_blank_runs_like_neighbors(&display, &mut runs);
    // Injected text in its own font size, or with room around it, is
    // shaped on its own.
    // An injected text's box, less its sides where it wraps.
    let text_box = |(range, (_, _, text, _), content_start): &Injected| {
        text.text_box.map(|mut text_box| {
            if *content_start > 0 {
                text_box.margin.0 = px(0.);
                text_box.padding.0 = px(0.);
                text_box.corner_radius.0 = px(0.);
            }
            if content_start + range.len() < text.content.len() {
                text_box.margin.1 = px(0.);
                text_box.padding.1 = px(0.);
                text_box.corner_radius.1 = px(0.);
            }
            text_box
        })
    };
    let mut boxes: Vec<ShapeBox> = injected
        .iter()
        .filter_map(|shown| {
            let (range, (_, _, text, _), _) = shown;
            let size = text.font_size.filter(|size| *size != metrics.font_size);
            let (lead, trail) = text_box(shown).map_or((px(0.), px(0.)), |b| {
                (b.margin.0 + b.padding.0, b.padding.1 + b.margin.1)
            });
            (!range.is_empty() && (size.is_some() || lead > px(0.) || trail > px(0.))).then(|| {
                ShapeBox {
                    range: range.clone(),
                    size,
                    lead,
                    trail,
                }
            })
        })
        .collect();
    // Decorated text in another font size (Monaco `fontSize`) is shaped on
    // its own, and centered on the line, as injected text in its own size
    // is. The last decoration's font wins, as for the family.
    if fonts.iter().any(|(_, font)| font.size.is_some()) {
        let mut sized: Vec<ShapeBox> = Vec::new();
        for pair in bounds.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            if start >= end
                || end > display_len
                || injected
                    .iter()
                    .any(|(range, _, _)| range.start <= start && end <= range.end)
            {
                continue;
            }
            let Some(size) = fonts
                .iter()
                .rev()
                .find(|(range, _)| range.start <= start && end <= range.end)
                .and_then(|(_, font)| font.size)
                .filter(|size| *size != metrics.font_size)
            else {
                continue;
            };
            match sized.last_mut() {
                Some(last) if last.range.end == start && last.size == Some(size) => {
                    last.range.end = end
                }
                _ => sized.push(ShapeBox {
                    range: start..end,
                    size: Some(size),
                    lead: px(0.),
                    trail: px(0.),
                }),
            }
        }
        boxes.extend(sized);
    }
    let shaped = ChunkedLine::shape(
        display,
        metrics.font_size,
        metrics.letter_spacing,
        metrics.full_width_cell,
        &boxes,
        &runs,
        window,
    );
    LineLayout {
        view_line: segment.view_line,
        row: segment.row,
        columns: segment.columns.clone(),
        is_last_segment: segment.is_last_segment,
        overflow: segment.overflow,
        visible_columns: visible_map.visible,
        visible_breaks: visible_map.breaks,
        indent_x: metrics.space_width * segment.indent as f32,
        shaped,
        display_index,
        controls,
        injected: injected
            .iter()
            .map(|shown| {
                let (range, injection, _) = shown;
                let (_, _, text, decoration) = injection;
                InjectedLayout {
                    attached_data: text.attached_data.clone(),
                    range: range.clone(),
                    background: text.background,
                    swatch: text.swatch,
                    text_box: text_box(shown),
                    decoration: *decoration,
                    // The overflow chip is always the last injection.
                    chip: segment.overflow > 0
                        && injections
                            .last()
                            .is_some_and(|last| std::ptr::eq(last, *injection)),
                }
            })
            .collect(),
        view_start: segment.indent,
        view_index,
    }
}

/// The byte offset in `line` (a row's text) of UTF-16 `column`, as
/// [`Rope::point_utf16_to_offset`] finds it: a column inside a surrogate pair
/// is the pair's start, and columns past the end are the end.
/// The start of `row` (byte range `line_range`) through UTF-16 column
/// `end_column` and a char past it: what column lookups up to
/// `end_column` see of the whole line, without reading the rest of a long
/// one.
fn line_prefix(rope: &Rope, row: u32, line_range: Range<usize>, end_column: u32) -> String {
    // A line no longer in bytes than `end_column` has no more UTF-16
    // units either: all of it, without seeking to the column.
    if line_range.len() <= end_column as usize {
        return rope.chunks_in_range(line_range).collect();
    }
    let past = rope.point_utf16_to_offset(PointUtf16::new(row, end_column.saturating_add(1)));
    let end = rope
        .clip_offset(past + 1, text::Bias::Right)
        .min(line_range.end);
    rope.chunks_in_range(line_range.start..end.max(line_range.start))
        .collect()
}

fn utf16_column_to_byte(line: &str, column: u32) -> usize {
    let mut units = 0u32;
    for (ix, ch) in line.char_indices() {
        units += ch.len_utf16() as u32;
        if units > column {
            return ix;
        }
    }
    line.len()
}

/// Monaco's `ghost-text-hidden` (`opacity: 0; font-size: 0`): `segment`
/// shown only up to UTF-16 column `from` of its row, as the end of the row
/// it holds `from`'s injected text; a later segment shows nothing. `None`
/// leaves a segment before `from` as it is.
pub(crate) fn hide_segment_from(segment: &RowSegment, from: u32) -> Option<RowSegment> {
    let holds = segment.columns.start <= from
        && (from < segment.columns.end || (from == segment.columns.end && segment.is_last_segment));
    if holds {
        return Some(RowSegment {
            columns: segment.columns.start..from,
            is_last_segment: true,
            overflow: 0,
            ..segment.clone()
        });
    }
    (segment.columns.start > from).then(|| RowSegment {
        columns: segment.columns.start..segment.columns.start,
        is_last_segment: false,
        overflow: 0,
        ..segment.clone()
    })
}

/// The marks a marker draws besides its squiggle, between `left` and
/// `right` above `bottom`, clipped to them as CSS clips a background:
/// Monaco `squiggly-hint`'s three dots (`editorHint.foreground`, a 12×3
/// SVG at the bottom left) and dotted `editorHint.border` (2px), for an
/// `untagged` hint; and in high contrast `squiggly-error`, `-warning` and
/// `-info`'s `4px double` `editorError.border` and the like.
pub(crate) fn marker_marks_for(
    severity: crate::MarkerSeverity,
    untagged: bool,
    (left, right): (Pixels, Pixels),
    bottom: Pixels,
    colors: &EditorColors,
) -> Vec<(Bounds<Pixels>, Hsla, Pixels)> {
    let mut marks = Vec::new();
    // Round dots `diameter` wide, `step` apart from `left`, at most `count`.
    let mut dots = |top: Pixels, diameter: Pixels, step: Pixels, count: usize, color: Hsla| {
        let mut x = left;
        for _ in 0..count {
            if x >= right {
                break;
            }
            let width = diameter.min(right - x);
            marks.push((
                Bounds::new(point(x, top), size(width, diameter)),
                color,
                diameter / 2.,
            ));
            x += step;
        }
    };
    if severity == crate::MarkerSeverity::Hint {
        if !untagged {
            return marks;
        }
        // `<circle cx="1|5|9" cy="1" r="1"/>` in a box 3px high.
        if let Some(color) = colors.editor_hint_foreground {
            dots(bottom - px(3.), px(2.), px(4.), 3, color);
        }
        // `border-bottom: 2px dotted`.
        if let Some(color) = colors.editor_hint_border {
            dots(bottom - px(2.), px(2.), px(4.), usize::MAX, color);
        }
        return marks;
    }
    // `border-bottom: 4px double`: two 1px lines 2px apart.
    if let Some(color) = colors.marker_border(severity)
        && right > left
    {
        for top in [bottom - px(4.), bottom - px(1.)] {
            marks.push((
                Bounds::new(point(left, top), size(right - left, px(1.))),
                color,
                px(0.),
            ));
        }
    }
    marks
}

/// Monaco `_renderNormalDecoration` with `showIfCollapsed`: a range
/// narrower than a typical (half-width) character is widened to that,
/// around its center (rounded, and not left of the line's start).
pub(crate) fn widen_collapsed(from: Pixels, to: Pixels, half_width: Pixels) -> (Pixels, Pixels) {
    // A character a float's error narrower (shaped advances against the
    // measured `em_width`) isn't moved.
    if to - from >= half_width - px(0.01) {
        return (from, to);
    }
    let center = ((from + to) / 2.).round();
    let from = (center - half_width / 2.).round().max(px(0.));
    (from, from + half_width)
}

/// Monaco `_renderNormalDecoration` on one view line: the x range a
/// decoration that isn't whole-line paints, from its text's x range there.
/// `continues` says the range goes on past this line's end, `ends_row`
/// that the view line is the last of its model line, `line_end` is the
/// x of the line's right edge and `half_width` a typical character's width.
pub(crate) fn normal_decoration_range(
    (from, mut to): (Pixels, Pixels),
    options: &crate::decorations::DecorationOptions,
    continues: bool,
    ends_row: bool,
    line_end: Pixels,
    half_width: Pixels,
) -> (Pixels, Pixels) {
    // Monaco `linesVisibleRangesForRange` with `includeNewLines`: the line
    // break, half a character wide, at the end of each model line.
    if options.include_new_lines && continues && ends_row {
        to += half_width;
    }
    let (from, mut to) = if options.show_if_collapsed {
        widen_collapsed(from, to, half_width)
    } else {
        (from, to)
    };
    // Monaco `shouldFillLineOnLineBreak`: a range going on past the line
    // break fills to the line's end.
    if options.should_fill_line_on_line_break && continues {
        to = to.max(line_end);
    }
    (from, to.max(from + options.min_width))
}

/// Monaco `_renderNormalDecorations`: with `showIfCollapsed`, a range
/// that isn't whole-line and ends at the start of a later line ends at the
/// end of the line before (`line_len` gives a row's length).
fn collapsed_end(
    start: PointUtf16,
    end: PointUtf16,
    options: &crate::decorations::DecorationOptions,
    line_len: impl Fn(u32) -> u32,
) -> PointUtf16 {
    if options.show_if_collapsed && !options.is_whole_line && end.column == 0 && end.row > start.row
    {
        PointUtf16::new(end.row - 1, line_len(end.row - 1))
    } else {
        end
    }
}

/// Whether two decorations paint the same in the decorations overlay, as
/// two of Monaco's with one `className` (and `showIfCollapsed`) do, so
/// touching ones merge. `faded` says each is a selection highlight shown
/// faded (a class name of its own in Monaco).
fn same_overlay_class(
    a: &crate::decorations::Decoration,
    b: &crate::decorations::Decoration,
    faded: impl Fn(&crate::decorations::Decoration) -> bool,
) -> bool {
    let (x, y) = (&*a.options, &*b.options);
    (std::sync::Arc::ptr_eq(&a.options, &b.options)
        || x.background == y.background
            && x.border == y.border
            && x.border_style == y.border_style
            && x.border_width == y.border_width
            && x.outline == y.outline
            && x.underline == y.underline
            && x.severity == y.severity
            && x.unnecessary == y.unnecessary
            && x.deprecated == y.deprecated
            && x.left_border == y.left_border
            && x.show_if_collapsed == y.show_if_collapsed
            && x.include_new_lines == y.include_new_lines
            && x.should_fill_line_on_line_break == y.should_fill_line_on_line_break
            && x.min_width == y.min_width)
        && faded(a) == faded(b)
}

/// Monaco `_renderNormalDecorations`: the range each decoration's part in
/// the decorations overlay (background, border, outline and squiggle)
/// paints, in model points, after [`collapsed_end`]. A decoration that
/// isn't whole-line, touching or overlapping an earlier one of the same
/// z-index that paints the same ([`same_overlay_class`]), merges into it
/// (Monaco `Range.areIntersectingOrTouching`) and paints nothing itself
/// (`None`). `points` is in z-index and start order.
fn overlay_ranges(
    points: &[(PointUtf16, PointUtf16, &crate::decorations::Decoration)],
    line_len: impl Fn(u32) -> u32,
    faded: impl Fn(&crate::decorations::Decoration) -> bool + Copy,
) -> Vec<Option<(PointUtf16, PointUtf16)>> {
    let mut ranges: Vec<Option<(PointUtf16, PointUtf16)>> = Vec::with_capacity(points.len());
    // The merged ranges (indices into `ranges`) of the current z-index a
    // later decoration may still touch.
    let mut open: Vec<usize> = Vec::new();
    let mut open_z = None;
    for (start, end, decoration) in points {
        let options = &decoration.options;
        let end = collapsed_end(*start, *end, options, &line_len);
        if options.is_whole_line {
            ranges.push(Some((*start, end)));
            continue;
        }
        if open_z != Some(options.z_index) {
            open.clear();
            open_z = Some(options.z_index);
        }
        open.retain(|&ix| ranges[ix].is_some_and(|(_, open_end)| open_end >= *start));
        let into = open
            .iter()
            .copied()
            .find(|&ix| same_overlay_class(points[ix].2, decoration, faded));
        match into.and_then(|ix| ranges[ix].as_mut()) {
            Some((_, merged_end)) => {
                *merged_end = (*merged_end).max(end);
                ranges.push(None);
            }
            None => {
                open.push(ranges.len());
                ranges.push(Some((*start, end)));
            }
        }
    }
    ranges
}

#[cfg(test)]
thread_local! {
    /// The last frame's decoration quads, in paint order.
    pub(crate) static DECORATION_QUADS: std::cell::RefCell<Vec<DecorationQuad>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The style of bytes `range` of injected `text`: the token there (Monaco's
/// injected text `tokens`), else the text's style.
pub(crate) fn injected_text_style(text: &InjectedText, range: Range<usize>) -> TokenStyle {
    text.tokens
        .iter()
        .flat_map(|tokens| tokens.iter())
        .find(|(token, _)| token.start <= range.start && range.end <= token.end)
        .map_or(text.style, |(_, style)| *style)
}

/// The segment shown on `view_line`.
pub(crate) fn row_segment(view_lines: &ViewLines, view_line: u32) -> RowSegment {
    let ViewLine { row, segment } = view_lines.view_line(view_line);
    let info = view_lines.segment_info(ViewLine { row, segment });
    RowSegment {
        view_line,
        row,
        columns: info.columns,
        start_visible_column: info.start_visible_column,
        indent: info.indent,
        is_last_segment: info.is_last,
        overflow: 0,
        offsets: info.offsets,
    }
}

/// A decoration's font over part of a row (Monaco's `fontFamily`,
/// `fontWeight` and `fontStyle` decoration options), in row-relative bytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DecorationFont {
    pub family: Option<SharedString>,
    pub size: Option<Pixels>,
    pub weight: Option<FontWeight>,
    pub style: Option<FontStyle>,
}

/// A row's text styles, injected text and fonts from its decorations (see
/// [`decoration_styles_and_injections`]).
pub(crate) type RowDecorations = (
    Vec<(Range<usize>, TokenStyle)>,
    Vec<Injection>,
    Vec<(Range<usize>, DecorationFont)>,
);

/// Row `row`'s inline decorations (Monaco `LineDecoration`s): the bracket
/// pair colors and decoration text styles over the syntax colors, in
/// row-relative bytes, the injected text before and after decorated
/// ranges, by column (see [`row_injections`]), and the decorations' fonts.
/// `line_range` is the row's byte range.
pub(crate) fn decoration_styles_and_injections(
    row: u32,
    line_range: Range<usize>,
    bracket_colors: &[(Range<usize>, Hsla)],
    decoration_points: &[(PointUtf16, PointUtf16, &crate::decorations::Decoration)],
    options: &EditorOptions,
    colors: &EditorColors,
) -> RowDecorations {
    let mut decoration_styles: Vec<(Range<usize>, TokenStyle)> = bracket_colors
        .iter()
        .filter(|(range, _)| line_range.start <= range.start && range.end <= line_range.end)
        .map(|(range, color)| {
            (
                range.start - line_range.start..range.end - line_range.start,
                TokenStyle {
                    foreground: Some(*color),
                    ..Default::default()
                },
            )
        })
        .collect();
    let mut fonts = Vec::new();
    let mut injections = Vec::new();
    for (start, end, decoration) in decoration_points {
        if start.row > row || end.row < row {
            continue;
        }
        push_injections(row, *start, *end, decoration, &mut injections);
        let decoration_options = &decoration.options;
        let row_range = || {
            let from = if start.row == row {
                decoration.range.start - line_range.start
            } else {
                0
            };
            let to = if end.row == row {
                decoration.range.end - line_range.start
            } else {
                line_range.len()
            };
            from..to
        };
        // Monaco's `fontFamily`, `fontSize`, `fontWeight` and `fontStyle`.
        if decoration_options.has_font() {
            let range = row_range();
            if !range.is_empty() {
                fonts.push((
                    range,
                    DecorationFont {
                        family: decoration_options.font_family.clone(),
                        size: decoration_options.font_size,
                        weight: decoration_options.font_weight,
                        style: decoration_options.font_style,
                    },
                ));
            }
        }
        // Monaco's tag classes, when the editor shows them.
        let tag_style = TokenStyle {
            opacity: (decoration_options.unnecessary && options.show_unused)
                .then_some(colors.unnecessary_code_opacity.a),
            strikethrough: decoration_options.deprecated && options.show_deprecated,
            ..Default::default()
        };
        let style = match (decoration_options.text, tag_style == TokenStyle::default()) {
            (Some(style), true) => Some(style),
            (Some(style), false) => Some(TokenStyle {
                opacity: tag_style.opacity,
                strikethrough: style.strikethrough || tag_style.strikethrough,
                ..style
            }),
            (None, false) => Some(tag_style),
            (None, true) => None,
        };
        if let Some(style) = style {
            let range = row_range();
            if !range.is_empty() {
                decoration_styles.push((range, style));
            }
        }
    }
    injections.sort_by_key(|(column, after, _, _)| (*column, !*after));
    (decoration_styles, injections, fonts)
}

/// The injected text on row `row` (Monaco `LineInjectedText.fromDecorations`),
/// in display order: by column, a decoration's `before` text at its start
/// and `after` text at its end, on an empty range only with
/// `show_if_collapsed`. At one column `after` texts come first (they end a
/// decorated range), then `before` ones.
#[cfg(test)]
pub(crate) fn row_injections(
    row: u32,
    decoration_points: &[(PointUtf16, PointUtf16, &crate::decorations::Decoration)],
) -> Vec<Injection> {
    let mut injections = Vec::new();
    for (start, end, decoration) in decoration_points {
        if start.row <= row && row <= end.row {
            push_injections(row, *start, *end, decoration, &mut injections);
        }
    }
    injections.sort_by_key(|(column, after, _, _)| (*column, !*after));
    injections
}

/// Adds `decoration`'s injected text on `row` (see [`row_injections`]),
/// unsorted.
fn push_injections(
    row: u32,
    start: PointUtf16,
    end: PointUtf16,
    decoration: &crate::decorations::Decoration,
    injections: &mut Vec<Injection>,
) {
    let options = &decoration.options;
    if (options.before.is_none() && options.after.is_none())
        || !options.shows_injected_text(&decoration.range)
    {
        return;
    }
    if let Some(before) = &options.before
        && start.row == row
    {
        injections.push((start.column, false, before.clone(), Some(decoration.id)));
    }
    if let Some(after) = &options.after
        && end.row == row
    {
        injections.push((end.column, true, after.clone(), Some(decoration.id)));
    }
}

/// Highlight spans for byte `range` of the current text, using the model's
/// latest (possibly older) syntax state mapped through the edits since.
pub(crate) fn current_highlights(
    model: &crate::model::TextModel,
    theme: &Theme,
    range: Range<usize>,
) -> Vec<(Range<usize>, TokenStyle)> {
    HighlightSource::new(model).map_or_else(Vec::new, |source| source.highlights(theme, range))
}

/// The syntax highlights last read for a range of a parse state, so frames
/// that show the same lines of the same parse (cursor blinks, hovers, a
/// keystroke drawn before the reparse it starts finishes) don't query the
/// syntax tree again.
#[derive(Default)]
pub(crate) struct HighlightQueryCache {
    last: Option<HighlightQuery>,
    /// Reads replaced by a newer one, to drop off the main thread: one may
    /// hold the last reference to an old parse, and freeing a big file's
    /// syntax tree takes milliseconds.
    retired: Vec<HighlightQuery>,
}

impl HighlightQueryCache {
    /// Drops the replaced reads on the background executor.
    pub(crate) fn drop_retired(&mut self, cx: &App) {
        if !self.retired.is_empty() {
            let retired = std::mem::take(&mut self.retired);
            cx.background_executor()
                .spawn(async move { drop(retired) })
                .detach();
        }
    }
}

/// Spans read from a parse state.
struct HighlightQuery {
    state: syntax::HighlightState,
    /// The range read, in the state's text.
    range: Range<usize>,
    /// Monaco `maxTokenizationLineLength` (longer lines aren't read).
    max_line_length: u32,
    spans: std::sync::Arc<[syntax::HighlightSpan]>,
}

/// Monaco's `inline-selected-text` color: selected text is drawn in
/// `editor.selectionForeground` only in high-contrast themes (`ViewLine`
/// adds the decoration when `isHighContrast`), and not when it's
/// transparent.
pub(crate) fn inline_selected_text_color(theme: &Theme) -> Option<Hsla> {
    theme
        .colors
        .selection_foreground
        .filter(|color| theme.high_contrast && color.a > 0.)
}

impl CodeEditor {
    /// The highlights of model `row` drawn on its sticky scroll line, by
    /// byte range in the row: the syntax highlights with the semantic
    /// tokens on top, as on the row itself (Monaco's sticky lines render
    /// the model's line tokens, `getViewLineRenderingData`).
    pub(crate) fn sticky_row_highlights(
        &self,
        row: u32,
        cx: &App,
    ) -> Vec<(Range<usize>, TokenStyle)> {
        let model = self.model().read(cx);
        let line_range = model.buffer().rope().line_range(row);
        let highlights = current_highlights(model, &self.theme, line_range.clone());
        self.merge_semantic_tokens(highlights, line_range.clone(), cx)
            .into_iter()
            .map(|(range, style)| {
                (
                    range.start.max(line_range.start) - line_range.start
                        ..range.end.min(line_range.end) - line_range.start,
                    style,
                )
            })
            .filter(|(range, _)| range.start < range.end)
            .collect()
    }

    /// The text colors of model `row`'s sticky scroll line (before
    /// decorations), by byte range in the row; for tests.
    #[doc(hidden)]
    pub fn sticky_row_colors_for_tests(&self, row: u32, cx: &App) -> Vec<(Range<usize>, Hsla)> {
        self.sticky_row_highlights(row, cx)
            .into_iter()
            .filter_map(|(range, style)| Some((range, style.foreground?)))
            .collect()
    }
}

/// The latest highlights of a model, detached from it so they can be read on
/// a background thread.
pub(crate) struct HighlightSource {
    syntax: crate::model::SyntaxSnapshot,
    /// Edits since `syntax` was parsed, if any.
    patch: Option<text::Patch>,
    /// Monaco `maxTokenizationLineLength`.
    max_line_length: u32,
    /// How `syntax` differs from the parse before it.
    change: Option<std::sync::Arc<crate::model::ParseChange>>,
}

impl HighlightSource {
    pub(crate) fn new(model: &crate::model::TextModel) -> Option<Self> {
        let syntax = model.syntax_snapshot()?;
        let buffer = model.buffer();
        let patch = (syntax.text.version() != buffer.version())
            .then(|| buffer.edits_since(syntax.text.version()));
        Some(Self {
            syntax,
            patch,
            max_line_length: model.tokenization_line_limit(),
            change: model.parse_change(),
        })
    }

    /// Styled spans in `range` of the current text, with the parsed
    /// highlights shifted through any newer edits.
    pub(crate) fn highlights(
        &self,
        theme: &Theme,
        range: Range<usize>,
    ) -> Vec<(Range<usize>, TokenStyle)> {
        self.highlights_cached(theme, range, None)
    }

    /// [`HighlightSource::highlights`], reading the parse state's spans
    /// from `cache` when it has them for the same range, and keeping them
    /// there.
    pub(crate) fn highlights_cached(
        &self,
        theme: &Theme,
        range: Range<usize>,
        cache: Option<&mut HighlightQueryCache>,
    ) -> Vec<(Range<usize>, TokenStyle)> {
        let syntax = &self.syntax;
        let old_range = match &self.patch {
            None => range,
            Some(patch) => {
                let inverse = patch.invert();
                inverse.transform_offset(range.start, text::Bias::Left)
                    ..inverse.transform_offset(range.end, text::Bias::Right)
            }
        };
        // Monaco's tokens carry their language (`keyword.json`): a span's is
        // the deepest visible injection at its start, else the root's.
        let tree = syntax.state.syntax();
        let root = tree
            .and_then(|tree| tree.root())
            .map(|layer| &*layer.language.id);
        let injections: Vec<_> = tree
            .map(|tree| {
                tree.layers()
                    .iter()
                    .filter(|layer| {
                        layer.depth > 0
                            && !layer.language.hidden
                            && layer
                                .ranges
                                .iter()
                                .any(|r| r.start <= old_range.end && old_range.start <= r.end)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let style = |span: &syntax::HighlightSpan| {
            let offset = span.range.start;
            let language = injections
                .iter()
                .filter(|layer| {
                    layer
                        .ranges
                        .iter()
                        .any(|r| r.start <= offset && offset < r.end)
                })
                .max_by_key(|layer| layer.depth)
                .map(|layer| &*layer.language.id)
                .or(root);
            theme.style_for_language(span.highlight, language)
        };
        // Monaco `maxTokenizationLineLength`: long lines stay plain, and
        // aren't even queried.
        let query = |old_range: Range<usize>| -> Vec<syntax::HighlightSpan> {
            crate::model::tokenized_ranges(syntax.text.rope(), old_range, self.max_line_length)
                .into_iter()
                .flat_map(|old_range| {
                    syntax
                        .highlighter
                        .highlights(&syntax.state, syntax.text.rope(), old_range)
                })
                .collect()
        };
        let spans: std::sync::Arc<[syntax::HighlightSpan]> = match cache {
            None => query(old_range).into(),
            Some(cache) => match &cache.last {
                Some(last)
                    if last.state.ptr_eq(&syntax.state)
                        && last.range == old_range
                        && last.max_line_length == self.max_line_length =>
                {
                    last.spans.clone()
                }
                last => {
                    // A new parse: what the one before gave where its
                    // highlights didn't change, and a query elsewhere.
                    let carried = last.as_ref().and_then(|last| {
                        let change = self.change.as_ref()?;
                        (syntax.state.syntax().is_some()
                            && syntax.state.has_id(&change.to)
                            && last.state.has_id(&change.from)
                            && last.max_line_length == self.max_line_length)
                            .then(|| {
                                carry_highlights(
                                    last,
                                    change,
                                    syntax.text.rope(),
                                    old_range.clone(),
                                    &query,
                                )
                            })
                    });
                    let spans: std::sync::Arc<[syntax::HighlightSpan]> =
                        carried.unwrap_or_else(|| query(old_range.clone())).into();
                    let replaced = cache.last.replace(HighlightQuery {
                        state: syntax.state.clone(),
                        range: old_range,
                        max_line_length: self.max_line_length,
                        spans: spans.clone(),
                    });
                    cache.retired.extend(replaced);
                    spans
                }
            },
        };
        let mut result = Vec::with_capacity(spans.len());
        for span in spans.iter() {
            let range = match &self.patch {
                None => span.range.clone(),
                Some(patch) => {
                    patch.transform_offset(span.range.start, text::Bias::Right)
                        ..patch.transform_offset(span.range.end, text::Bias::Left)
                }
            };
            if range.start < range.end {
                result.push((range, style(span)));
            }
        }
        result
    }
}

/// The spans of `range` of a parse's text (`text`), given `last`, read
/// from the parse before it, and `change`: `last`'s spans where the
/// highlights didn't change, and `query`'s on the changed rows, around
/// spans an edit touched, and outside the range `last` read. A carried
/// span that may continue past the range `last` read is read again, so
/// no span is cut where a query would leave it whole.
fn carry_highlights(
    last: &HighlightQuery,
    change: &crate::model::ParseChange,
    text: &Rope,
    range: Range<usize>,
    query: &dyn Fn(Range<usize>) -> Vec<syntax::HighlightSpan>,
) -> Vec<syntax::HighlightSpan> {
    let patch = &change.patch;
    let edits = patch.edits();
    let row_start = |row: u32| {
        if row > text.max_point().row {
            text.len()
        } else {
            text.point_to_offset(text::Point::new(row, 0))
        }
    };
    let mut dirty: Vec<Range<usize>> = change
        .rows
        .iter()
        .map(|rows| row_start(*rows.start())..row_start(rows.end() + 1))
        .collect();
    let changed_rows = dirty.clone();
    let carried = patch.transform_offset(last.range.start, text::Bias::Left)
        ..patch.transform_offset(last.range.end, text::Bias::Right);
    let mut kept = Vec::with_capacity(last.spans.len());
    for span in last.spans.iter() {
        let new = patch.transform_offset(span.range.start, text::Bias::Left)
            ..patch.transform_offset(span.range.end, text::Bias::Right);
        let edited = edits
            .iter()
            .any(|edit| edit.old.start <= span.range.end && edit.old.end >= span.range.start);
        let at_edge = span.range.start == last.range.start || span.range.end == last.range.end;
        let changed = changed_rows
            .iter()
            .any(|rows| rows.start < new.end && new.start < rows.end);
        if edited || at_edge || changed {
            dirty.push(new);
        } else if new.start < range.end && range.start < new.end {
            kept.push(syntax::HighlightSpan {
                range: new.start.max(range.start)..new.end.min(range.end),
                highlight: span.highlight,
            });
        }
    }
    // Read again: what's in `range` but not carried, or changed.
    let mut reads: Vec<Range<usize>> = dirty;
    reads.push(range.start..carried.start);
    reads.push(carried.end..range.end);
    let mut reads: Vec<Range<usize>> = reads
        .into_iter()
        .map(|read| read.start.max(range.start)..read.end.min(range.end))
        .filter(|read| read.start < read.end)
        .collect();
    reads.sort_by_key(|read| read.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(reads.len());
    for read in reads {
        match merged.last_mut() {
            Some(last) if read.start <= last.end => last.end = last.end.max(read.end),
            _ => merged.push(read),
        }
    }
    // Reads cover whole carried spans or none of them.
    debug_assert!(kept.iter().all(|span| {
        let ix = merged.partition_point(|read| read.end <= span.range.start);
        merged
            .get(ix)
            .is_none_or(|read| span.range.end <= read.start)
    }));
    let mut spans = kept;
    for read in &merged {
        spans.extend(query(read.clone()).into_iter().filter_map(|span| {
            let start = span.range.start.max(read.start);
            let end = span.range.end.min(read.end);
            (start < end).then_some(syntax::HighlightSpan {
                range: start..end,
                highlight: span.highlight,
            })
        }));
    }
    spans.sort_by_key(|span| span.range.start);
    // A query of the whole range joins a node's pieces that meet where a
    // read starts or ends.
    let mut result: Vec<syntax::HighlightSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        match result.last_mut() {
            Some(last)
                if last.range.end == span.range.start
                    && last.highlight == span.highlight
                    && merged.iter().any(|read| {
                        read.start == span.range.start || read.end == span.range.start
                    }) =>
            {
                last.range.end = span.range.end;
            }
            _ => result.push(span),
        }
    }
    result
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScrollbarLayout {
    /// The whole scrollbar, arrows included.
    pub bar: Bounds<Pixels>,
    /// Where the slider moves.
    pub track: Bounds<Pixels>,
    pub thumb: Bounds<Pixels>,
    /// Content pixels per track pixel.
    pub ratio: f32,
    /// The arrow buttons (start, end), with `*_has_arrows`.
    pub arrows: Option<[Bounds<Pixels>; 2]>,
    /// Whether it takes clicks (`ScrollbarVisibility::Hidden` doesn't).
    pub interactive: bool,
}

/// Where the minimap is and how it maps to content, for the mouse.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MinimapLayout {
    pub bounds: Bounds<Pixels>,
    pub slider: Bounds<Pixels>,
    /// Monaco `sliderNeeded`: the slider shows and takes the mouse.
    pub slider_needed: bool,
    /// Monaco `MinimapLayout`.
    pub layout: crate::view::minimap::MinimapLayout,
    /// Logical pixels per view line.
    pub line_height: Pixels,
    /// Canvas pixels per minimap line (Monaco `minimapLineHeight`).
    pub minimap_line_height: f32,
    /// Logical pixels per canvas pixel, vertically.
    pub canvas_scale_y: f32,
    /// `minimap.size: Proportional`.
    pub proportional: bool,
    /// Minimap lines (sampled lines when sampling).
    pub line_count: u32,
    /// Monaco `minimap.autohide`: its opacity, and whether it takes the
    /// mouse (not while hidden with `scroll`).
    pub opacity: f32,
    pub interactive: bool,
}

/// A fold control in the gutter.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FoldControl {
    pub row: u32,
    pub bounds: Bounds<Pixels>,
    pub collapsed: bool,
    /// A manual range's (Monaco `isUserDefined`), with its own icons.
    pub manual: bool,
}

impl FoldControl {
    /// Its icon (Monaco `getDecorationOption`).
    pub fn icon(&self) -> crate::view::folding::FoldingIcon {
        crate::view::folding::FoldingIcon::for_region(self.collapsed, self.manual)
    }
}

/// A sticky scroll line, for hit testing.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StickyLine {
    /// The row after the scope (Monaco's `endLineNumbers`), which Shift
    /// shows and Shift+click reveals.
    pub end_row: u32,
    /// The row shown (the scope's end with Shift held over it).
    pub row: u32,
    /// Where it shows, clipped to the widget.
    pub bounds: Bounds<Pixels>,
    /// Its folding control.
    pub fold: Option<FoldControl>,
    /// The x its text starts at (it follows the horizontal scroll with
    /// `stickyScroll.scrollWithEditor`).
    pub origin_x: Pixels,
}

/// Something to draw in the glyph margin (Monaco `GlyphRenderRequest`): a
/// decoration's glyph or a glyph margin widget (by index).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GlyphRequest {
    pub view_line: u32,
    pub lane_index: usize,
    pub z_index: i32,
    pub glyph: Option<(SharedString, Hsla)>,
    pub widget: Option<usize>,
}

/// Monaco `GlyphMarginWidgets._collectSortedGlyphRenderRequests` and
/// `prepareRender`: per view line and lane, the request with the highest
/// z-index wins, a widget before a decoration, then the first glyph.
pub(crate) fn resolve_glyph_requests(mut requests: Vec<GlyphRequest>) -> Vec<GlyphRequest> {
    requests.sort_by(|a, b| {
        (a.view_line, a.lane_index)
            .cmp(&(b.view_line, b.lane_index))
            .then(b.z_index.cmp(&a.z_index))
            .then(b.widget.is_some().cmp(&a.widget.is_some()))
            .then_with(|| {
                let text = |r: &GlyphRequest| r.glyph.as_ref().map(|(text, _)| text.clone());
                text(a).cmp(&text(b))
            })
    });
    requests.dedup_by(|b, a| a.view_line == b.view_line && a.lane_index == b.lane_index);
    requests
}

/// Whether view line `line` is in the view range of `start..end`
/// (inclusive). Monaco converts a decoration's range to view lines
/// (`convertModelRangeToViewRange`): the start with `PositionAffinity.Right`
/// and, for a non-empty range, the end with `PositionAffinity.Left`, so at
/// a wrap point the start is on the later segment and the end on the
/// earlier one. A glyph or line decoration shows on every view line of
/// that range, wrapped segments included.
pub(crate) fn segment_intersects(line: &LineLayout, start: PointUtf16, end: PointUtf16) -> bool {
    if line.row < start.row || line.row > end.row {
        return false;
    }
    // Before the start's segment.
    if line.row == start.row && line.columns.end <= start.column && !line.is_last_segment {
        return false;
    }
    // After the end's segment.
    let after_end = if start == end {
        line.columns.start > end.column
    } else {
        line.columns.start >= end.column
    };
    !(line.row == end.row && line.columns.start > 0 && after_end)
}

/// A decoration's range as Monaco's view model sees it
/// (`_getOrCreateViewModelDecoration`): an `isWholeLine` one runs from the
/// first column of its first row to the end of its last.
pub(crate) fn decoration_view_range(
    start: PointUtf16,
    end: PointUtf16,
    is_whole_line: bool,
    line_len: impl Fn(u32) -> u32,
) -> (PointUtf16, PointUtf16) {
    if is_whole_line {
        (
            PointUtf16::new(start.row, 0),
            PointUtf16::new(end.row, line_len(end.row)),
        )
    } else {
        (start, end)
    }
}

/// One box of the current line highlight (Monaco
/// `CurrentLineHighlightOverlay` in the text area and
/// `CurrentLineMarginHighlightOverlay` in the gutter).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LineHighlight {
    /// The view line.
    pub view_line: u32,
    /// The gutter's box, not the text area's.
    pub margin: bool,
    pub bounds: Bounds<Pixels>,
    pub background: Option<Hsla>,
    /// The border's color and widths (on the cursor's own view line).
    pub border: Option<(Hsla, Edges<Pixels>)>,
}

/// Monaco `BlockDecorations.render`: the content top and bottom of a block
/// decoration on view lines `lines` (those of its first to last row),
/// `empty` when its range is.
fn block_extent(
    block: &crate::decorations::BlockDecoration,
    lines: Range<u32>,
    empty: bool,
    zones: &ZoneLayout,
    line_height: Pixels,
) -> (Pixels, Pixels) {
    let (first, end_line) = (lines.start, lines.end);
    if block.is_after_end {
        // `getVerticalOffsetAfterLineNumber(end, false)` to
        // `(end, true)`: just the zones below the last line.
        let text_bottom =
            zones.line_y(end_line - 1, line_height) + zones.height(end_line - 1, line_height);
        return (text_bottom, zones.line_y(end_line, line_height));
    }
    // `getVerticalOffsetForLineNumber(start, true)`: above the first
    // line's zones.
    let top = if first == 0 {
        px(0.)
    } else {
        zones.line_y(first - 1, line_height) + zones.height(first - 1, line_height)
    };
    // An empty range collapses to the zones above its line.
    let bottom = if empty && !block.does_not_collapse {
        zones.line_y(first, line_height)
    } else {
        zones.line_y(end_line, line_height)
    };
    (top, bottom)
}

/// Vertical positions with view zones: zone `i` sits after view line
/// `after` (-1 for above the first line).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ZoneLayout {
    /// (after view line, height), sorted by `after`. Shared: there may be
    /// thousands, and each frame's layout keeps a copy.
    zones: std::sync::Arc<[(i64, Pixels)]>,
    /// `heights_before[i]`: the total height of zones `..i`.
    heights_before: std::sync::Arc<[Pixels]>,
    /// View lines taller (or shorter) than the line height (Monaco
    /// `LineHeightsManager`): (view line, extra height), sorted.
    lines: Vec<(u32, Pixels)>,
    /// `extra_before[i]`: the total extra height of `lines[..i]`.
    extra_before: Vec<Pixels>,
}

impl ZoneLayout {
    pub fn new(mut zones: Vec<(i64, Pixels)>) -> Self {
        if !zones.is_sorted_by_key(|(after, _)| *after) {
            zones.sort_by_key(|(after, _)| *after);
        }
        let mut heights_before = Vec::with_capacity(zones.len() + 1);
        let mut total = px(0.);
        heights_before.push(total);
        for (_, height) in &zones {
            total += *height;
            heights_before.push(total);
        }
        Self {
            zones: zones.into(),
            heights_before: heights_before.into(),
            lines: Vec::new(),
            extra_before: vec![px(0.)],
        }
    }

    /// With view lines of other heights: (view line, extra height), in any
    /// order and with no duplicates.
    pub fn with_line_heights(mut self, mut lines: Vec<(u32, Pixels)>) -> Self {
        lines.sort_by_key(|(line, _)| *line);
        let mut total = px(0.);
        self.extra_before = Vec::with_capacity(lines.len() + 1);
        self.extra_before.push(total);
        for (_, extra) in &lines {
            total += *extra;
            self.extra_before.push(total);
        }
        self.lines = lines;
        self
    }

    /// The height of zones and line height changes.
    pub fn total(&self) -> Pixels {
        self.heights_before.last().copied().unwrap_or_default()
            + self.extra_before.last().copied().unwrap_or_default()
    }

    /// The height of view line `line`.
    pub fn height(&self, line: u32, line_height: Pixels) -> Pixels {
        match self.lines.binary_search_by_key(&line, |(line, _)| *line) {
            Ok(ix) => line_height + self.lines[ix].1,
            Err(_) => line_height,
        }
    }

    /// Total height of zones above view line `line` (a binary search: there
    /// may be thousands, e.g. code lenses).
    pub fn above(&self, line: u32) -> Pixels {
        let count = self
            .zones
            .partition_point(|(after, _)| *after < line as i64);
        self.heights_before.get(count).copied().unwrap_or_default()
    }

    /// Total height of the zones right after view line `after` (-1: above
    /// the first line).
    pub fn heights_after(&self, after: i64) -> Pixels {
        let start = self.zones.partition_point(|(a, _)| *a < after);
        let end = self.zones.partition_point(|(a, _)| *a <= after);
        self.heights_before[end] - self.heights_before[start]
    }

    /// Content y of the top of view line `line`.
    pub fn line_y(&self, line: u32, line_height: Pixels) -> Pixels {
        let taller = self.lines.partition_point(|(l, _)| *l < line);
        line_height * line as f32 + self.above(line) + self.extra_before[taller]
    }

    /// The last view line starting at or above content y `y`.
    pub fn line_at(&self, y: Pixels, line_height: Pixels, line_count: u32) -> u32 {
        let (mut lo, mut hi) = (0u32, line_count.saturating_sub(1));
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if self.line_y(mid, line_height) <= y {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }
}

/// Monaco `LineHeightsManager`: the extra height of every view line a
/// decoration with a `line_height` covers (the tallest one wins).
fn decoration_line_heights(
    editor: &CodeEditor,
    view_lines: &ViewLines,
    line_height: Pixels,
    editor_id: gpui::EntityId,
    cx: &App,
) -> Vec<(u32, Pixels)> {
    let model = editor.model().read(cx);
    let decorations = model.decoration_line_heights(Some(editor_id));
    if decorations.is_empty() {
        return Vec::new();
    }
    let rope = view_lines.rope();
    let mut heights: std::collections::BTreeMap<u32, Pixels> = Default::default();
    for (range, multiplier) in decorations {
        if multiplier.is_nan() || multiplier <= 0. {
            continue;
        }
        let height = line_height * multiplier;
        let start = rope.offset_to_point_utf16(range.start.min(rope.len()));
        let end = rope.offset_to_point_utf16(range.end.min(rope.len()));
        let first = view_lines.to_view(start, false).0;
        let last = view_lines.to_view(end, true).0;
        for line in first..=last {
            let entry = heights.entry(line).or_insert(height);
            *entry = (*entry).max(height);
        }
    }
    heights
        .into_iter()
        .filter(|(_, height)| *height != line_height)
        .map(|(line, height)| (line, height - line_height))
        .collect()
}

/// Everything about the last frame that event handlers need for hit testing.
#[derive(Clone)]
pub(crate) struct EditorLayout {
    pub bounds: Bounds<Pixels>,
    pub gutter_width: Pixels,
    /// Width of the glyph margin at the gutter's left.
    pub glyph_margin_width: Pixels,
    /// Width of the line numbers after the glyph margin.
    pub line_numbers_width: Pixels,
    /// The text viewport: right of the gutter, excluding scrollbars.
    pub text_bounds: Bounds<Pixels>,
    pub metrics: TextMetrics,
    pub scroll_top: Pixels,
    pub scroll_left: Pixels,
    /// The scroll range: `scroll_top` and `scroll_left` stay within it.
    pub max_scroll: gpui::Point<Pixels>,
    /// The lines' and view zones' height, without scrolling beyond the
    /// last line (Monaco `getContentHeight`).
    pub content_height: Pixels,
    /// The scrollable height (Monaco `scrollHeight`): the content's, with
    /// scrolling beyond the last line, and at least the viewport's.
    pub scroll_height: Pixels,
    /// The content's width, the vertical scrollbar included (Monaco
    /// `getContentWidth`).
    pub content_width: Pixels,
    /// Monaco `EditorLayoutInfo`.
    pub layout_info: crate::layout_info::LayoutInfo,
    /// The top scroll shadow's box (Monaco `.scroll-decoration`), when
    /// scrolled with `scrollbar.useShadows`.
    pub scroll_decoration: Option<Bounds<Pixels>>,
    pub lines: Vec<LineLayout>,
    pub fold_controls: Vec<FoldControl>,
    /// The `⋯` after each collapsed line, with its row, for clicks.
    pub fold_placeholders: Vec<(u32, Bounds<Pixels>)>,
    pub zones: ZoneLayout,
    /// The visible bounds of embedded views; the editor ignores clicks
    /// inside them.
    pub widget_bounds: Vec<Bounds<Pixels>>,
    /// What each of `widget_bounds` is.
    pub widget_kinds: Vec<crate::mouse_target::EmbeddedKind>,
    /// The view of each of `widget_bounds`, to tell which widget it is.
    pub widget_views: Vec<gpui::EntityId>,
    /// Whether the wheel over each of `widget_bounds` leaves the editor
    /// alone (overlay and overflowing widgets, zone widgets).
    pub widget_captures_wheel: Vec<bool>,
    /// The code action lightbulb and the row it's drawn on, for clicks.
    pub lightbulb: Option<(Bounds<Pixels>, u32)>,
    pub minimap: Option<MinimapLayout>,
    /// What the minimap draws.
    pub minimap_paint: Option<std::sync::Arc<crate::minimap::MinimapPaint>>,
    /// Sticky scroll lines, topmost first (earlier lines draw over the
    /// pushed last one).
    pub sticky_lines: Vec<StickyLine>,
    /// The sticky lines' shaped text, for clicks.
    pub sticky_layouts: Vec<LineLayout>,
    /// The sticky lines' shaped line numbers.
    pub sticky_numbers: Vec<Option<ShapedLine>>,
    /// The sticky scroll widget's height.
    pub sticky_height: Pixels,
    /// The sticky lines' expanded folding controls' opacity (collapsed ones
    /// always show).
    pub sticky_fold_controls_opacity: f32,
    /// Whether the sticky lines' expanded folding controls show (Monaco
    /// `StickyFoldingIcon.setVisible`), for their pointer.
    pub sticky_fold_controls_shown: bool,
    pub vertical_scrollbar: Option<ScrollbarLayout>,
    pub horizontal_scrollbar: Option<ScrollbarLayout>,
    /// The line number labels drawn, by row (for tests).
    pub line_number_labels: Vec<(u32, String)>,
    /// The cursors drawn, and whether they're outlined (for tests).
    pub cursors: (Vec<Bounds<Pixels>>, bool),
    /// The selections in view positions (view line, view column; Monaco's
    /// view selections), as they're drawn.
    pub view_selections: Vec<Selection>,
    /// Host block selection mode's rectangle, if it is on and a column
    /// selection exists: view lines `from_row..=to_row` and visible columns.
    pub block_selection: Option<crate::cursor::ColumnSelectData>,
    /// The rows and left edges of the `wordWrapIndicator` glyphs drawn (for
    /// tests).
    pub wrap_indicators: Vec<(u32, Pixels)>,
    /// The rendered whitespace marks drawn: each one's position and whether
    /// it's a tab (for tests).
    pub whitespace_marks: WhitespaceMarks,
    /// The current line highlight's boxes.
    pub line_highlights: Vec<LineHighlight>,
    /// The line numbers' rows, left edges and colors (for tests).
    pub line_number_styles: Vec<(u32, Pixels, Hsla)>,
    /// The glyph margin's glyphs and widgets drawn, as (view line, lane
    /// index) (for tests).
    pub glyphs_drawn: Vec<(u32, usize)>,
    /// The line decorations area's bars drawn (for tests).
    pub gutter_bars: Vec<(Bounds<Pixels>, Hsla)>,
    /// The glyph margin's lanes, line by line (Monaco
    /// `viewModel.glyphLanes`).
    pub glyph_lanes: crate::view::glyph_lanes::GlyphMarginLanesModel,
}

impl EditorLayout {
    /// The glyph margin lane at `x` on model row `row` (Monaco
    /// `HitTestContext`'s `glyphMarginLane`: the lanes in use on the line,
    /// a lane wide each, from the margin's left); `None` off the margin or
    /// right of the line's lanes.
    pub fn glyph_margin_lane_at(
        &self,
        x: Pixels,
        row: u32,
    ) -> Option<crate::decorations::GlyphMarginLane> {
        let offset = x - self.bounds.left();
        if offset < px(0.) || offset >= self.glyph_margin_width {
            return None;
        }
        let lane_width =
            (self.glyph_margin_width / self.glyph_lanes.required_lanes() as f32).round();
        if lane_width <= px(0.) {
            return None;
        }
        let index = (offset / lane_width).floor() as usize;
        self.glyph_lanes.lanes_at(row).get(index).copied()
    }

    /// The sticky line at `position`: the topmost, as the pushed last line
    /// slides under the others.
    pub fn sticky_line_at(&self, position: gpui::Point<Pixels>) -> Option<usize> {
        self.sticky_lines
            .iter()
            .position(|line| line.bounds.contains(&position))
    }

    /// The part of sticky line `ix` under `position`: its folding control,
    /// its line number (the rest of the gutter) or its text.
    pub fn sticky_part_at(
        &self,
        ix: usize,
        position: gpui::Point<Pixels>,
    ) -> Option<crate::sticky_model::StickyPart> {
        use crate::sticky_model::StickyPart;
        let line = self.sticky_lines.get(ix)?;
        if !line.bounds.contains(&position) {
            return None;
        }
        Some(if position.x >= self.text_bounds.left() {
            StickyPart::Content
        } else if line
            .fold
            .is_some_and(|control| control.bounds.contains(&position))
        {
            StickyPart::Fold
        } else {
            StickyPart::Number
        })
    }

    /// The text position on sticky line `ix` under `position`, if it's over
    /// the line's text (Monaco `getEditorPositionFromNode`: past the text's
    /// end there's no leaf node, so no position).
    pub fn sticky_position(&self, ix: usize, position: gpui::Point<Pixels>) -> Option<PointUtf16> {
        let line = self.sticky_lines.get(ix)?;
        let text = self.sticky_layouts.get(ix)?;
        if position.x < self.text_bounds.left() || !line.bounds.contains(&position) {
            return None;
        }
        let x = position.x - line.origin_x;
        if x >= text.width() {
            return None;
        }
        Some(PointUtf16::new(line.row, text.column_for_x(x)))
    }

    /// Visible view lines that fit fully.
    pub fn page_rows(&self) -> u32 {
        ((self.text_bounds.size.height / self.metrics.line_height).floor() as u32).max(1)
    }

    /// The first and last view lines that show in full (Monaco
    /// `getCompletelyVisibleViewRange`): the laid-out lines without a
    /// partly visible first or last one, unless that leaves none. As in
    /// Monaco, the viewport is the editor's height, the horizontal
    /// scrollbar's included.
    pub fn completely_visible_view_lines(&self) -> Option<(u32, u32)> {
        let mut start = self.lines.first()?.view_line;
        let mut end = self.lines.last()?.view_line;
        let line_height = self.metrics.line_height;
        let top = self.scroll_top;
        let bottom = top + self.bounds.size.height;
        if start < end && self.zones.line_y(start, line_height) < top {
            start += 1;
        }
        if start < end && self.zones.line_y(end, line_height) + self.line_height_of(end) > bottom {
            end -= 1;
        }
        Some((start, end))
    }

    /// The lines PageUp/PageDown and the page scrolls move (Monaco
    /// `CursorConfiguration.pageSize`): the lines the editor's height holds,
    /// less two, so two lines stay in view.
    pub fn page_size(&self) -> u32 {
        let lines = (self.bounds.size.height / self.metrics.line_height).floor() as i64;
        (lines - 2).max(1) as u32
    }

    /// The "Show more" chips (Monaco `.mtkoverflow`) in window coordinates.
    pub fn overflow_chips(&self) -> impl Iterator<Item = Bounds<Pixels>> + '_ {
        self.lines.iter().flat_map(move |line| {
            let top = self.text_top(line.view_line);
            let origin_x = self.text_origin_x() + line.indent_x;
            line.injected
                .iter()
                .filter(|i| i.chip)
                .filter_map(move |injected| {
                    injected.box_bounds(
                        &line.shaped,
                        point(origin_x, top),
                        self.metrics.line_height,
                    )
                })
        })
    }

    /// The laid-out view line showing `point`, if visible.
    pub fn line_for_point(&self, point: PointUtf16) -> Option<&LineLayout> {
        self.lines.iter().find(|line| line.contains(point))
    }

    /// [`Self::line_for_point`], where a left `affinity` puts a point at a
    /// wrap boundary at the end of the previous view line (Monaco
    /// `convertModelPositionToViewPosition` with `PositionAffinity.Left`).
    pub fn line_for_point_with_affinity(
        &self,
        point: PointUtf16,
        affinity: crate::widgets::PositionAffinity,
    ) -> Option<&LineLayout> {
        if affinity.prefers_previous()
            && let Some(line) = self.lines.iter().find(|line| {
                line.row == point.row
                    && !line.is_last_segment
                    && line.columns.end == point.column
                    && line.columns.start < point.column
            })
        {
            return Some(line);
        }
        self.line_for_point(point)
    }

    pub fn view_line(&self, view_line: u32) -> Option<&LineLayout> {
        let first = self.lines.first()?.view_line;
        self.lines.get(view_line.checked_sub(first)? as usize)
    }

    /// X of the start of text (column 0) in window coordinates.
    pub fn text_origin_x(&self) -> Pixels {
        self.text_bounds.left() - self.scroll_left
    }

    pub fn line_top(&self, view_line: u32) -> Pixels {
        self.bounds.top() + self.zones.line_y(view_line, self.metrics.line_height) - self.scroll_top
    }

    /// The height of view line `view_line` (taller with a decoration's
    /// `line_height`).
    pub fn line_height_of(&self, view_line: u32) -> Pixels {
        self.zones.height(view_line, self.metrics.line_height)
    }

    /// Where text-sized things go on view line `view_line`: centered in a
    /// taller line, as Monaco's CSS line height centers its text.
    pub fn text_top(&self, view_line: u32) -> Pixels {
        self.line_top(view_line) + (self.line_height_of(view_line) - self.metrics.line_height) / 2.
    }
}

/// The GPUI element that lays out and paints a [`CodeEditor`]. [`CodeEditor`]
/// renders one itself; use this to embed the editor in a custom element tree.
pub struct EditorElement {
    editor: Entity<CodeEditor>,
}

impl EditorElement {
    /// An element painting `editor`.
    pub fn new(editor: Entity<CodeEditor>) -> Self {
        Self { editor }
    }
}

impl IntoElement for EditorElement {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

/// Where each rendered whitespace mark's character starts (on its line's
/// text top), and whether it's a tab.
type WhitespaceMarks = Vec<(gpui::Point<Pixels>, bool)>;

/// A decoration box to paint: its bounds, background, and border color and
/// width.
type DecorationQuad = (
    Bounds<Pixels>,
    Option<Hsla>,
    Option<(Hsla, Pixels, BorderStyle)>,
);

/// One cursor to paint (Monaco `ViewCursorRenderData`).
struct CursorPaint {
    /// Its box, after `cursorSmoothCaretAnimation`.
    bounds: Bounds<Pixels>,
    /// `editorCursor.foreground` (or the multi-cursor color).
    color: Hsla,
    /// `editorCursor.background`: the character inside a block cursor,
    /// and the cursor's sides over a selection in high contrast themes.
    text_color: Hsla,
    /// The character inside it (Monaco's `textContent`): its view line,
    /// display byte range, and how far the box is from where the
    /// character is (while sliding).
    glyph: Option<(u32, Range<usize>, gpui::Point<Pixels>)>,
}

/// Monaco `Color.opposite`: each RGB channel inverted.
fn opposite(color: Hsla) -> Hsla {
    let rgba = gpui::Rgba::from(color);
    gpui::Rgba {
        r: 1. - rgba.r,
        g: 1. - rgba.g,
        b: 1. - rgba.b,
        a: rgba.a,
    }
    .into()
}

pub struct PrepaintState {
    layout: EditorLayout,
    selections: Vec<Selection>,
    cursors: Vec<CursorPaint>,
    /// Monaco `block-outline`: the cursors are outlined, not filled.
    cursor_outline: bool,
    /// The line numbers: top, text, left.
    gutter_numbers: Vec<(Pixels, ShapedLine, Pixels)>,
    /// (x after the text, top) of rows whose region is collapsed.
    fold_placeholders: Vec<(Pixels, Pixels)>,
    /// The expanded regions' folding controls' opacity (collapsed ones always
    /// show).
    fold_controls_opacity: f32,
    decoration_quads: Vec<DecorationQuad>,
    /// Block decorations' boxes, colors and border widths.
    block_borders: Vec<(Bounds<Pixels>, Hsla, Pixels)>,
    decoration_underlines: Vec<(gpui::Point<Pixels>, Pixels, UnderlineStyle)>,
    /// Markers' hint dots and high contrast borders: boxes, colors and
    /// corner radii.
    marker_marks: Vec<(Bounds<Pixels>, Hsla, Pixels)>,
    /// The IME composition's boxes in high contrast themes.
    composition_boxes: Vec<Bounds<Pixels>>,
    gutter_bars: Vec<(Bounds<Pixels>, Hsla)>,
    /// Monaco `linesDecorationsTooltip`: where the line decorations area
    /// shows each title.
    lines_tooltips: Vec<(Bounds<Pixels>, SharedString)>,
    /// Monaco `marginClassName` backgrounds.
    margin_backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    glyphs: Vec<(gpui::Point<Pixels>, ShapedLine)>,
    lightbulb: Option<(Bounds<Pixels>, Hsla, crate::codicons::Codicon)>,
    /// The lightbulb's title (none in the gutter).
    lightbulb_title: Option<SharedString>,
    /// The lightbulb's hover target: the pointer and its title.
    lightbulb_tooltip: Option<gpui::AnyElement>,
    /// Indent and bracket pair guides.
    guides: Vec<(Bounds<Pixels>, Hsla)>,
    /// Monaco `rulers`.
    rulers: Vec<(Bounds<Pixels>, Hsla)>,
    /// Rendered whitespace.
    whitespace: Option<WhitespaceMarks>,
    /// The `wordWrapIndicator` glyph and where it goes.
    wrap_indicators: Option<(ShapedLine, Vec<gpui::Point<Pixels>>)>,
    embedded: Vec<Embedded>,
    /// Host callbacks due after this frame (zones' `onDomNodeTop` and
    /// `onComputedHeight`, content widgets' `afterRender`).
    callbacks: crate::widgets::PendingCallbacks,
    /// The placeholder's lines and where they go.
    placeholder: Vec<(ShapedLine, gpui::Point<Pixels>)>,
    /// Where a dragged selection would drop, and its color.
    dnd_target: Option<(Bounds<Pixels>, Hsla)>,
    /// Replaced minimap images to free.
    minimap_stale: Vec<std::sync::Arc<gpui::RenderImage>>,
    sticky: Vec<(usize, Pixels, LineLayout, Option<ShapedLine>)>,
    /// The sticky scroll widget's height (Monaco `_setHeight`).
    sticky_height: Pixels,
    /// The keyboard-focused and hovered sticky lines.
    sticky_focused: Option<usize>,
    sticky_hovered: Option<usize>,
    numbers_right: Pixels,
    zone_elements: Vec<gpui::AnyElement>,
    full_width_zone_elements: Vec<gpui::AnyElement>,
    /// View zones' margin parts, painted in the gutter.
    zone_margin_elements: Vec<gpui::AnyElement>,
    /// Content widgets, painted in the text area under the sticky scroll.
    content_elements: Vec<gpui::AnyElement>,
    /// Glyph margin widgets, painted in the gutter under the sticky scroll.
    glyph_elements: Vec<gpui::AnyElement>,
    /// The tooltip of the hovered folding control or line decoration.
    fold_tooltip: Option<gpui::AnyElement>,
    /// Overlay widgets, painted last, clipped to the editor.
    overlay_elements: Vec<gpui::AnyElement>,
    /// The editor's own hitbox (see `EditorElement::prepaint`).
    hitbox: Option<Hitbox>,
    /// Pointers over parts of the editor other than the text.
    cursor_areas: Vec<(MouseCursor, Hitbox)>,
    /// Whether to set the gutter's, scrollbars', minimap's and folding
    /// controls' `cursor_areas`: not while dragging the selection to move
    /// or copy it, which shows `mouseStyle` over the whole editor.
    cursor_areas_enabled: bool,
    /// The pointer for the whole window during a drag that captured it
    /// ([`CodeEditor::drag_mouse_cursor`]).
    drag_cursor: Option<MouseCursor>,
    /// Where the overflowing widgets are, in window coordinates.
    overflow_bounds: Vec<Bounds<Pixels>>,
    /// Widgets whose clicks don't focus the editor (see `paint`).
    widgets_keeping_focus: Vec<Bounds<Pixels>>,
    colors: EditorColors,
    /// A high contrast theme (Monaco's `hc-black`/`hc-light` rules).
    high_contrast: bool,
    options: EditorOptions,
    focused: bool,
    cursor_visible: bool,
    cursor_opacity: f32,
    cursor_scale: f32,
    /// Middle-click scrolling's anchor dot.
    middle_scroll_anchor: Option<gpui::Point<Pixels>>,
    /// The mouse over the editor, for hover styles.
    mouse_position: Option<gpui::Point<Pixels>>,
    /// The scrollbars' sliders: (opacity, hovered, dragged) for vertical
    /// and horizontal.
    scrollbar_looks: [(f32, bool, bool); 2],
    overview_ruler: Option<crate::view::overview_ruler::RulerPaint>,
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> PrepaintState {
        let perf_start = perf_enabled().then(std::time::Instant::now);
        let mut state = self
            .editor
            .update(cx, |editor, cx| prepaint_editor(editor, bounds, window, cx));
        if let Some(start) = perf_start {
            record_editor_phase(true, start.elapsed());
        }
        // The editor's own hitbox: the mouse is over the editor itself, not
        // something painted above it (an overflowing widget, a host popup).
        state.hitbox = Some(window.insert_hitbox(bounds, HitboxBehavior::Normal));
        // Monaco's pointer: the I-beam over the text only; the arrow over
        // the gutter, scrollbars, minimap and widgets, a hand over folding
        // controls. Kept while drag-selecting text (the I-beam isn't shown
        // over them); a drag that captures the pointer shows its own over
        // all of them (`drag_cursor`).
        let mut cursor_areas = Vec::new();
        if state.cursor_areas_enabled {
            let layout = &state.layout;
            let gutter = Bounds::from_corners(
                layout.bounds.origin,
                point(layout.text_bounds.left(), layout.bounds.bottom()),
            );
            let mut arrows = vec![gutter];
            arrows.extend(
                [layout.vertical_scrollbar, layout.horizontal_scrollbar]
                    .into_iter()
                    .flatten()
                    .map(|bar| bar.bar),
            );
            arrows.extend(layout.minimap.map(|minimap| minimap.bounds));
            let hands: Vec<_> = layout
                .fold_controls
                .iter()
                .map(|control| control.bounds)
                .chain(layout.fold_placeholders.iter().map(|(_, bounds)| *bounds))
                // Monaco `.mtkoverflow`'s `cursor: pointer`.
                .chain(layout.overflow_chips())
                .collect();
            for area in arrows {
                cursor_areas.push((
                    MouseCursor::Arrow,
                    window.insert_hitbox(area, HitboxBehavior::Normal),
                ));
            }
            for area in hands {
                cursor_areas.push((
                    MouseCursor::PointingHand,
                    window.insert_hitbox(area, HitboxBehavior::Normal),
                ));
            }
            // The sticky scroll is above the gutter and the text: a hand
            // over its lines' text (`.sticky-line-content:hover`) and its
            // shown folding controls (`StickyFoldingIcon.setVisible`), the
            // arrow over the rest of its gutter.
            for line in &layout.sticky_lines {
                let split = layout.text_bounds.left().min(line.bounds.right());
                let number =
                    Bounds::from_corners(line.bounds.origin, point(split, line.bounds.bottom()));
                let content = Bounds::from_corners(
                    point(split, line.bounds.top()),
                    line.bounds.bottom_right(),
                );
                cursor_areas.push((
                    MouseCursor::Arrow,
                    window.insert_hitbox(number, HitboxBehavior::Normal),
                ));
                if let Some(control) = line.fold
                    && (control.collapsed || layout.sticky_fold_controls_shown)
                {
                    cursor_areas.push((
                        MouseCursor::PointingHand,
                        window.insert_hitbox(
                            control.bounds.intersect(&line.bounds),
                            HitboxBehavior::Normal,
                        ),
                    ));
                }
                cursor_areas.push((
                    MouseCursor::PointingHand,
                    window.insert_hitbox(content, HitboxBehavior::Normal),
                ));
            }
        }
        let text = state.layout.text_bounds;
        let editor_area = state.layout.bounds;
        // Monaco: zones and content widgets are in the scrollable text area,
        // under the sticky scroll and the scrollbars, so those get the
        // clicks there; parts scrolled out of the editor take none. GPUI
        // clips hit tests to the content mask a hitbox was recorded with.
        let sticky_bottom = state
            .layout
            .sticky_lines
            .iter()
            .map(|line| line.bounds.bottom())
            .fold(text.top(), Pixels::max)
            .min(text.bottom());
        let below_sticky = |area: Bounds<Pixels>| {
            Bounds::from_corners(
                point(area.left(), area.top().max(sticky_bottom)),
                area.bottom_right(),
            )
        };
        let text_hits = below_sticky(text);
        let full_width_hits = below_sticky(Bounds::from_corners(
            point(editor_area.left(), text.top()),
            text.bottom_right(),
        ));
        let gutter_hits = below_sticky(Bounds::from_corners(
            point(editor_area.left(), text.top()),
            point(text.left(), text.bottom()),
        ));
        let viewport = Bounds::new(gpui::Point::default(), window.viewport_size());
        let mut widgets = WidgetHits::default();
        let mut overlays = Vec::new();
        // Monaco `typicalFullwidthCharacterWidth`, for secondary positions.
        let wide_char = state
            .layout
            .metrics
            .full_width_cell
            .unwrap_or(state.layout.metrics.em_width * 2.);
        for embedded in std::mem::take(&mut state.embedded) {
            widgets.view = Some(embedded.view_id());
            match embedded {
                Embedded::Zone {
                    view,
                    bounds: zone,
                    full_width,
                    captures_wheel,
                } => {
                    let mut element = view.into_any_element();
                    element.layout_as_root(
                        size(
                            AvailableSpace::Definite(zone.size.width),
                            AvailableSpace::Definite(zone.size.height),
                        ),
                        window,
                        cx,
                    );
                    let clip = if full_width {
                        full_width_hits
                    } else {
                        text_hits
                    };
                    // Zone widgets (peek) take the arrow; plain zones are
                    // part of the text.
                    let visible = zone.intersect(&clip);
                    if captures_wheel && !visible.is_empty() {
                        cursor_areas.push((
                            MouseCursor::Arrow,
                            window.insert_hitbox(visible, HitboxBehavior::Normal),
                        ));
                    }
                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        element.prepaint_at(zone.origin, window, cx)
                    });
                    widgets.push(
                        visible,
                        crate::mouse_target::EmbeddedKind::ViewZone,
                        captures_wheel,
                    );
                    if full_width {
                        state.full_width_zone_elements.push(element);
                    } else {
                        state.zone_elements.push(element);
                    }
                }
                Embedded::ZoneMargin {
                    view,
                    bounds: margin,
                } => {
                    let mut element = view.into_any_element();
                    element.layout_as_root(
                        size(
                            AvailableSpace::Definite(margin.size.width),
                            AvailableSpace::Definite(margin.size.height),
                        ),
                        window,
                        cx,
                    );
                    window.with_content_mask(
                        Some(ContentMask {
                            bounds: gutter_hits,
                        }),
                        |window| element.prepaint_at(margin.origin, window, cx),
                    );
                    widgets.push(
                        margin.intersect(&gutter_hits),
                        crate::mouse_target::EmbeddedKind::ViewZoneMargin,
                        false,
                    );
                    state.zone_margin_elements.push(element);
                }
                Embedded::Content {
                    anchor,
                    line_height,
                    preference,
                    overflow,
                    display_none: true,
                    hooks,
                    ..
                } => {
                    // Monaco `useDisplayNone`: placed by `beforeRender`'s
                    // size (else as an empty box) for `afterRender`, never
                    // laid out or painted.
                    let Some(hooks) = hooks else {
                        continue;
                    };
                    let height = hooks.size(window, cx).map_or(px(0.), |size| size.height);
                    let room = if overflow.is_some() {
                        viewport.top() + crate::widgets::OVERFLOW_VERTICAL_PADDING
                            ..viewport.bottom() - crate::widgets::OVERFLOW_VERTICAL_PADDING
                    } else {
                        text.top()..text.bottom()
                    };
                    let placed = crate::widgets::place_content_widget(
                        &preference,
                        anchor.y,
                        line_height,
                        height,
                        room,
                    );
                    hooks.report(placed.map(|(_, used)| used), &mut state.callbacks);
                }
                Embedded::Content {
                    view,
                    anchor,
                    secondary_x,
                    line_height,
                    preference,
                    overflow: Some((layer, room)),
                    hooks,
                    ..
                } => {
                    // Monaco `_layoutBoxInPage`: placed in the window, with
                    // some clearance, and told the room there is.
                    let top = viewport.top() + crate::widgets::OVERFLOW_VERTICAL_PADDING;
                    let bottom = viewport.bottom() - crate::widgets::OVERFLOW_VERTICAL_PADDING;
                    room.set(crate::widgets::OverflowRoom {
                        above: anchor.y - top,
                        below: bottom - (anchor.y + line_height),
                        width: viewport.size.width
                            - crate::widgets::OVERFLOW_HORIZONTAL_PADDING * 2.,
                        right: viewport.right()
                            - crate::widgets::OVERFLOW_HORIZONTAL_PADDING
                            - anchor.x,
                    });
                    // Monaco's `maxWidth` for overflowing widgets: the
                    // window's width.
                    let fixed = hooks.as_ref().and_then(|hooks| hooks.size(window, cx));
                    let (element, measured) =
                        layout_capped(&view, Some(&room), viewport.size.width, fixed, window, cx);
                    // The part placed against the line: the whole widget, or
                    // the box it asked for (the suggest list, with its
                    // details around it), on the side it asked for.
                    let asked = room.anchor();
                    let (preference, anchor_box) = match asked {
                        Some(asked) => (vec![asked.preference], asked.anchor_box),
                        None => (preference, Bounds::new(point(px(0.), px(0.)), measured)),
                    };
                    let anchor_x =
                        reduce_anchor_x(anchor.x, secondary_x, anchor_box.size.width, wide_char);
                    // `_layoutHorizontalSegmentInPage`.
                    let min_x = (viewport.left() + crate::widgets::OVERFLOW_HORIZONTAL_PADDING)
                        .max(bounds.left() - anchor_box.size.width);
                    let max_x = (bounds.right() + anchor_box.size.width)
                        .min(viewport.right() - crate::widgets::OVERFLOW_HORIZONTAL_PADDING);
                    let x = anchor_x.min(max_x - anchor_box.size.width).max(min_x);
                    let Some((y, used)) = crate::widgets::place_content_widget(
                        &preference,
                        anchor.y,
                        line_height,
                        anchor_box.size.height,
                        top..bottom,
                    ) else {
                        continue;
                    };
                    if let Some(hooks) = &hooks {
                        hooks.report(Some(used), &mut state.callbacks);
                    }
                    let origin = point(x, y) - anchor_box.origin;
                    // The parts that take the mouse: the whole widget, or
                    // the anchored part and the one beside it.
                    let (part, beside) = match asked.and_then(|asked| asked.beside) {
                        Some(beside) => (anchor_box, Some(beside)),
                        None => (Bounds::new(point(px(0.), px(0.)), measured), None),
                    };
                    for part in std::iter::once(part).chain(beside) {
                        widgets.push_overflowing(
                            Bounds::new(origin + part.origin, part.size).intersect(&viewport),
                            crate::mouse_target::EmbeddedKind::ContentWidget,
                            layer,
                        );
                    }
                    window.defer_draw(element, origin, OVERFLOW_PRIORITY + layer, None);
                }
                Embedded::Content {
                    view,
                    anchor,
                    secondary_x,
                    line_height,
                    preference,
                    overflow: None,
                    hooks,
                    ..
                } => {
                    // Monaco's `maxWidth`: the text area's width.
                    let fixed = hooks.as_ref().and_then(|hooks| hooks.size(window, cx));
                    let (mut element, measured) =
                        layout_capped(&view, None, text.size.width, fixed, window, cx);
                    let anchor_x =
                        reduce_anchor_x(anchor.x, secondary_x, measured.width, wide_char);
                    // Monaco `_layoutBoxInViewport`: kept in the text area.
                    let x = anchor_x.min(text.right() - measured.width).max(text.left());
                    let Some((y, used)) = crate::widgets::place_content_widget(
                        &preference,
                        anchor.y,
                        line_height,
                        measured.height,
                        text.top()..text.bottom(),
                    ) else {
                        continue;
                    };
                    if let Some(hooks) = &hooks {
                        hooks.report(Some(used), &mut state.callbacks);
                    }
                    let visible = Bounds::new(point(x, y), measured).intersect(&text_hits);
                    if !visible.is_empty() {
                        cursor_areas.push((
                            MouseCursor::Arrow,
                            window.insert_hitbox(visible, HitboxBehavior::Normal),
                        ));
                    }
                    window.with_content_mask(Some(ContentMask { bounds: text_hits }), |window| {
                        element.prepaint_at(point(x, y), window, cx)
                    });
                    widgets.push(
                        visible,
                        crate::mouse_target::EmbeddedKind::ContentWidget,
                        false,
                    );
                    state.content_elements.push(element);
                }
                Embedded::Glyph {
                    view,
                    bounds: glyph,
                } => {
                    let mut element = view.into_any_element();
                    element.layout_as_root(
                        size(
                            AvailableSpace::Definite(glyph.size.width),
                            AvailableSpace::Definite(glyph.size.height),
                        ),
                        window,
                        cx,
                    );
                    window.with_content_mask(
                        Some(ContentMask {
                            bounds: gutter_hits,
                        }),
                        |window| element.prepaint_at(glyph.origin, window, cx),
                    );
                    widgets.push(
                        glyph.intersect(&gutter_hits),
                        crate::mouse_target::EmbeddedKind::GlyphMarginWidget,
                        false,
                    );
                    state.glyph_elements.push(element);
                }
                Embedded::Overlay {
                    view,
                    position,
                    stack_ordinal,
                    overflow,
                    beside_gutter,
                } => {
                    let mut element = match overflow {
                        Some(_) => overflowing(view, None),
                        None => view.into_any_element(),
                    };
                    // A self-placing widget gets the editor's size.
                    let available = if position == OverlayPosition::Manual {
                        size(
                            AvailableSpace::Definite(bounds.size.width),
                            AvailableSpace::Definite(bounds.size.height),
                        )
                    } else {
                        size(AvailableSpace::MinContent, AvailableSpace::MinContent)
                    };
                    let measured = element.layout_as_root(available, window, cx);
                    overlays.push(PendingOverlay {
                        view: widgets.view,
                        element,
                        measured,
                        position,
                        stack_ordinal,
                        overflow,
                        beside_gutter,
                    });
                }
            }
        }
        // Overlay widgets, placed together as they stack (Monaco
        // `OverlayWidgets.render`).
        let layout_info = &state.layout.layout_info;
        let origins = crate::widgets::place_overlay_widgets(
            &overlays
                .iter()
                .map(|overlay| (overlay.position, overlay.stack_ordinal))
                .collect::<Vec<_>>(),
            &overlays
                .iter()
                .map(|overlay| overlay.measured)
                .collect::<Vec<_>>(),
            bounds,
            layout_info.vertical_scrollbar_width * 2. + layout_info.minimap.minimap_width,
            layout_info.horizontal_scrollbar_height * 2.,
        );
        for (overlay, mut origin) in overlays.into_iter().zip(origins) {
            let PendingOverlay {
                view,
                mut element,
                measured,
                overflow,
                beside_gutter,
                ..
            } = overlay;
            widgets.view = view;
            // Monaco `GlyphHoverWidget._showAt`: centered on the line, kept
            // inside the editor's height.
            if let Some(beside) = beside_gutter {
                let top = (beside.y - measured.height / 2.).round();
                origin = point(
                    beside.x,
                    top.min(bounds.bottom() - measured.height).max(bounds.top()),
                );
            }
            if let Some(layer) = overflow {
                // Kept inside the window.
                origin.x = origin
                    .x
                    .min(viewport.right() - measured.width)
                    .max(viewport.left());
                origin.y = origin
                    .y
                    .min(viewport.bottom() - measured.height)
                    .max(viewport.top());
                widgets.push_overflowing(
                    Bounds::new(origin, measured).intersect(&viewport),
                    crate::mouse_target::EmbeddedKind::OverlayWidget,
                    layer,
                );
                window.defer_draw(element, origin, OVERFLOW_PRIORITY + layer, None);
                continue;
            }
            let visible = Bounds::new(origin, measured).intersect(&bounds);
            if !visible.is_empty() {
                cursor_areas.push((
                    MouseCursor::Arrow,
                    window.insert_hitbox(visible, HitboxBehavior::Normal),
                ));
            }
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                element.prepaint_at(origin, window, cx)
            });
            widgets.push(
                visible,
                crate::mouse_target::EmbeddedKind::OverlayWidget,
                true,
            );
            state.overlay_elements.push(element);
        }
        // Monaco's `linesDecorationsTooltip` on the folding control under
        // the mouse, else on a decoration's part of the line decorations
        // area.
        let mouse = window.mouse_position();
        // Not under the sticky scroll, which is above the gutter.
        let in_gutter =
            state.layout.bounds.contains(&mouse) && state.layout.sticky_line_at(mouse).is_none();
        let tooltip = state
            .layout
            .fold_controls
            .iter()
            .find(|control| control.bounds.contains(&mouse))
            .map(|control| {
                let text = if control.collapsed {
                    "Click to expand the range."
                } else {
                    "Click to collapse the range."
                };
                (
                    ElementId::from(("folding-control", control.row as usize)),
                    control.bounds,
                    SharedString::from(text),
                )
            })
            .or_else(|| {
                state
                    .lines_tooltips
                    .iter()
                    .rev()
                    .find(|(bounds, _)| bounds.contains(&mouse))
                    .map(|(bounds, text)| {
                        let y = f32::from(bounds.origin.y).max(0.) as usize;
                        (
                            ElementId::from(("lines-decorations-tooltip", y)),
                            *bounds,
                            text.clone(),
                        )
                    })
            })
            .filter(|_| in_gutter);
        if let Some((id, bounds, text)) = tooltip {
            use gpui::{InteractiveElement as _, StatefulInteractiveElement as _, Styled as _};
            let mut element = gpui::div()
                .id(id)
                .w(bounds.size.width)
                .h(bounds.size.height)
                .tooltip(crate::tooltip::tooltip(text, &state.colors))
                .into_any_element();
            element.layout_as_root(
                size(
                    AvailableSpace::Definite(bounds.size.width),
                    AvailableSpace::Definite(bounds.size.height),
                ),
                window,
                cx,
            );
            element.prepaint_at(bounds.origin, window, cx);
            state.fold_tooltip = Some(element);
        }
        // Monaco's `.lightBulbWidget:hover { cursor: pointer }` and its
        // title, while the editor has focus (when it shows).
        if state.focused
            && let Some((bulb, _, _)) = state.lightbulb
            && bulb.contains(&mouse)
        {
            use gpui::prelude::FluentBuilder as _;
            use gpui::{InteractiveElement as _, StatefulInteractiveElement as _, Styled as _};
            let mut element = gpui::div()
                .id("lightbulb")
                .w(bulb.size.width)
                .h(bulb.size.height)
                .cursor_pointer()
                .when_some(state.lightbulb_title.clone(), |element, title| {
                    element.tooltip(crate::tooltip::tooltip(title, &state.colors))
                })
                .into_any_element();
            element.layout_as_root(
                size(
                    AvailableSpace::Definite(bulb.size.width),
                    AvailableSpace::Definite(bulb.size.height),
                ),
                window,
                cx,
            );
            element.prepaint_at(bulb.origin, window, cx);
            state.lightbulb_tooltip = Some(element);
        }
        state.cursor_areas = cursor_areas;
        state.widgets_keeping_focus = widgets
            .bounds
            .iter()
            .zip(&widgets.kinds)
            .zip(&widgets.captures_wheel)
            .filter(|((_, kind), captures)| {
                use crate::mouse_target::EmbeddedKind;
                match kind {
                    EmbeddedKind::ContentWidget | EmbeddedKind::OverlayWidget => true,
                    EmbeddedKind::ViewZone => **captures,
                    EmbeddedKind::ViewZoneMargin | EmbeddedKind::GlyphMarginWidget => false,
                }
            })
            .map(|((bounds, _), _)| *bounds)
            .collect();
        state.overflow_bounds = widgets.finish();
        self.editor.update(cx, |editor, _| {
            if let Some(layout) = editor.layout.as_mut() {
                layout.widget_bounds = widgets.bounds;
                layout.widget_kinds = widgets.kinds;
                layout.widget_views = widgets.views;
                layout.widget_captures_wheel = widgets.captures_wheel;
            }
        });
        crate::widgets::run_after_frame(std::mem::take(&mut state.callbacks), window, cx);
        state
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        state: &mut PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.editor.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );
        // Mouse moves: over the editor (as a `div`'s `on_mouse_move`), over
        // its overflowing widgets (which block the editor's hitbox but are
        // still the editor's, as for the hover's mouse tracking), and
        // anywhere in the window while a drag that started in the editor
        // goes on (Monaco's `GlobalPointerMoveMonitor`). Registered before
        // the widgets paint, so their listeners run first.
        if let Some(hitbox) = state.hitbox.clone() {
            let editor = self.editor.clone();
            let overflow = state.overflow_bounds.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let over_overflow = overflow.iter().any(|b| b.contains(&event.position));
                editor.update(cx, |editor, cx| {
                    if hitbox.is_hovered(window) || over_overflow || editor.is_mouse_dragging() {
                        editor.editor_mouse_move(event, window, cx);
                    }
                });
            });
        }
        // GPUI focuses a focusable element under any mouse down; Monaco
        // doesn't focus the editor for clicks (of any button) on its
        // widgets, which keep focus themselves. Registered after the
        // editor's root, so it runs first.
        let keep_focus = std::mem::take(&mut state.widgets_keeping_focus);
        if !keep_focus.is_empty() {
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
                if phase == DispatchPhase::Bubble
                    && keep_focus.iter().any(|b| b.contains(&event.position))
                {
                    window.prevent_default();
                }
            });
        }
        for (cursor, hitbox) in &state.cursor_areas {
            window.set_cursor_style(*cursor, hitbox);
        }
        {
            let editor = self.editor.read(cx);
            let mut painted = editor.painted_cursor_areas.borrow_mut();
            painted.clear();
            painted.extend(
                state
                    .cursor_areas
                    .iter()
                    .map(|(cursor, hitbox)| (*cursor, hitbox.bounds)),
            );
        }
        crate::pointer_capture::paint_captured_cursor(state.drag_cursor, window);
        let perf_start = perf_enabled().then(std::time::Instant::now);
        paint_editor(state, window, cx);
        if let Some(start) = perf_start {
            record_editor_phase(false, start.elapsed());
        }
    }
}

/// Monaco `View._computeGlyphMarginLanes`: the lanes the glyph decorations
/// and glyph margin widgets use, line by line. Without any picking a lane
/// it's the one center lane, without looking at the decorations.
fn glyph_margin_lanes(
    editor: &CodeEditor,
    cx: &gpui::Context<CodeEditor>,
) -> crate::view::glyph_lanes::GlyphMarginLanesModel {
    use crate::decorations::GlyphMarginLane;
    let mut lanes = crate::view::glyph_lanes::GlyphMarginLanesModel::default();
    let model = editor.model().read(cx);
    let set = model.decoration_set();
    let widgets_pick_lanes = editor
        .widgets
        .glyphs
        .iter()
        .any(|widget| widget.lane != GlyphMarginLane::Center);
    if !set.has_glyph_lanes() && !widgets_pick_lanes {
        return lanes;
    }
    let buffer = model.buffer();
    let editor_id = cx.entity_id();
    let mut glyphs: Vec<(u32, u32, GlyphMarginLane, bool)> = set
        .iter()
        .filter(|d| d.options.glyph.is_some() && d.owner.is_none_or(|o| o == editor_id))
        .map(|d| {
            let options = d.options.glyph_margin.unwrap_or_default();
            (
                buffer.offset_to_point(d.range.start).row,
                buffer.offset_to_point(d.range.end).row,
                options.position,
                options.persist_lane,
            )
        })
        .collect();
    glyphs.extend(editor.widgets.glyphs.iter().map(|widget| {
        let start = buffer.offset_to_point(buffer.resolve(&widget.anchor)).row;
        let end = buffer.offset_to_point(buffer.resolve(&widget.end)).row;
        (start, end.max(start), widget.lane, false)
    }));
    glyphs.sort_by_key(|(start, end, _, _)| (*start, *end));
    lanes.reset(glyphs.iter().map(|g| g.1).max().unwrap_or(0));
    for (start, end, lane, persist) in glyphs {
        lanes.push(lane, start..=end, persist);
    }
    lanes
}

fn prepaint_editor(
    editor: &mut CodeEditor,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut gpui::Context<CodeEditor>,
) -> PrepaintState {
    let options = editor.options.clone();
    let theme = editor.theme.clone();
    let colors = theme.colors.clone();
    let metrics = TextMetrics::new(&options, &mut editor.font_measurements, window);
    let line_height = metrics.line_height;
    let tab_size = editor.cursor_config(cx).tab_size;
    let line_count = editor.snapshot.line_count();

    // Monaco `accessibilitySupport`: optimized for a screen reader, a model
    // dominated by long lines wraps at the viewport, measured and without
    // continuation indent, so the wrapping matches the screen reader's.
    let screen_reader = editor.screen_reader_optimized(window);
    // Monaco `EditorLayoutInfoComputer.computeLayout`, from the view lines
    // as they are before this frame's update, as Monaco's are: the gutter
    // is [glyph margin][line numbers][line decorations + folding], then
    // the minimap's share, and where lines wrap.
    let f64_of = |pixels: Pixels| f64::from(f32::from(pixels));
    let glyph_lanes = glyph_margin_lanes(editor, cx);
    let mut layout_info = crate::layout_info::compute_layout(
        &options,
        &crate::layout_info::LayoutEnv {
            outer_width: f64_of(bounds.size.width),
            outer_height: f64_of(bounds.size.height),
            line_height: f64_of(line_height),
            line_numbers_digit_count: line_count.to_string().len() as u32,
            typical_halfwidth_character_width: f64_of(metrics.em_width),
            max_digit_width: f64_of(metrics.max_digit_width),
            pixel_ratio: f64::from(window.scale_factor()),
            view_line_count: editor.view_lines.line_count().max(1),
            glyph_margin_decoration_lane_count: glyph_lanes.required_lanes() as u32,
            is_dominated_by_long_lines: editor.screen_reader.dominated_by_long_lines,
            screen_reader,
        },
        &mut editor.minimap_cache.layout_memory,
    );
    let numbers_width = layout_info.line_numbers_width;
    let glyph_width = layout_info.glyph_margin_width;
    // The folding controls are the line decorations' last 16px.
    let folding_width =
        if options.folding && options.show_folding_controls != ShowFoldingControls::Never {
            px(16.)
        } else {
            px(0.)
        };
    let line_decorations_width = layout_info.decorations_width - folding_width;
    let gutter_width = layout_info.content_left - layout_info.glyph_margin_left;

    let vbar = options.vertical_scrollbar_size;
    let hbar = options.horizontal_scrollbar_size;
    let viewport_height = bounds.size.height;
    let minimap_width = layout_info.minimap.minimap_width;
    // Monaco `minimap.side: left`: the minimap comes before the gutter.
    let full_bounds = bounds;
    let minimap_left = options.minimap.side == crate::options::MinimapSide::Left;
    let bounds = if minimap_left {
        Bounds::new(
            point(bounds.left() + minimap_width, bounds.top()),
            size(bounds.size.width - minimap_width, bounds.size.height),
        )
    } else {
        bounds
    };
    let text_width = (bounds.size.width
        - gutter_width
        - vbar
        - if minimap_left { px(0.) } else { minimap_width })
    .max(px(0.));

    // Bring the view lines up to date: edits, wrapping, folds. Monaco
    // doesn't wrap models too large to tokenize (`IdentityLinesCollection`).
    let too_large = editor.model().read(cx).is_too_large_for_tokenization();
    if too_large {
        layout_info.is_word_wrap_minified = false;
        layout_info.is_viewport_wrapping = false;
        layout_info.wrapping_column = None;
    }
    let wrapping_strategy = if screen_reader {
        crate::options::WrappingStrategy::Advanced
    } else {
        options.wrapping_strategy
    };
    let wrapping_indent = if screen_reader {
        crate::view::line_breaks::WrappingIndent::None
    } else {
        options.wrapping_indent
    };
    let wrap_column = layout_info.wrapping_column;
    let measure = (wrap_column.is_some()
        && wrapping_strategy == crate::options::WrappingStrategy::Advanced)
        .then(|| {
            let widths = CharWidths::for_metrics(&editor.char_widths, &metrics, cx);
            editor.char_widths = Some(widths.clone());
            crate::view::view_lines::MeasuredWidths(widths)
        });
    let classifier = editor.wrap_classifier();
    editor.sync_view_lines(
        wrap_column.map(|column| WrapSettings {
            column,
            tab_size,
            indent: wrapping_indent,
            keep_all: options.word_break == crate::options::WordBreak::KeepAll,
            classifier,
            wrap_on_escaped_line_feeds: options.wrap_on_escaped_line_feeds,
            measure,
        }),
        cx,
    );
    let view_lines = editor.view_lines.clone();
    let view_line_count = view_lines.line_count().max(1);
    let snapshot = editor.snapshot.clone();

    // Code lens zones follow font and zoom changes (Monaco `updateHeight`).
    editor.update_code_lens_heights();
    // View zones (Monaco `ViewZones._computeWhitespaceProps`): after the
    // last view line of their row, or the one showing `afterColumn`;
    // hidden when the position after them is folded away, unless
    // `showInHiddenAreas`.
    // The shown zones in layout order, their layout and widest minimum
    // width: kept while the zones, their rows and sizes are the same, so a
    // frame without edits (scrolling, a blink) doesn't go over them all.
    let zone_frame = {
        let key = (
            view_lines.generation(),
            editor.model().read(cx).buffer().version(),
            editor.widgets.zones_generation,
        );
        let frame_key = crate::widgets::ZoneFrameKey {
            rows: key,
            sizes_generation: editor.widgets.zone_sizes_generation,
            line_height,
            padding_top: options.padding.top,
        };
        match editor
            .widgets
            .zone_frame
            .as_ref()
            .filter(|frame| frame.key == frame_key)
        {
            Some(frame) => frame.clone(),
            None => {
                let rows = zone_view_rows(editor, &view_lines, key, cx);
                // The last frame's list, to fill again without allocating.
                let reuse = editor
                    .widgets
                    .zone_frame
                    .take()
                    .and_then(|frame| std::rc::Rc::try_unwrap(frame.specs).ok());
                let frame = zone_frame(
                    &editor.widgets.zones,
                    &rows,
                    frame_key,
                    line_height,
                    options.padding.top,
                    reuse.unwrap_or_default(),
                );
                editor.widgets.zone_frame = Some(frame.clone());
                frame
            }
        }
    };
    let zone_specs = zone_frame.specs.clone();
    let zones =
        zone_frame
            .layout
            .clone()
            .with_line_heights(if options.allow_variable_line_heights {
                decoration_line_heights(editor, &view_lines, line_height, cx.entity_id(), cx)
            } else {
                Vec::new()
            });

    // Monaco `ViewLayout._computeContentWidth`: wrapping at the viewport,
    // the content is as wide as its widest line, without
    // `scrollBeyondLastColumn` or the view zones' and overlay widgets' min
    // widths, so there's no horizontal scrolling.
    let viewport_wrapping = layout_info.is_viewport_wrapping;
    // Rough content width from the longest row (at most the wrapping
    // column's); refined by shaped lines below.
    let mut content_width = if viewport_wrapping {
        text_width
    } else {
        metrics.em_width
            * (snapshot
                .summary()
                .longest_row_chars
                // Lines stop rendering after the limit.
                .min(options.stop_rendering_line_after.unwrap_or(u32::MAX))
                .min(wrap_column.unwrap_or(u32::MAX)) as f32
                + options.scroll_beyond_last_column as f32)
    };
    // Monaco `minWidthInPx` and `getMinContentWidthInPx`: view zones and
    // overlay widgets that need a wider scroll range.
    if !viewport_wrapping {
        content_width = content_width.max(zone_frame.min_width);
        for widget in &editor.widgets.overlays {
            content_width = content_width.max(widget.min_content_width);
        }
    }
    let show_hbar = content_width > text_width;

    let lines_height =
        line_height * view_line_count as f32 + zones.total() + options.padding.bottom;
    // Monaco `ViewLayout._getContentHeight`: scrolling beyond the last
    // line, or else room for a shown horizontal scrollbar under it (unless
    // `ignoreHorizontalScrollbarInContentHeight`).
    let hbar_height = if show_hbar
        && options.scrollbar.horizontal != crate::options::ScrollbarVisibility::Hidden
    {
        hbar
    } else {
        px(0.)
    };
    let lines_height = if options.scroll_beyond_last_line
        || options
            .scrollbar
            .ignore_horizontal_scrollbar_in_content_height
    {
        lines_height
    } else {
        lines_height + hbar_height
    };
    let content_height = lines_height
        + if options.scroll_beyond_last_line {
            (viewport_height - line_height - options.padding.bottom).max(px(0.))
        } else {
            px(0.)
        };
    let max_scroll_top = (content_height - viewport_height).max(px(0.));
    let text_height = if show_hbar {
        viewport_height - hbar
    } else {
        viewport_height
    };

    // Where the scroll is before this frame moves it, and the frame's
    // clock (the executor's, so tests can advance it).
    let scroll_before = editor.scroll_position();
    let now = cx.background_executor().now();
    // Middle-click scrolling moves every frame.
    if let Some(session) = editor.animation.middle_scroll.as_mut() {
        let delta = session.frame_delta();
        editor.scroll_top += delta.y;
        editor.scroll_left += delta.x;
        editor.animation.cancel_scroll();
        window.request_animation_frame();
    }

    // Vertical autoscroll before choosing lines.
    let selections = editor.cursors.selections();
    let primary = selections[0].head;
    // The cursors' view positions (Monaco `CursorState.viewState`).
    let view_selections: Vec<Selection> = editor
        .cursor_view_states()
        .iter()
        .map(|state| state.selection())
        .collect();
    // Host block selection mode paints the column selection as one
    // rectangle over all its view lines, including short ones.
    let block_selection = if editor.block_selection_mode() {
        editor.cursors.column_select_data()
    } else {
        None
    };
    let cursor_views: Vec<PointUtf16> = view_selections.iter().map(|s| s.head).collect();
    let primary_view_line = cursor_views[0].row;
    if let Some(offset) = editor.pending_cursor_offset.take() {
        editor.scroll_top = zones.line_y(primary_view_line, line_height) - offset;
        editor.autoscroll_requested = false;
    }
    // Monaco `restoreViewState`: back to the first visible position.
    if let Some((position, delta_top)) = editor.pending_scroll_anchor.take() {
        let position = view_lines
            .rope()
            .clip_point_utf16(position, text::Bias::Left);
        let line = view_lines.to_view(position, false).0;
        editor.scroll_top = zones.line_y(line, line_height) - delta_top;
    }
    if let Some(request) = editor.pending_reveal.take() {
        // Monaco `_computeScrollTopToRevealRange`: the box of the range's
        // lines, or of every cursor's.
        let start = request
            .ranges
            .iter()
            .map(|range| view_lines.to_view(range.start, false).0)
            .min()
            .unwrap_or(0);
        let end = request
            .ranges
            .iter()
            .map(|range| view_lines.to_view(range.end, false).0)
            .max()
            .unwrap_or(0)
            .max(start);
        let surrounding =
            (options.cursor_surrounding_lines as f32).max(if options.sticky_scroll.enabled {
                options.sticky_scroll.max_line_count as f32
            } else {
                0.
            });
        let reveal_request = crate::view::reveal::RevealRequest {
            viewport_top: f32::from(editor.scroll_top),
            viewport_height: f32::from(text_height),
            box_start: f32::from(zones.line_y(start, line_height)),
            box_end: f32::from(zones.line_y(end, line_height) + zones.height(end, line_height)),
            line_height: f32::from(line_height),
            surrounding_lines: surrounding,
            mouse: (request.mouse || request.minimal)
                && options.cursor_surrounding_lines_style
                    == crate::options::CursorSurroundingLinesStyle::Default,
            minimal: request.minimal,
        };
        let top = if request.cursors {
            crate::view::reveal::scroll_top_to_reveal_cursors(reveal_request, request.reveal)
        } else {
            Some(crate::view::reveal::scroll_top_to_reveal(
                reveal_request,
                request.reveal,
            ))
        };
        // Monaco aborts revealing cursors that don't fit, horizontally too.
        if let Some(top) = top {
            let top = px(top).clamp(px(0.), max_scroll_top);
            // Monaco `onRevealRangeRequest`: a line or less jumps.
            let current = editor.scroll_position().y;
            let scroll_type = if (current - top).abs() <= line_height {
                crate::view::reveal::ScrollType::Immediate
            } else {
                request.scroll_type
            };
            editor.apply_scroll_type(scroll_type);
            editor.scroll_top = top;
            editor.pending_reveal_x = None;
            if request.horizontal {
                let multi_line = !request.cursors
                    && request
                        .ranges
                        .first()
                        .is_some_and(|range| range.start.row != range.end.row);
                if multi_line {
                    // Two or more lines: scroll to the start of the lines.
                    editor.scroll_left = px(0.);
                } else {
                    editor.pending_reveal_x = Some(crate::editor::HorizontalReveal {
                        ranges: request.ranges,
                        cursors: request.cursors,
                        minimal: request.minimal,
                    });
                }
            }
        }
    }
    if editor.autoscroll_requested {
        // Monaco `revealAllCursors`: `cursorSurroundingLines` (or the
        // sticky lines) of context, unless a mouse gesture moved them.
        let mouse = editor.autoscroll_from_mouse
            && options.cursor_surrounding_lines_style
                == crate::options::CursorSurroundingLinesStyle::Default;
        let surrounding =
            (options.cursor_surrounding_lines as f32).max(if options.sticky_scroll.enabled {
                options.sticky_scroll.max_line_count as f32
            } else {
                0.
            });
        let request = |start: u32, end: u32| crate::view::reveal::RevealRequest {
            viewport_top: f32::from(editor.scroll_top),
            viewport_height: f32::from(text_height),
            box_start: f32::from(zones.line_y(start, line_height)),
            box_end: f32::from(zones.line_y(end, line_height) + zones.height(end, line_height)),
            line_height: f32::from(line_height),
            surrounding_lines: if mouse { 0. } else { surrounding },
            mouse,
            minimal: editor.autoscroll_minimal,
        };
        if selections.len() > 1 {
            // Several cursors (Monaco `Cursor.revealAll` with the view
            // selections): the lines from the first selection to the last,
            // and not at all when they don't fit, horizontally either.
            let (start, end) = selections.iter().fold((u32::MAX, 0), |(start, end), s| {
                (
                    start.min(view_lines.to_view(s.start(), false).0),
                    end.max(view_lines.to_view(s.end(), false).0),
                )
            });
            let top = crate::view::reveal::scroll_top_to_reveal_cursors(
                request(start, end),
                crate::view::reveal::RevealType::Simple,
            );
            if let Some(top) = top {
                editor.scroll_top = cursor_reveal_top(editor, px(top), max_scroll_top, line_height);
                if !editor.autoscroll_vertical_only {
                    editor.pending_reveal_x = Some(crate::editor::HorizontalReveal {
                        ranges: selections.iter().map(|s| s.start()..s.end()).collect(),
                        cursors: true,
                        minimal: editor.autoscroll_minimal,
                    });
                }
            }
            // The horizontal reveal is `pending_reveal_x`'s.
            editor.autoscroll_requested = false;
            editor.autoscroll_vertical_only = false;
        } else {
            // One cursor: its position, as a single range.
            let top = crate::view::reveal::scroll_top_to_reveal(
                request(primary_view_line, primary_view_line),
                crate::view::reveal::RevealType::Simple,
            );
            editor.scroll_top = cursor_reveal_top(editor, px(top), max_scroll_top, line_height);
        }
    }
    editor.scroll_top = editor.scroll_top.clamp(px(0.), max_scroll_top);
    // Monaco `smoothScrolling`: animate to the new position.
    let (shown_top, scrolling) = editor.animation.scroll_top_position(
        scroll_before.y,
        editor.scroll_top,
        viewport_height,
        options.smooth_scrolling,
        now,
    );
    if scrolling {
        window.request_animation_frame();
    }
    let scroll_top = shown_top.clamp(px(0.), max_scroll_top);
    editor.last_cursor_offset = Some(zones.line_y(primary_view_line, line_height) - scroll_top);

    let first_line = zones.line_at(scroll_top, line_height, view_line_count);
    let last_line = zones.line_at(scroll_top + viewport_height, line_height, view_line_count);
    let segments: Vec<RowSegment> = (first_line..=last_line)
        .map(|view_line| {
            let mut segment = row_segment(&view_lines, view_line);
            // Monaco `stopRenderingLineAfter`: very long lines are cut off.
            if let Some(limit) = options.stop_rendering_line_after {
                let len = segment.columns.end - segment.columns.start;
                if len > limit {
                    segment.overflow = len - limit;
                    segment.columns.end = segment.columns.start + limit;
                    segment.is_last_segment = true;
                }
            }
            segment
        })
        .collect();

    let marked = editor.marked_range_points();
    let marked_active = editor.marked_selection_points();
    let (visible_start, visible_end) = match (segments.first(), segments.last()) {
        (Some(first), Some(last)) => (
            snapshot.point_to_offset(text::Point::new(first.row, 0)),
            snapshot.point_to_offset(text::Point::new(last.row, u32::MAX)),
        ),
        _ => (0, 0),
    };
    if let (Some(first), Some(last)) = (segments.first(), segments.last()) {
        editor.refresh_semantic_tokens(first.row..last.row + 1, cx);
    }
    let highlights = {
        let model = editor.model().clone();
        let model = model.read(cx);
        HighlightSource::new(model).map_or_else(Vec::new, |source| {
            source.highlights_cached(
                &theme,
                visible_start..visible_end,
                Some(&mut editor.highlight_query_cache),
            )
        })
    };
    editor.highlight_query_cache.drop_retired(cx);
    let highlights = editor.merge_semantic_tokens(highlights, visible_start..visible_end, cx);
    let editor_id = cx.entity_id();
    let decorations = editor.model().update(cx, |model, _| {
        model.decorations_in_range(visible_start..visible_end, Some(editor_id))
    });
    // Monaco `filterValidationDecorations` and `filterFontDecorations`.
    let filter = editor.view_decoration_filter();
    let decorations: Vec<_> = {
        let model = editor.model().read(cx);
        decorations
            .into_iter()
            .filter(|d| filter.keeps(&d.options) && model.is_decoration_visible(d))
            .collect()
    };
    // Decorations in model points.
    let decoration_points: Vec<(PointUtf16, PointUtf16, &crate::decorations::Decoration)> =
        decorations
            .iter()
            .map(|d| {
                (
                    snapshot.offset_to_point_utf16(d.range.start),
                    snapshot.offset_to_point_utf16(d.range.end),
                    d,
                )
            })
            .collect();
    // Monaco `ghost-text-hidden`: the rows whose end moved below their
    // ghost text, as of the decorations above.
    let ghost_hidden = editor.ghost_text_hidden_rows();
    // Monaco `bracketPairColorization`.
    editor.refresh_bracket_colors(cx);
    editor.refresh_links(cx);
    editor.refresh_ghost_text(cx);
    editor.refresh_code_lenses(cx);
    editor.refresh_inline_values(cx);
    // Small documents that fit the viewport cannot scroll, so a sticky
    // model would never be displayed; skip its background symbol scan.
    let scrollable = lines_height > viewport_height || options.scroll_beyond_last_line;
    editor.refresh_sticky_model(scrollable, cx);
    editor.refresh_colors(cx);
    editor.refresh_section_headers(cx);
    editor.check_unusual_line_terminators(window, cx);
    editor.refresh_unicode_highlights(cx);
    editor.refresh_post_edit(cx);
    // Injected text these added (ghost text) is in the view lines' columns
    // from the next frame.
    if editor.sync_injected_text(&[], cx) {
        window.request_animation_frame();
    }
    // Each shown row's byte range and text, read once (segments are in
    // row order); only as far as its segments go, as a long line stops
    // rendering early.
    let mut row_texts: Vec<(u32, Range<usize>, String)> = Vec::new();
    for (ix, segment) in segments.iter().enumerate() {
        if row_texts.last().map(|(row, _, _)| *row) != Some(segment.row) {
            let range = snapshot.line_range(segment.row);
            let end_column = segments[ix..]
                .iter()
                .take_while(|s| s.row == segment.row)
                .map(|s| s.columns.end)
                .max()
                .unwrap_or(0);
            let text = line_prefix(snapshot.rope(), segment.row, range.clone(), end_column);
            row_texts.push((segment.row, range, text));
        }
    }
    let row_text = |row: u32| {
        let (_, range, text) = &row_texts[row_texts.partition_point(|(r, _, _)| *r < row)];
        (range.clone(), text.as_str())
    };
    // Only the drawn parts of lines (long ones stop rendering early).
    let mut rendered: Vec<Range<usize>> = Vec::new();
    for segment in &segments {
        let (line_range, text) = row_text(segment.row);
        let start = line_range.start + utf16_column_to_byte(text, segment.columns.start);
        let end = line_range.start + utf16_column_to_byte(text, segment.columns.end);
        match rendered.last_mut() {
            // Adjacent segments, or the next row after a line break.
            Some(last) if start <= last.end + 2 => last.end = last.end.max(end),
            _ => rendered.push(start..end),
        }
    }
    let bracket_colors: Vec<_> = rendered
        .iter()
        .flat_map(|range| editor.bracket_colors_in(range.clone(), cx))
        .collect();
    // Reuse shaped line layouts whose row text, styling, decorations and
    // metrics are unchanged (cursor moves, window repaints, edits on other
    // rows). The base key invalidates everything when theme/options/font or
    // the model changes.
    editor.line_layout_cache.begin_frame(LineRenderBase {
        model_id: editor.model().entity_id(),
        theme: theme.clone(),
        options: options.clone(),
        tab_size,
        metrics: LineMetricsKey::from_metrics(&metrics),
    });
    let line_cache = &mut editor.line_layout_cache;
    let mut highlight_ix = 0;
    let mut lines = Vec::with_capacity(segments.len());
    // The widest shaped line (Monaco `_maxLineWidth`), when wrapping at the
    // viewport.
    let mut max_line_width = px(0.);
    for segment in &segments {
        let (line_range, row_text) = row_text(segment.row);
        while highlight_ix < highlights.len() && highlights[highlight_ix].0.end <= line_range.start
        {
            highlight_ix += 1;
        }
        let row_highlights: Vec<(Range<usize>, TokenStyle)> = highlights[highlight_ix..]
            .iter()
            .take_while(|(range, _)| range.start < line_range.end)
            .map(|(range, style)| {
                let start = range.start.max(line_range.start) - line_range.start;
                let end = range.end.min(line_range.end) - line_range.start;
                (start..end, *style)
            })
            .collect();
        // High contrast themes box the composition instead (below).
        // The composition's columns on this row (it may span rows), with
        // the IME's selected part.
        let row_columns = |range: &Range<PointUtf16>| {
            (range.start.row <= segment.row && segment.row <= range.end.row).then(|| {
                let start = if range.start.row == segment.row {
                    range.start.column
                } else {
                    0
                };
                let end = if range.end.row == segment.row {
                    range.end.column
                } else {
                    u32::MAX
                };
                start..end
            })
        };
        let marked_cols = marked
            .as_ref()
            .filter(|_| !theme.high_contrast)
            .and_then(|range| {
                let active = marked_active.as_ref().and_then(row_columns);
                row_columns(range).map(|columns| (columns, active, colors.ime_underline))
            });
        // Decoration text styles override syntax colors; injected text goes
        // before/after decorated ranges.
        let (decoration_styles, mut injections, fonts) = decoration_styles_and_injections(
            segment.row,
            line_range.clone(),
            &bracket_colors,
            &decoration_points,
            &options,
            &colors,
        );
        // Monaco's `mtkoverflow`: "Show more (1.9 MB)" where it stops.
        if segment.overflow > 0 {
            injections.retain(|(column, _, _, _)| *column <= segment.columns.end);
            injections.push((
                segment.columns.end,
                true,
                InjectedText {
                    content: format!("Show more ({})", overflow_size(segment.overflow)).into(),
                    style: TokenStyle {
                        foreground: Some(colors.button_foreground),
                        ..Default::default()
                    },
                    background: Some(colors.button_background),
                    swatch: None,
                    // The line is shaped around its padding and border.
                    text_box: Some(OVERFLOW_CHIP_BOX),
                    ..Default::default()
                },
                None,
            ));
        }
        let row_highlights = if decoration_styles.is_empty() {
            row_highlights
        } else {
            overlay_styles(&row_highlights, &decoration_styles)
        };
        // Monaco's `inline-selected-text`: selected text in
        // `editor.selectionForeground`, in high-contrast themes only.
        let row_highlights = match inline_selected_text_color(&theme) {
            Some(foreground) => {
                let rope = snapshot.rope();
                let mut selected: Vec<(Range<usize>, TokenStyle)> = selections
                    .iter()
                    .filter(|s| {
                        !s.is_empty() && s.start().row <= segment.row && segment.row <= s.end().row
                    })
                    .map(|s| {
                        let start = if s.start().row == segment.row {
                            rope.point_utf16_to_offset(s.start()) - line_range.start
                        } else {
                            0
                        };
                        let end = if s.end().row == segment.row {
                            rope.point_utf16_to_offset(s.end()) - line_range.start
                        } else {
                            line_range.len()
                        };
                        (
                            start..end,
                            TokenStyle {
                                foreground: Some(foreground),
                                ..Default::default()
                            },
                        )
                    })
                    .collect();
                if selected.is_empty() {
                    row_highlights
                } else {
                    selected.sort_by_key(|(range, _)| range.start);
                    overlay_styles(&row_highlights, &selected)
                }
            }
            None => row_highlights,
        };
        let hidden_segment;
        let segment = match ghost_hidden
            .iter()
            .find(|(row, _)| *row == segment.row)
            .and_then(|(_, from)| hide_segment_from(segment, *from))
        {
            Some(hidden) => {
                hidden_segment = hidden;
                &hidden_segment
            }
            None => segment,
        };
        let line_key = hash_line_layout_inputs(
            segment,
            row_text,
            &row_highlights,
            &fonts,
            &injections,
            marked_cols.as_ref(),
        );
        let line = line_cache.get_line(line_key, || {
            layout_segment(
                row_text,
                segment,
                tab_size,
                &metrics,
                colors.foreground,
                &row_highlights,
                &fonts,
                &injections,
                marked_cols,
                window,
            )
        });
        // Monaco `scrollBeyondLastColumn`, when not wrapping at the
        // viewport.
        if viewport_wrapping {
            max_line_width = max_line_width.max(line.width());
        } else {
            content_width = content_width
                .max(line.width() + metrics.em_width * options.scroll_beyond_last_column as f32);
        }
        lines.push(line);
    }
    if viewport_wrapping {
        content_width = wrapped_content_width(
            max_line_width,
            text_width,
            vbar,
            metrics.em_width,
            options.minimap.enabled && !minimap_left,
        );
    }

    // Horizontal autoscroll to the cursor (several cursors reveal through
    // `pending_reveal_x`).
    let max_scroll_left = (content_width - text_width).max(px(0.));
    if std::mem::take(&mut editor.autoscroll_vertical_only) {
        editor.autoscroll_requested = false;
    }
    if editor.autoscroll_requested {
        let primary_x = lines
            .iter()
            .find(|line| line.view_line == primary_view_line)
            .map(|line| line.x_for_column(primary.column))
            .unwrap_or(px(0.));
        // Monaco `_computeScrollLeftToReveal`: 30px of room on the left,
        // `revealHorizontalRightPadding` on the right, and none for a
        // minimal reveal (mouse clicks).
        let (left_pad, right_pad) = if editor.autoscroll_minimal {
            (px(0.), px(0.))
        } else {
            (px(30.), options.reveal_horizontal_right_padding)
        };
        if primary_x - left_pad < editor.scroll_left {
            editor.scroll_left = (primary_x - left_pad).max(px(0.));
        } else if primary_x + right_pad > editor.scroll_left + text_width {
            editor.scroll_left = primary_x + right_pad - text_width;
        }
        editor.autoscroll_requested = false;
    }
    if let Some(request) = editor.pending_reveal_x.take()
        && let Some(left) = scroll_left_to_reveal(
            &request,
            &lines,
            editor.scroll_left,
            text_width,
            options.reveal_horizontal_right_padding,
        )
    {
        editor.scroll_left = left;
    }
    editor.scroll_left = editor.scroll_left.clamp(px(0.), max_scroll_left);
    // Monaco `smoothScrolling` animates both axes.
    let (shown_left, scrolling) = editor.animation.scroll_left_position(
        scroll_before.x,
        editor.scroll_left,
        text_width,
        options.smooth_scrolling,
        now,
    );
    if scrolling {
        window.request_animation_frame();
    }
    editor.ensure_smooth_scroll_task(cx);
    let scroll_left = shown_left.clamp(px(0.), max_scroll_left);

    let text_bounds = Bounds::new(
        point(bounds.left() + gutter_width, bounds.top()),
        size(text_width, text_height),
    );

    let scrollbar_options = options.scrollbar;
    let vertical_scrollbar = (max_scroll_top > px(0.)).then(|| {
        let bar = Bounds::new(
            point(bounds.right() - vbar, bounds.top()),
            size(vbar, viewport_height),
        );
        // Monaco's arrows take `arrowSize` at each end, as
        // `layoutInfo.overviewRuler` assumes.
        let arrow = if scrollbar_options.vertical_has_arrows {
            scrollbar_options.arrow_size
        } else {
            px(0.)
        };
        let track = Bounds::new(
            point(bar.left(), bar.top() + arrow),
            size(vbar, (viewport_height - arrow * 2.).max(px(0.))),
        );
        let thumb_height = slider_size(track.size.height, viewport_height, content_height);
        let travel = track.size.height - thumb_height;
        let thumb_top = track.top() + travel * (scroll_top / max_scroll_top);
        // Monaco centers a `verticalSliderSize` slider in the bar.
        let slider = scrollbar_options
            .vertical_slider_size
            .unwrap_or(vbar)
            .min(vbar);
        ScrollbarLayout {
            bar,
            track,
            thumb: Bounds::new(
                point(track.left() + (vbar - slider) / 2., thumb_top),
                size(slider, thumb_height),
            ),
            ratio: max_scroll_top / travel.max(px(1.)),
            arrows: scrollbar_options.vertical_has_arrows.then(|| {
                [
                    Bounds::new(bar.origin, size(vbar, arrow)),
                    Bounds::new(point(bar.left(), bar.bottom() - arrow), size(vbar, arrow)),
                ]
            }),
            interactive: scrollbar_options.vertical != crate::options::ScrollbarVisibility::Hidden,
        }
    });
    let horizontal_scrollbar = show_hbar.then(|| {
        let bar = Bounds::new(
            point(text_bounds.left(), bounds.bottom() - hbar),
            size(text_width, hbar),
        );
        let arrow = if scrollbar_options.horizontal_has_arrows {
            scrollbar_options.arrow_size
        } else {
            px(0.)
        };
        let track = Bounds::new(
            point(bar.left() + arrow, bar.top()),
            size((text_width - arrow * 2.).max(px(0.)), hbar),
        );
        let thumb_width = slider_size(track.size.width, text_width, content_width);
        let travel = track.size.width - thumb_width;
        let thumb_left = track.left()
            + if max_scroll_left > px(0.) {
                travel * (scroll_left / max_scroll_left)
            } else {
                px(0.)
            };
        let slider = scrollbar_options
            .horizontal_slider_size
            .unwrap_or(hbar)
            .min(hbar);
        ScrollbarLayout {
            bar,
            track,
            thumb: Bounds::new(
                point(thumb_left, track.top() + (hbar - slider) / 2.),
                size(thumb_width, slider),
            ),
            ratio: max_scroll_left / travel.max(px(1.)),
            arrows: scrollbar_options.horizontal_has_arrows.then(|| {
                [
                    Bounds::new(bar.origin, size(arrow, hbar)),
                    Bounds::new(point(bar.right() - arrow, bar.top()), size(arrow, hbar)),
                ]
            }),
            interactive: scrollbar_options.horizontal
                != crate::options::ScrollbarVisibility::Hidden,
        }
    });
    // Monaco reveals `auto` scrollbars whenever the view scrolls.
    if editor
        .layout
        .as_ref()
        .is_some_and(|l| l.scroll_top != scroll_top || l.scroll_left != scroll_left)
    {
        editor.animation.scrollbars.revealed_at = Some(web_time::Instant::now());
    }
    // Monaco `minimap.autohide: scroll` shows it while scrolling: when the
    // scroll top or the scroll height changes (`onScrollChanged`).
    let scroll_height = content_height.max(viewport_height);
    if editor
        .layout
        .as_ref()
        .is_some_and(|l| l.scroll_top != scroll_top || l.scroll_height != scroll_height)
    {
        editor.animation.minimap.scrolled_at = Some(web_time::Instant::now());
    }

    // Fold controls and placeholders.
    let mut fold_controls = Vec::new();
    let mut fold_placeholders = Vec::new();
    let mut fold_placeholder_bounds = Vec::new();
    let mut fold_highlights: Vec<DecorationQuad> = Vec::new();
    if options.folding {
        let collapsed = editor.folds.collapsed_rows();
        // Monaco draws the control as a line decoration (`.cldr`): the
        // whole line decorations column, its codicon centered, with
        // `folding.css`'s 2px left margin.
        let left = bounds.left() + glyph_width + numbers_width + px(2.);
        let control_width = line_decorations_width + folding_width;
        // Monaco `showFoldingControls: never` has no controls, collapsed
        // regions' included.
        for line in lines
            .iter()
            .filter(|line| line.columns.start == 0 && folding_width > px(0.))
        {
            let top = bounds.top() + zones.line_y(line.view_line, line_height) - scroll_top;
            let height = zones.height(line.view_line, line_height);
            let is_collapsed = collapsed.iter().any(|(start, _)| *start == line.row);
            let range = editor.folds.range_starting_at(line.row);
            if is_collapsed || range.is_some() {
                fold_controls.push(FoldControl {
                    row: line.row,
                    bounds: Bounds::new(point(left, top), size(control_width, height)),
                    collapsed: is_collapsed,
                    manual: range.is_some_and(|range| !range.is_provided()),
                });
            }
        }
        for line in lines.iter().filter(|line| line.is_last_segment) {
            if collapsed.iter().any(|(start, _)| *start == line.row) {
                // Centered on taller lines, with the text.
                let top = bounds.top() + zones.line_y(line.view_line, line_height) - scroll_top
                    + (zones.height(line.view_line, line_height) - line_height) / 2.;
                // Monaco `.inline-folded:after`: "⋯" after the text, with
                // a 0.2em margin each side.
                let margin = metrics.font_size * 0.2;
                let x = text_bounds.left() - scroll_left + line.width() + margin;
                fold_placeholders.push((x, top));
                fold_placeholder_bounds.push((
                    line.row,
                    Bounds::new(point(x, top), size(metrics.em_width, line_height)),
                ));
            }
        }
        // Monaco `foldingHighlight`: the collapsed regions' first lines, a
        // whole-line `folded-background` decoration painted with the others.
        if options.folding_highlight {
            for line in lines.iter() {
                if collapsed.iter().any(|(start, _)| *start == line.row) {
                    let top = bounds.top() + zones.line_y(line.view_line, line_height) - scroll_top;
                    fold_highlights.push((
                        Bounds::new(
                            point(text_bounds.left(), top),
                            size(
                                text_bounds.size.width,
                                zones.height(line.view_line, line_height),
                            ),
                        ),
                        Some(colors.fold_background),
                        None,
                    ));
                }
            }
        }
    }
    // Monaco `folding.css`: the expanded regions' controls show with
    // `always`, else fade in over 0.5s while the mouse is over the gutter.
    let fold_controls_opacity = match options.show_folding_controls {
        ShowFoldingControls::Always => 1.,
        ShowFoldingControls::Mouseover => {
            let (opacity, fading) = editor.animation.folding.update(editor.gutter_hovered);
            if fading {
                window.request_animation_frame();
            }
            opacity
        }
        ShowFoldingControls::Never => 0.,
    };

    // Monaco `ScrollDecorationViewPart`, with `scrollbar.useShadows`: a
    // shadow along the top once scrolled, across the editor except a
    // vertical scrollbar right of the minimap.
    let scroll_decoration = (options.scrollbar.use_shadows && scroll_top > px(0.)).then(|| {
        let minimap = layout_info.minimap;
        let minimap_right = minimap.render_minimap != crate::layout_info::RenderMinimap::None
            && !(minimap.minimap_width > px(0.) && minimap.minimap_left == px(0.));
        let right = if minimap_right {
            bounds.right() - layout_info.vertical_scrollbar_width
        } else {
            bounds.right()
        };
        Bounds::new(
            bounds.origin,
            size(right - bounds.left(), px(SCROLL_SHADOW_HEIGHT)),
        )
    });
    let mut layout = EditorLayout {
        bounds,
        gutter_width,
        glyph_margin_width: glyph_width,
        line_numbers_width: numbers_width,
        text_bounds,
        metrics: metrics.clone(),
        scroll_top,
        scroll_left,
        max_scroll: point(max_scroll_left, max_scroll_top),
        content_height: lines_height,
        scroll_height,
        // Monaco counts the vertical scrollbar in (`_computeContentWidth`).
        content_width: content_width + vbar,
        layout_info,
        scroll_decoration,
        lines,
        fold_controls,
        fold_placeholders: fold_placeholder_bounds,
        zones: zones.clone(),
        widget_bounds: Vec::new(),
        widget_kinds: Vec::new(),
        widget_views: Vec::new(),
        widget_captures_wheel: Vec::new(),
        lightbulb: None,
        minimap: None,
        minimap_paint: None,
        sticky_lines: Vec::new(),
        sticky_layouts: Vec::new(),
        sticky_numbers: Vec::new(),
        sticky_height: px(0.),
        sticky_fold_controls_opacity: 0.,
        sticky_fold_controls_shown: false,
        vertical_scrollbar,
        horizontal_scrollbar,
        line_number_labels: Vec::new(),
        cursors: (Vec::new(), false),
        view_selections: Vec::new(),
        block_selection: None,
        wrap_indicators: Vec::new(),
        whitespace_marks: Vec::new(),
        line_highlights: Vec::new(),
        line_number_styles: Vec::new(),
        glyphs_drawn: Vec::new(),
        glyph_lanes: Default::default(),
        gutter_bars: Vec::new(),
    };

    // Minimap (Monaco `Minimap`), sized per `minimap.size`
    // (`EditorLayoutInfoComputer`).
    if minimap_width > px(0.) {
        let minimap_bounds = Bounds::new(
            if minimap_left {
                full_bounds.origin
            } else {
                point(bounds.right() - vbar - minimap_width, bounds.top())
            },
            size(minimap_width, viewport_height),
        );
        // View zones in the viewport, besides the top padding (Monaco
        // `whitespaceViewportData`).
        let first_gap = zone_specs.partition_point(|zone| zone.after + 1 < first_line as i64);
        let whitespace_gaps = zone_specs[first_gap..]
            .iter()
            .take_while(|zone| zone.after <= last_line as i64)
            .any(|zone| zone.height > px(0.));
        let (minimap, paint) = crate::minimap::prepaint(
            editor,
            crate::minimap::MinimapInput {
                options: &options,
                info: layout.layout_info.minimap,
                bounds: minimap_bounds,
                editor_bounds: full_bounds,
                view_lines: &view_lines,
                snapshot: &snapshot,
                theme: &theme,
                zones: &zones,
                line_height,
                viewport_height,
                scroll_top,
                max_scroll_top,
                scroll_left,
                max_scroll_left,
                first_line,
                last_line,
                whitespace_gaps,
                tab_size,
                wrap_column,
                selections: &selections,
            },
            window,
            cx,
        );
        layout.minimap = Some(minimap);
        layout.minimap_paint = Some(std::sync::Arc::new(paint));
    }

    // Sticky scroll: headers of the fold ranges enclosing the top of the
    // viewport (Monaco `stickyScroll`; see `sticky_model`).
    let mut sticky_shaped: Vec<(usize, Pixels, LineLayout, Option<ShapedLine>)> = Vec::new();
    let mut sticky_height = px(0.);
    // Monaco: no sticky scroll for models too large to tokenize.
    if options.sticky_scroll.enabled && !options.single_line && !too_large && scroll_top > px(0.) {
        // Monaco `_renderStickyScroll` renders only while the sticky model
        // is for the current text: until it's recomputed after an edit, the
        // widget keeps what it last drew (rows and text), wherever it
        // scrolls.
        let stale = !editor.sticky_model_is_current(cx);
        if stale && let Some(previous) = editor.layout.as_ref() {
            let shift = bounds.origin - previous.bounds.origin;
            for (ix, (line, shaped)) in previous
                .sticky_lines
                .iter()
                .zip(&previous.sticky_layouts)
                .enumerate()
            {
                let top = line.bounds.top() - previous.bounds.top();
                let mut line = *line;
                line.bounds.origin += shift;
                if let Some(fold) = line.fold.as_mut() {
                    fold.bounds.origin += shift;
                }
                line.origin_x = if options.sticky_scroll.scroll_with_editor {
                    layout.text_origin_x()
                } else {
                    text_bounds.left()
                };
                let number = previous.sticky_numbers.get(ix).cloned().flatten();
                layout.sticky_lines.push(line);
                layout.sticky_layouts.push(shaped.clone());
                layout.sticky_numbers.push(number.clone());
                sticky_shaped.push((ix, top, shaped.clone(), number));
            }
            sticky_height = previous.sticky_height;
        } else {
            let elements = editor.sticky_elements();
            let first_row = view_lines
                .view_line(zones.line_at(scroll_top, line_height, view_line_count))
                .row;
            let last_row = view_lines
                .view_line(zones.line_at(
                    scroll_top + viewport_height,
                    line_height,
                    view_line_count,
                ))
                .row;
            let line_count = snapshot.line_count();
            let lh = f32::from(line_height);
            let candidates = crate::sticky_model::candidates_intersecting(
                &elements,
                (first_row, last_row),
                view_lines.hidden(),
                line_count,
                &|_| lh,
            );
            // Monaco `getTopForLineNumber` and `getBottomForLineNumber`: a
            // hidden row is where the line it's folded into ends.
            let view_line_count = view_lines.line_count();
            let top_of = |row: u32| {
                let line = view_lines.first_view_line_of_row(row);
                let line = if view_lines.is_row_hidden(row) {
                    line.saturating_sub(1)
                } else {
                    line.min(view_line_count.saturating_sub(1))
                };
                f32::from(zones.line_y(line, line_height))
            };
            let bottom_of = |row: u32| {
                let line = view_lines.first_view_line_of_row(row + 1).saturating_sub(1);
                f32::from(zones.line_y(line, line_height) + zones.height(line, line_height))
            };
            let state = crate::sticky_model::find_scroll_widget_state(
                &candidates,
                crate::sticky_model::max_sticky_lines(
                    f32::from(viewport_height),
                    lh,
                    options.sticky_scroll.max_line_count,
                ),
                f32::from(scroll_top),
                &top_of,
                &bottom_of,
            );
            let collapsed_rows = editor.folds.collapsed_rows();
            let editor_id = cx.entity_id();
            let filter = editor.view_decoration_filter();
            let count = state.start_rows.len();
            // Monaco's sticky widget clips its lines to its height, which the
            // pushed last line shrinks (`_renderRootNode`).
            sticky_height = line_height * count as f32 + px(state.last_line_relative_position);
            for (ix, start_row) in state.start_rows.iter().enumerate() {
                // Monaco: Shift over a sticky line shows the scope's end.
                let row = match editor.sticky.show_end {
                    Some(end) if end == ix => state.end_rows[ix],
                    _ => *start_row,
                };
                if row >= line_count {
                    continue;
                }
                let collapsed = collapsed_rows.iter().any(|(start, _)| *start == row);
                // Monaco `_updatePosition`: the last line slides up under the
                // ones above as its scope scrolls out (a collapsed one a pixel
                // less).
                let top = if ix + 1 == count {
                    line_height * ix as f32
                        + px(state.last_line_relative_position)
                        + if collapsed { px(1.) } else { px(0.) }
                } else {
                    line_height * ix as f32
                };
                let segment = row_segment(&view_lines, view_lines.first_view_line_of_row(row));
                let line_range = snapshot.line_range(row);
                // Monaco renders sticky lines with their inline decorations and
                // injected text (`RenderedStickyLine`), so they line up with the
                // real lines.
                let (row_highlights, injections, fonts) = {
                    let row_highlights = editor.sticky_row_highlights(row, cx);
                    let row_decorations: Vec<_> = editor.model().update(cx, |model, _| {
                        model
                            .decorations_in_range(line_range.clone(), Some(editor_id))
                            .into_iter()
                            .filter(|d| filter.keeps(&d.options) && model.is_decoration_visible(d))
                            .collect()
                    });
                    let points: Vec<_> = row_decorations
                        .iter()
                        .map(|d| {
                            (
                                snapshot.offset_to_point_utf16(d.range.start),
                                snapshot.offset_to_point_utf16(d.range.end),
                                d,
                            )
                        })
                        .collect();
                    let brackets = editor.bracket_colors_in(line_range.clone(), cx);
                    let (styles, injections, fonts) = decoration_styles_and_injections(
                        row,
                        line_range.clone(),
                        &brackets,
                        &points,
                        &editor.options,
                        &colors,
                    );
                    let row_highlights = if styles.is_empty() {
                        row_highlights
                    } else {
                        overlay_styles(&row_highlights, &styles)
                    };
                    (row_highlights, injections, fonts)
                };
                let shaped = layout_segment(
                    &snapshot.line(segment.row),
                    &segment,
                    tab_size,
                    &metrics,
                    colors.foreground,
                    &row_highlights,
                    &fonts,
                    &injections,
                    None,
                    window,
                );
                // Monaco's sticky line numbers: absolute (every 10th with
                // `interval`), relative, or none for `off` and custom labels.
                let label = match &options.line_numbers {
                    LineNumbers::On => Some((row + 1).to_string()),
                    LineNumbers::Interval if (row + 1) % 10 == 0 => Some((row + 1).to_string()),
                    LineNumbers::Relative => Some(primary.row.abs_diff(row).to_string()),
                    _ => None,
                };
                let number = label.map(|label| {
                    let mut shaped = window.text_system().shape_line(
                        label.clone().into(),
                        metrics.font_size,
                        &[run(label.len(), &metrics.number_font, colors.line_number)],
                        None,
                    );
                    space_letters(&mut shaped, metrics.letter_spacing);
                    shaped
                });
                // Monaco `_renderFoldingIconForLine`: with folding on and
                // `showFoldingControls` not `never`, on a folding range's
                // header, 26px wide after the line numbers (with a 2px margin).
                let fold = (folding_width > px(0.)
                    && editor.folds.range_starting_at(row).is_some())
                .then(|| FoldControl {
                    row,
                    bounds: Bounds::new(
                        point(
                            bounds.left() + glyph_width + numbers_width + px(2.),
                            bounds.top() + top,
                        ),
                        size(px(26.), line_height),
                    ),
                    collapsed,
                    // Monaco's `StickyFoldingIcon` has only the plain icons.
                    manual: false,
                });
                // The pushed last line only shows above the widget's bottom.
                let line_bounds = Bounds::new(
                    point(bounds.left(), bounds.top() + top),
                    size(gutter_width + text_width, line_height),
                );
                let line_bounds = Bounds::from_corners(
                    line_bounds.origin,
                    point(
                        line_bounds.right(),
                        line_bounds.bottom().min(bounds.top() + sticky_height),
                    ),
                );
                layout.sticky_lines.push(StickyLine {
                    end_row: state.end_rows[ix],
                    row,
                    bounds: line_bounds,
                    fold,
                    origin_x: if options.sticky_scroll.scroll_with_editor {
                        layout.text_origin_x()
                    } else {
                        text_bounds.left()
                    },
                });
                layout.sticky_layouts.push(shaped.clone());
                layout.sticky_numbers.push(number.clone());
                sticky_shaped.push((ix, top, shaped, number));
            }
        }
        layout.sticky_height = sticky_height;
        // Monaco keeps the focused sticky line focused while it shows, else
        // focuses the last one (`_renderStickyScroll`).
        if let Some(focused) = editor.sticky.focused {
            let focused_row = editor
                .layout
                .as_ref()
                .and_then(|l| l.sticky_lines.get(focused))
                .map(|line| line.row);
            editor.sticky.focused = if layout.sticky_lines.is_empty() {
                None
            } else {
                Some(
                    focused_row
                        .and_then(|row| layout.sticky_lines.iter().position(|l| l.row == row))
                        .unwrap_or(layout.sticky_lines.len() - 1),
                )
            };
        }
        // Monaco `StickyScrollWidget._setFoldingHoverListeners`: with
        // `mouseover`, the expanded regions' controls fade in (0.5s) while
        // the mouse is over the sticky line numbers and out after, as the
        // gutter's do; with `always` they show.
        // Monaco `StickyFoldingIcon.setVisible`, which also gives a shown
        // control the hand.
        layout.sticky_fold_controls_shown = match options.show_folding_controls {
            ShowFoldingControls::Always => true,
            ShowFoldingControls::Mouseover => editor.sticky.gutter_hovered,
            ShowFoldingControls::Never => false,
        };
        layout.sticky_fold_controls_opacity = match options.show_folding_controls {
            ShowFoldingControls::Always => 1.,
            ShowFoldingControls::Mouseover => {
                let (opacity, fading) = editor
                    .animation
                    .sticky_folding
                    .update(editor.sticky.gutter_hovered);
                if fading && !layout.sticky_lines.is_empty() {
                    window.request_animation_frame();
                }
                opacity
            }
            ShowFoldingControls::Never => 0.,
        };
    }
    let numbers_right = bounds.left() + glyph_width + numbers_width;

    // Decoration geometry.
    let mut decoration_quads: Vec<DecorationQuad> = Vec::new();
    // Monaco `BlockDecorations`: from above the first line's view zones to
    // after the last line's.
    let mut block_borders: Vec<(Bounds<Pixels>, Hsla, Pixels)> = Vec::new();
    for (start, end, decoration) in &decoration_points {
        let Some(block) = decoration.options.block else {
            continue;
        };
        let first = view_lines.first_view_line_of_row(start.row);
        let end_line = view_lines.first_view_line_of_row(end.row + 1);
        if end_line <= first {
            continue;
        }
        let (top, bottom) = block_extent(
            &block,
            first..end_line,
            start == end,
            &layout.zones,
            line_height,
        );
        let [padding_top, padding_right, padding_bottom, padding_left] = block.padding;
        let text = layout.text_bounds;
        block_borders.push((
            Bounds::from_corners(
                point(
                    text.left() - padding_left,
                    bounds.top() + top - layout.scroll_top - padding_top,
                ),
                point(
                    text.right() + padding_right,
                    bounds.top() + bottom - layout.scroll_top + padding_bottom,
                ),
            ),
            block.border,
            block.border_width,
        ));
    }
    let mut decoration_underlines: Vec<(gpui::Point<Pixels>, Pixels, UnderlineStyle)> = Vec::new();
    let mut marker_marks: Vec<(Bounds<Pixels>, Hsla, Pixels)> = Vec::new();
    // Monaco `nativeEditContext.css`: high contrast themes border the IME
    // composition all round rather than underlining it.
    let composition_boxes: Vec<Bounds<Pixels>> = match &marked {
        Some(range) if editor.theme.high_contrast => layout
            .lines
            .iter()
            .filter_map(|line| {
                let (from, to) = decoration_x_range(line, range.start, range.end)?;
                (to > from).then(|| {
                    Bounds::new(
                        point(
                            layout.text_origin_x() + from,
                            layout.line_top(line.view_line),
                        ),
                        size(to - from, layout.line_height_of(line.view_line)),
                    )
                })
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut gutter_bars: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
    let mut lines_tooltips: Vec<(Bounds<Pixels>, SharedString)> = Vec::new();
    let mut margin_backgrounds: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
    // Monaco's `.cldr` element is `decorationsWidth` wide, the folding
    // column included.
    let lines_decorations_width = line_decorations_width + folding_width;
    let options_line_decorations_width = line_decorations_width;
    let mut glyphs: Vec<(gpui::Point<Pixels>, ShapedLine)> = Vec::new();
    let mut glyph_requests: Vec<GlyphRequest> = Vec::new();
    let mut line_number_colors: Vec<(u32, Hsla)> = Vec::new();
    let origin_x = layout.text_origin_x();
    // Monaco `DecorationsOverlay.prepareRender`: whole-line decorations
    // first, then the others, each in z-index order. The fold background
    // (`folded-background`, z-index 0) is a whole-line one.
    let mut whole_line_quads: Vec<DecorationQuad> = Vec::new();
    let mut fold_highlights = Some(fold_highlights);
    let focused = editor.focus_handle.is_focused(window);
    // Selection highlights fade while the editor isn't focused.
    let faded_ids: Option<std::collections::HashSet<DecorationId>> = {
        let ids = editor.occurrences.selection_decorations();
        (!focused && !ids.is_empty()).then(|| ids.iter().copied().collect())
    };
    let faded = |decoration: &crate::decorations::Decoration| {
        faded_ids
            .as_ref()
            .is_some_and(|ids| ids.contains(&decoration.id))
    };
    let overlays = overlay_ranges(
        &decoration_points,
        |row| snapshot.line_len_utf16(row),
        faded,
    );
    for ((start, end, decoration), overlay) in decoration_points.iter().zip(&overlays) {
        let options = &decoration.options;
        // The gutter's parts (Monaco `LinesDecorationsOverlay`,
        // `MarginViewLineDecorationsOverlay`, `GlyphMarginWidgets`) are on
        // the decoration's own view range, not the `showIfCollapsed`
        // shortened one of the decorations overlay (`overlay`).
        let (view_start, view_end) =
            decoration_view_range(*start, *end, options.is_whole_line, |row| {
                snapshot.line_len_utf16(row)
            });
        if options.is_whole_line
            && options.z_index > 0
            && let Some(fold_highlights) = fold_highlights.take()
        {
            whole_line_quads.extend(fold_highlights);
        }
        let faded = faded(decoration);
        let last_row = overlay.map_or(end.row, |(_, overlay_end)| overlay_end.row.max(end.row));
        for line in layout.lines.iter() {
            if line.row < start.row || line.row > last_row {
                continue;
            }
            let top = layout.line_top(line.view_line);
            let height = layout.line_height_of(line.view_line);
            let text_top = layout.text_top(line.view_line);
            // The decorations overlay part, on the merged range.
            if let Some((start, end)) = overlay
                .as_ref()
                .filter(|(start, end)| start.row <= line.row && line.row <= end.row)
            {
                // A marker's `editorError.background` and the like.
                let background = options.background.or_else(|| {
                    options
                        .severity
                        .and_then(|severity| colors.marker_background(severity))
                });
                // Monaco's `.selectionHighlight` outside `.focused`: half
                // as opaque, no border.
                let (background, border) = if faded {
                    (background.map(|color| color.opacity(0.5)), None)
                } else {
                    (background, options.border)
                };
                if background.is_some() || border.is_some() || options.outline.is_some() {
                    let (range, quads) = if options.is_whole_line {
                        (
                            Some((px(0.) - layout.scroll_left, text_width + layout.scroll_left)),
                            &mut whole_line_quads,
                        )
                    } else {
                        (
                            decoration_x_range(line, *start, *end).map(|range| {
                                normal_decoration_range(
                                    range,
                                    options,
                                    end.row > line.row,
                                    line.is_last_segment,
                                    text_width + layout.scroll_left,
                                    metrics.em_width,
                                )
                            }),
                            &mut decoration_quads,
                        )
                    };
                    if let Some((from, to)) = range {
                        let bounds =
                            Bounds::new(point(origin_x + from, top), size(to - from, height));
                        // An empty piece is Monaco's 0px wide element: only its
                        // outline shows.
                        if (background.is_some() || border.is_some()) && to > from {
                            let border = border.map(|color| {
                                (
                                    color,
                                    options.border_width.unwrap_or(px(1.)),
                                    options.border_style,
                                )
                            });
                            quads.push((bounds, background, border));
                        }
                        // CSS `outline`: outside the box.
                        if let Some((color, width)) = options.outline {
                            quads.push((
                                bounds.dilate(width),
                                None,
                                Some((color, width, BorderStyle::Solid)),
                            ));
                        }
                    }
                }
                // Monaco's `border-left` on an inline decoration: at its start.
                if let Some(border) = options.left_border
                    && line.contains(*start)
                {
                    let x = origin_x + line.x_for_column(start.column) + border.offset;
                    decoration_quads.push((
                        Bounds::new(point(x, top), size(border.width, height)),
                        Some(border.color),
                        None,
                    ));
                }
                // Monaco `squiggly-unnecessary`: a themed underline for unused
                // code without a squiggle.
                // A marker's squiggle is in the theme's color.
                let underline = options.underline.map(|underline| match options.severity {
                    Some(severity) => crate::decorations::DecorationUnderline {
                        color: colors.marker_color(severity),
                        ..underline
                    },
                    None => underline,
                });
                let underline = underline.or_else(|| {
                    (options.unnecessary
                        && editor.options.show_unused
                        && colors.unnecessary_code_border.a > 0.)
                        .then_some(crate::decorations::DecorationUnderline {
                            color: colors.unnecessary_code_border,
                            wavy: false,
                        })
                });
                if let Some(underline) = underline
                    && let Some((from, to)) = decoration_x_range(line, *start, *end)
                {
                    // Monaco draws an empty marker one character wide.
                    let (from, to) = if options.show_if_collapsed {
                        widen_collapsed(from, to, metrics.em_width)
                    } else {
                        (from, from + (to - from).max(metrics.em_width / 2.))
                    };
                    decoration_underlines.push((
                        point(origin_x + from, text_top + line_height - px(3.)),
                        to - from,
                        UnderlineStyle {
                            thickness: px(1.),
                            color: Some(underline.color),
                            wavy: underline.wavy,
                        },
                    ));
                }
                if let Some(severity) = options.severity
                    && let Some((from, to)) = decoration_x_range(line, *start, *end)
                {
                    let (from, to) = widen_collapsed(from, to, metrics.em_width);
                    marker_marks.extend(marker_marks_for(
                        severity,
                        !options.unnecessary && !options.deprecated,
                        (origin_x + from, origin_x + to),
                        text_top + line_height,
                        &colors,
                    ));
                }
            }
            // The gutter's parts (Monaco `LinesDecorationsOverlay`,
            // `MarginViewLineDecorationsOverlay`, `GlyphMarginWidgets`) are
            // on the view lines of the decoration's view range.
            if !segment_intersects(line, view_start, view_end) {
                continue;
            }
            // Monaco `firstLineDecorationClassName`: only on the view
            // range's start line.
            let first_line = options
                .first_line_decoration
                .as_ref()
                .filter(|_| line.contains(view_start));
            let bars = options
                .gutter_bar
                .into_iter()
                .chain(first_line.and_then(|first| first.bar));
            for color in bars {
                let left = bounds.left() + glyph_width + numbers_width + px(2.);
                gutter_bars.push((Bounds::new(point(left, top), size(px(3.), height)), color));
            }
            // Monaco `linesDecorationsTooltip`: the `title` of the element
            // the line decorations area gets.
            if let Some(tooltip) = &options.lines_decorations_tooltip
                && (options.gutter_bar.is_some()
                    || options.lines_decoration_text.is_some()
                    || first_line.is_some())
            {
                lines_tooltips.push((
                    Bounds::new(
                        point(bounds.left() + glyph_width + numbers_width, top),
                        size(lines_decorations_width, height),
                    ),
                    tooltip.clone(),
                ));
            }
            if let Some(color) = options.margin_background {
                margin_backgrounds.push((
                    Bounds::new(point(bounds.left(), top), size(gutter_width, height)),
                    color,
                ));
            }
            let texts = options
                .lines_decoration_text
                .iter()
                .chain(first_line.and_then(|first| first.text.as_ref()));
            for (text, color) in texts {
                // Codicons (the diff editor's `add` / `remove` signs) are
                // 11px, as Monaco's `.insert-sign` / `.delete-sign`.
                let (text, font) = crate::codicons::decoration_text(text, cx);
                let (font, font_size) = match font {
                    Some(font) => (font, px(11.)),
                    None => (metrics.font.clone(), metrics.font_size),
                };
                let shaped = window.text_system().shape_line(
                    text.clone(),
                    font_size,
                    &[run(text.len(), &font, *color)],
                    None,
                );
                let area = options_line_decorations_width;
                let x = bounds.left() + glyph_width + numbers_width + (area - shaped.width) / 2.;
                glyphs.push((point(x, text_top), shaped));
            }
            if line.columns.start == 0
                && let Some(color) = options.line_number_color
            {
                line_number_colors.push((line.row, color));
            }
            // Monaco `_collectDecorationBasedGlyphRenderRequest`: on every
            // view line of the range, and none without the glyph margin
            // (`GlyphMarginWidgets.prepareRender`).
            if let Some((glyph, color)) = &options.glyph
                && layout.glyph_margin_width > px(0.)
            {
                let lane = options.glyph_margin.unwrap_or_default().position;
                glyph_requests.push(GlyphRequest {
                    view_line: line.view_line,
                    lane_index: glyph_lanes.lane_index(line.row, lane),
                    z_index: options.z_index,
                    glyph: Some((glyph.clone(), *color)),
                    widget: None,
                });
            }
        }
    }
    if let Some(fold_highlights) = fold_highlights {
        whole_line_quads.extend(fold_highlights);
    }
    whole_line_quads.append(&mut decoration_quads);
    let decoration_quads = whole_line_quads;
    #[cfg(test)]
    DECORATION_QUADS.with(|quads| *quads.borrow_mut() = decoration_quads.clone());
    // Inlay hints follow the viewport.
    if let (Some(first), Some(last)) = (layout.lines.first(), layout.lines.last()) {
        editor.inlay_hints_viewport(first.row..last.row + 1, cx);
    }

    // The code action lightbulb (Monaco `LightBulbWidget`).
    let mut lightbulb = None;
    let mut lightbulb_title = None;
    let mut placement_row = None;
    if let Some(bulb) = editor.code_actions.lightbulb.clone()
        && editor.options.lightbulb != crate::options::LightbulbMode::Off
    {
        let model = editor.model().read(cx);
        let line_count = snapshot.max_point().row + 1;
        let lines = |row: u32| model.line_content(row);
        let glyph_rows: Vec<u32> = decoration_points
            .iter()
            .filter(|(_, _, d)| d.options.glyph.is_some())
            .map(|(start, _, _)| start.row)
            .collect();
        let placement = crate::code_action::place_lightbulb(
            bulb.position,
            line_count,
            &lines,
            &|row| view_lines.is_row_hidden(row),
            tab_size,
            f32::from(metrics.em_width),
            glyph_rows.contains(&bulb.position.row),
        );
        placement_row = placement.map(|placement| match placement {
            crate::code_action::LightbulbPlacement::Gutter(row)
            | crate::code_action::LightbulbPlacement::Content(row, _) => row,
        });
        let side = line_height.min(px(16.)).max(line_height * 0.8);
        let at = |row: u32| {
            layout
                .lines
                .iter()
                .find(|line| line.row == row && line.columns.start == 0)
        };
        let bounds = match placement {
            Some(crate::code_action::LightbulbPlacement::Gutter(row)) if glyph_width > px(0.) => {
                at(row).map(|line| {
                    let top = layout.text_top(line.view_line) + (line_height - side) / 2.;
                    Bounds::new(
                        point(bounds.left() + (glyph_width - side) / 2., top),
                        size(side, side),
                    )
                })
            }
            // Monaco's gutter bulb is a glyph margin decoration: nothing
            // draws without a glyph margin.
            Some(crate::code_action::LightbulbPlacement::Gutter(_)) => None,
            Some(crate::code_action::LightbulbPlacement::Content(row, column)) => {
                at(row).map(|line| {
                    let top = layout.text_top(line.view_line) + (line_height - side) / 2.;
                    Bounds::new(
                        point(origin_x + line.x_for_column(column), top),
                        size(side, side),
                    )
                })
            }
            None => None,
        };
        lightbulb = bounds.map(|bounds| {
            let icon = crate::code_action::lightbulb_icon(&bulb);
            (
                bounds,
                crate::code_action::lightbulb_color(&colors, icon),
                icon,
            )
        });
        // Monaco's `LightBulbWidget` title, with the Auto Fix and Quick Fix
        // keys; the gutter lightbulb (a glyph decoration) has none.
        let in_gutter = matches!(
            placement,
            Some(crate::code_action::LightbulbPlacement::Gutter(_)) if glyph_width > px(0.)
        );
        // Only under the mouse, where the title can show.
        let hovered = lightbulb
            .as_ref()
            .is_some_and(|(bounds, _, _)| bounds.contains(&window.mouse_position()));
        if hovered && !in_gutter {
            let keys = |action: &dyn gpui::Action| {
                crate::keybinding_label::command_label(action, None, &editor.focus_handle, window)
            };
            let preferred = keys(&crate::actions::AutoFix);
            let quick_fix = keys(&crate::actions::QuickFix);
            lightbulb_title = Some(SharedString::from(crate::code_action::lightbulb_title(
                &bulb,
                preferred.as_deref(),
                quick_fix.as_deref(),
            )));
        }
    }
    layout.lightbulb = lightbulb
        .zip(placement_row)
        .map(|((bounds, _, _), row)| (bounds, row));

    // Monaco `DecorationsOverviewRuler`: a canvas under the vertical
    // scrollbar, between its arrows (`layoutInfo.overviewRuler`), mapping
    // content offsets by `canvasHeight / scrollHeight` so marks line up
    // with the slider.
    let overview_ruler = {
        let position = layout.layout_info.overview_ruler;
        (options.overview_ruler_lanes > 0 && position.width > px(0.)).then(|| {
            use crate::view::overview_ruler as ruler;
            let bounds = Bounds::new(
                point(
                    bounds.right() - position.right - position.width,
                    bounds.top() + position.top,
                ),
                size(position.width, position.height),
            );
            let pixel_ratio = window.scale_factor();
            let geometry = ruler::RulerGeometry::new(
                f32::from(position.width),
                f32::from(position.height),
                pixel_ratio,
                // Monaco `getScrollHeight`: at least the viewport.
                f32::from(content_height.max(viewport_height)),
                f32::from(line_height),
                options.overview_ruler_lanes,
            );
            let offset_of = |line: u32| f32::from(zones.line_y(line, line_height));
            let filter = editor.view_decoration_filter();
            let marker_colors = [
                colors.overview_ruler_error,
                colors.overview_ruler_warning,
                colors.overview_ruler_info,
            ];
            let model = editor.model().clone();
            // Theme color ids resolve against the current theme.
            let theme = editor.theme.clone();
            let key = (
                model.entity_id(),
                model.read(cx).decorations_version(),
                view_lines.generation(),
                filter,
                marker_colors,
                std::sync::Arc::as_ptr(&theme) as usize,
            );
            let mut cache = std::mem::take(&mut editor.overview_ruler_cache);
            // Monaco `getAllOverviewRulerDecorations`: grouped by color, in
            // view lines.
            let groups = cache.groups(key, || {
                let decorations =
                    model.update(cx, |model, _| model.all_decorations(Some(editor_id)));
                let mut groups = ruler::DecorationGroups::default();
                for decoration in decorations {
                    if !filter.keeps(&decoration.options) {
                        continue;
                    }
                    let Some(ruler) = &decoration.options.overview_ruler else {
                        continue;
                    };
                    let lane = ruler.position;
                    // A marker's mark is in the theme's color; a theme
                    // color id is looked up in the theme.
                    let color = match decoration.options.severity {
                        Some(severity) => colors
                            .marker_overview_color(severity)
                            .or_else(|| ruler.resolve(&theme)),
                        None => ruler.resolve(&theme),
                    };
                    let Some(color) = color else {
                        continue;
                    };
                    let view_line = |offset: usize| {
                        view_lines
                            .to_view(snapshot.offset_to_point_utf16(offset), false)
                            .0
                    };
                    groups.accept(
                        color,
                        decoration.options.z_index,
                        view_line(decoration.range.start),
                        view_line(decoration.range.end),
                        ruler::lane_bits(lane),
                    );
                }
                groups.into_sorted()
            });
            let marks = cache.marks(&groups, &zones, &geometry, offset_of);
            // The cursors at 0.7 alpha: `editorCursor.foreground`, or
            // `editorMultiCursor.primary/secondary.foreground` with several,
            // sorted by position.
            let cursors = if options.hide_cursor_in_overview_ruler {
                Vec::new()
            } else {
                let mut cursors: Vec<(PointUtf16, Hsla)> = cursor_views
                    .iter()
                    .enumerate()
                    .map(|(ix, view)| {
                        let color = if cursor_views.len() == 1 {
                            colors.cursor
                        } else if ix == 0 {
                            colors.multi_cursor_primary_foreground
                        } else {
                            colors.multi_cursor_secondary_foreground
                        };
                        (*view, color.opacity(0.7))
                    })
                    .collect();
                cursors.sort_by_key(|(view, _)| *view);
                let cursors: Vec<(u32, Hsla)> = cursors
                    .into_iter()
                    .map(|(view, color)| (view.row, color))
                    .collect();
                ruler::render_cursors(&cursors, &geometry, offset_of)
            };
            let paint = ruler::RulerPaint {
                bounds,
                pixel_ratio,
                // `editorOverviewRuler.background`, else the editor's with
                // the minimap on the right.
                background: colors.overview_ruler_background.or((options.minimap.enabled
                    && options.minimap.side == crate::options::MinimapSide::Right)
                    .then_some(colors.background)),
                canvas_size: (geometry.canvas_width, geometry.canvas_height),
                marks,
                cursors,
                border: options
                    .overview_ruler_border
                    .then_some(colors.overview_ruler_border),
            };
            cache.painted = Some(paint.clone());
            editor.overview_ruler_cache = cache;
            paint
        })
    };

    // Monaco's scrollbar visibility: `auto` shows while hovered, dragged or
    // just scrolled, then fades.
    let dragging = editor.scrollbar_drag;
    let mouse = editor.animation.scrollbars.mouse_position;
    let mut scrollbar_looks = [(0., false, false); 2];
    for (ix, (bar, visibility)) in [
        (layout.vertical_scrollbar, options.scrollbar.vertical),
        (layout.horizontal_scrollbar, options.scrollbar.horizontal),
    ]
    .into_iter()
    .enumerate()
    {
        let Some(bar) = bar else {
            continue;
        };
        let dragged = match dragging {
            Some(crate::editor::ScrollbarDrag::Vertical { .. }) => ix == 0,
            Some(crate::editor::ScrollbarDrag::Horizontal { .. }) => ix == 1,
            None => false,
        };
        let opacity = match visibility {
            crate::options::ScrollbarVisibility::Visible => 1.,
            crate::options::ScrollbarVisibility::Hidden => 0.,
            crate::options::ScrollbarVisibility::Auto => {
                let (opacity, animating) = editor.animation.scrollbars.opacity(dragging.is_some());
                if animating {
                    window.request_animation_frame();
                }
                opacity
            }
        };
        let hovered = mouse.is_some_and(|m| bar.thumb.contains(&m));
        scrollbar_looks[ix] = (opacity, hovered, dragged);
    }

    // Cursors (Monaco `ViewCursors`), at their view positions: a cursor
    // moved to the end of a wrapped segment stays there.
    let cursor_style = if editor.overtype {
        options.overtype_cursor_style
    } else {
        options.cursor_style
    };
    let em_width = metrics.em_width;
    // `editorCursor.*`, or `editorMultiCursor.primary.*`/`secondary.*` with
    // several cursors; the character inside is in the background color,
    // else the caret's opposite.
    let cursor_colors = |ix: usize| {
        let (foreground, background) = if selections.len() == 1 {
            (colors.cursor, colors.cursor_background)
        } else if ix == 0 {
            (
                colors.multi_cursor_primary_foreground,
                colors
                    .multi_cursor_primary_background
                    .or(colors.cursor_background),
            )
        } else {
            (
                colors.multi_cursor_secondary_foreground,
                colors
                    .multi_cursor_secondary_background
                    .or(colors.cursor_background),
            )
        };
        (
            foreground,
            background.unwrap_or_else(|| opposite(foreground)),
        )
    };
    let rope = snapshot.rope();
    let mut cursor_view_lines = Vec::with_capacity(selections.len());
    // (bounds, the character inside, colors) of each cursor on screen.
    let mut cursor_targets = Vec::with_capacity(selections.len());
    let mut cursor_parts = Vec::with_capacity(selections.len());
    for (ix, view) in cursor_views.iter().enumerate() {
        cursor_view_lines.push(view.row);
        let Some(line) = layout.view_line(view.row) else {
            cursor_targets.push(None);
            cursor_parts.push(None);
            continue;
        };
        // Monaco's view column: before injected text there, or as far into
        // it as the cursor stops let a move or click take it.
        let column = view.column.clamp(line.view_start, line.view_end());
        // Monaco `_getGraphemeAwarePosition`: inside a grapheme, the
        // cursor draws at its start, and the character after the cursor on
        // its view line (text or injected text) is the whole grapheme.
        let grapheme = line.grapheme_view_columns(column);
        let column = grapheme.as_ref().map_or(column, |g| g.start);
        let x = layout.text_origin_x() + line.x_for_view_column(column);
        let y = layout.line_top(line.view_line);
        // Monaco's cursor fills a taller line.
        let line_height = layout.line_height_of(line.view_line);
        let next = grapheme.map(|grapheme| {
            // A tab of the text (where its character shows: after any
            // injected text at its column).
            let model = view_lines.to_model(view.row, column);
            let is_tab = view_lines
                .to_view_with_affinity(model, crate::view::injected_text::PositionAffinity::Right)
                == (view.row, column)
                && rope.chars_at(rope.point_utf16_to_offset(model)).next() == Some('\t');
            (grapheme.end, is_tab)
        });
        // Monaco: a tab, the line end or a zero-width character are a
        // half-width character wide.
        let char_width = match next {
            Some((end, false)) => {
                let width = line.x_for_view_column(end) - line.x_for_view_column(column);
                if width < px(1.) { em_width } else { width }
            }
            _ => em_width,
        };
        // Monaco `cursorHeight` for the line styles, centered.
        let line_cursor_height = if options.cursor_height > px(0.) {
            options.cursor_height.min(line_height)
        } else {
            line_height
        };
        let line_y = y + (line_height - line_cursor_height) / 2.;
        let mut shows_character = false;
        let bounds = match cursor_style {
            CursorStyle::Line => {
                let width = options.line_cursor_width(em_width);
                // Monaco draws the character inside a bar wider than 2px.
                shows_character = width > px(2.);
                // Monaco shifts a bar of 2px or more 1px left, between the
                // characters (`paddingLeft`).
                let left = if width >= px(2.) && x - layout.text_origin_x() >= px(1.) {
                    x - px(1.)
                } else {
                    x
                };
                Bounds::new(point(left, line_y), size(width, line_cursor_height))
            }
            CursorStyle::LineThin => {
                Bounds::new(point(x, line_y), size(px(1.), line_cursor_height))
            }
            CursorStyle::Block => {
                shows_character = true;
                Bounds::new(point(x, y), size(char_width, line_height))
            }
            CursorStyle::BlockOutline => Bounds::new(point(x, y), size(char_width, line_height)),
            CursorStyle::Underline => {
                Bounds::new(point(x, y + line_height - px(2.)), size(char_width, px(2.)))
            }
            // Monaco: a 2px box with a 1px bottom border.
            CursorStyle::UnderlineThin => {
                Bounds::new(point(x, y + line_height - px(1.)), size(char_width, px(1.)))
            }
        };
        // The character, drawn in the cursor's background color (not a tab,
        // which shows nothing).
        let glyph = next
            .filter(|(_, is_tab)| shows_character && !is_tab)
            .map(|(end, _)| {
                let start = line.view_index()[(column - line.view_start) as usize];
                let end = line.view_index()[(end - line.view_start) as usize];
                (line.view_line, start..end)
            });
        cursor_targets.push(Some(bounds));
        cursor_parts.push(Some((glyph, cursor_colors(ix))));
    }
    // Monaco `cursorSmoothCaretAnimation`: every cursor slides, in content
    // coordinates so scrolling doesn't animate them.
    let offset = point(
        layout.text_bounds.left() - scroll_left,
        bounds.top() - scroll_top,
    );
    let content: Vec<Option<Bounds<Pixels>>> = cursor_targets
        .iter()
        .map(|target| target.map(|b| Bounds::new(b.origin - offset, b.size)))
        .collect();
    let enabled =
        options.cursor_smooth_caret_animation != crate::options::CursorSmoothCaretAnimation::Off;
    let (shown, animating) = editor.animation.carets(&content, enabled);
    if animating {
        window.request_animation_frame();
    }
    let mut cursors = Vec::with_capacity(cursor_parts.len());
    for ((shown, target), parts) in shown.into_iter().zip(&cursor_targets).zip(cursor_parts) {
        let (Some(shown), Some(target), Some((glyph, (color, text_color)))) =
            (shown, target, parts)
        else {
            continue;
        };
        let bounds = Bounds::new(shown.origin + offset, shown.size);
        cursors.push(CursorPaint {
            bounds,
            color,
            text_color,
            glyph: glyph.map(|(line, range)| (line, range, bounds.origin - target.origin)),
        });
    }
    // Monaco's smooth, phase and expand blinking.
    let (cursor_opacity, cursor_scale) = crate::view::animation::cursor_appearance(
        editor.cursor_blinking(),
        editor.animation.blink_started.elapsed(),
    );

    // Indent and bracket pair guides (Monaco `IndentGuidesOverlay`) and
    // rulers.
    let mut guides = Vec::new();
    let bracket_guides_on = options.guides.bracket_pairs != crate::options::BracketPairGuides::Off;
    if let (Some(first), Some(last)) = (layout.lines.first(), layout.lines.last())
        && (options.guides.indentation || bracket_guides_on)
    {
        use crate::view::guides::{BracketGuide, BracketGuideOptions};
        let rope = snapshot.rope();
        let model = editor.model().read(cx);
        let ctx = crate::view::guides::GuideContext {
            tab_size,
            indent_size: model.options().indent_size,
            off_side: model
                .language()
                .and_then(|l| l.config.folding.as_ref())
                .is_some_and(|f| f.off_side),
        };
        let rows = first.row..last.row + 1;
        // Per view line: wrapped lines without indentation have none.
        let counts = if options.guides.indentation {
            let row_counts = crate::view::guides::lines_indent_guides(rope, rows.clone(), ctx);
            view_lines.indent_guides(first.view_line..last.view_line + 1, rows.start, &row_counts)
        } else {
            Vec::new()
        };
        let highlight_active = options.guides.highlight_active_indentation;
        let active = (options.guides.indentation
            && highlight_active != crate::options::HighlightActiveIndentation::Off)
            .then(|| {
                crate::view::guides::active_indent_guide(
                    rope,
                    primary.row,
                    rows.start,
                    last.row,
                    ctx,
                )
            });
        let bracket_guides = bracket_guides_on.then(|| {
            let pairs = editor.bracket_pairs_in_rows(rows.clone(), cx);
            // Monaco queries the pairs at a cursor out of view.
            let pairs_at_active = (!rows.contains(&primary.row))
                .then(|| editor.bracket_pairs_in_rows(primary.row..primary.row + 1, cx));
            crate::view::guides::lines_bracket_guides(
                rope,
                rows.clone(),
                &pairs,
                Some(primary),
                pairs_at_active.as_deref(),
                BracketGuideOptions {
                    include_inactive: options.guides.bracket_pairs
                        == crate::options::BracketPairGuides::On,
                    horizontal: options.guides.bracket_pairs_horizontal,
                    highlight_active: options.guides.highlight_active_bracket_pair,
                },
                tab_size,
            )
        });
        let origin_x = layout.text_origin_x();
        // Monaco `_maxIndentLeft`: the wrapping column's x.
        let max_indent_left = wrap_column.map(|column| metrics.em_width * column as f32);
        for line in &layout.lines {
            let ix = (line.row - rows.start) as usize;
            let count = line
                .view_line
                .checked_sub(first.view_line)
                .and_then(|ix| counts.get(ix as usize))
                .copied()
                .unwrap_or(0);
            let top = layout.line_top(line.view_line);
            let line_height = layout.line_height_of(line.view_line);
            // Monaco: on wrapped lines, the opening line's guide shows after
            // the bracket and the closing line's up to it.
            let in_line: Vec<&BracketGuide> = bracket_guides
                .as_ref()
                .map(|all| {
                    all[ix]
                        .iter()
                        .filter(|g| {
                            g.for_wrapped_lines_after_column
                                .is_none_or(|c| line.columns.start > c - 1)
                                && g.for_wrapped_lines_before_or_at_column
                                    .is_none_or(|c| line.columns.start < c)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let draw_bracket_guide =
                |guide: &BracketGuide, guides: &mut Vec<(Bounds<Pixels>, Hsla)>| {
                    // `editorBracketPairGuide.*`, else the bracket color.
                    let Some((inactive, active)) = colors.bracket_pair_guide_colors(guide.level)
                    else {
                        return;
                    };
                    let color = if guide.active { active } else { inactive };
                    let left = match guide.column {
                        Some(column) => origin_x + line.x_for_column(column - 1),
                        None => origin_x + guide_left(&metrics, guide.visible_column),
                    };
                    let bounds = match guide.horizontal {
                        Some(horizontal) => {
                            let right = origin_x + line.x_for_column(horizontal.end_column - 1);
                            let y = if horizontal.top {
                                top
                            } else {
                                top + line_height - px(1.)
                            };
                            Bounds::new(point(left, y), size((right - left).max(px(0.)), px(1.)))
                        }
                        None => Bounds::new(point(left, top), size(px(1.), line_height)),
                    };
                    // Monaco `_maxIndentLeft`: none past the wrapping column.
                    if max_indent_left.is_none_or(|max| left - origin_x <= max) {
                        guides.push((bounds, color));
                    }
                };
            // Monaco `getGuidesByLine`: indent guides, minus those a
            // vertical bracket guide replaces, in column order.
            let mut queue = in_line.iter().copied().peekable();
            for level in 1..=count {
                let indent_column = ((level - 1) * ctx.indent_size + 1) as i64;
                while let Some(guide) = queue.next_if(|g| g.visible_column < indent_column) {
                    draw_bracket_guide(guide, &mut guides);
                }
                if queue
                    .peek()
                    .is_some_and(|g| g.visible_column == indent_column && g.horizontal.is_none())
                {
                    continue;
                }
                // Monaco: lines with bracket guides don't highlight the
                // active indent guide, unless `always`.
                let is_active = (in_line.is_empty()
                    || highlight_active == crate::options::HighlightActiveIndentation::Always)
                    && active.is_some_and(|a| {
                        a.indent == level && a.start_row <= line.row && line.row <= a.end_row
                    });
                // `editorIndentGuide.background*` by level.
                let Some((inactive, active)) = colors.indent_guide_colors(level - 1) else {
                    continue;
                };
                let color = if is_active { active } else { inactive };
                let x = origin_x + guide_left(&metrics, indent_column);
                if max_indent_left.is_some_and(|max| x - origin_x > max) {
                    continue;
                }
                guides.push((Bounds::new(point(x, top), size(px(1.), line_height)), color));
            }
            for guide in queue {
                draw_bracket_guide(guide, &mut guides);
            }
        }
    }
    // Monaco `Rulers`: above the content overlays (selections, guides,
    // decorations), below the text.
    let mut rulers = Vec::new();
    for ruler in &options.rulers {
        let x = layout.text_origin_x() + metrics.em_width * ruler.column as f32;
        rulers.push((
            Bounds::new(
                point(x, text_bounds.top()),
                size(px(1.), text_bounds.size.height),
            ),
            ruler.color.unwrap_or(colors.ruler),
        ));
    }

    // Rendered whitespace (Monaco `renderWhitespace`, drawn as
    // `WhitespaceOverlay`'s default SVG: a dot per space, an arrow per tab).
    let whitespace =
        (options.render_whitespace != crate::options::RenderWhitespace::None).then(|| {
            let rope = snapshot.rope();
            let mut marks = Vec::new();
            let mut text = String::new();
            let mut text_row = None;
            for line in &layout.lines {
                let selected: Vec<Range<u32>> = selections
                    .iter()
                    .filter(|s| s.start().row <= line.row && line.row <= s.end().row)
                    .map(|s| {
                        let start = if s.start().row == line.row {
                            s.start().column
                        } else {
                            0
                        };
                        let end = if s.end().row == line.row {
                            s.end().column
                        } else {
                            u32::MAX
                        };
                        start..end
                    })
                    .collect();
                // Only selected whitespace shows: nothing on this line.
                if options.render_whitespace == crate::options::RenderWhitespace::Selection
                    && selected.is_empty()
                {
                    continue;
                }
                if text_row != Some(line.row) {
                    // As far as the row's drawn lines go.
                    let end_column = layout
                        .lines
                        .iter()
                        .filter(|l| l.row == line.row)
                        .map(|l| l.columns.end)
                        .max()
                        .unwrap_or(0);
                    text = line_prefix(rope, line.row, rope.line_range(line.row), end_column);
                    text_row = Some(line.row);
                }
                let top = layout.text_top(line.view_line);
                // Monaco scans the view line, injected text included, in
                // view columns.
                if !line.view_index.is_empty() {
                    let content = view_lines.line_content(line.view_line);
                    let indent = line.view_start;
                    let to_view = |row: u32, column: u32| {
                        let (view_line, column) =
                            view_lines.to_view(PointUtf16::new(row, column), false);
                        match view_line.cmp(&line.view_line) {
                            std::cmp::Ordering::Less => 0,
                            std::cmp::Ordering::Equal => column,
                            std::cmp::Ordering::Greater => u32::MAX,
                        }
                    };
                    let selected: Vec<Range<u32>> = selected
                        .iter()
                        .map(|r| {
                            // A selection going on past the row covers its
                            // view lines' ends.
                            let end = if r.end == u32::MAX {
                                u32::MAX
                            } else {
                                to_view(line.row, r.end)
                            };
                            to_view(line.row, r.start)..end
                        })
                        .collect();
                    let units: Vec<u16> = content.encode_utf16().collect();
                    let shown = &content[utf16_to_byte(&content, indent)..];
                    for column in crate::view::guides::whitespace_columns(
                        shown,
                        indent,
                        indent,
                        !line.is_last_segment,
                        options.render_whitespace,
                        &selected,
                    ) {
                        if column >= line.view_end() {
                            break;
                        }
                        let is_tab = units.get(column as usize) == Some(&(b'\t' as u16));
                        let x = layout.text_origin_x() + line.x_for_view_column(column);
                        marks.push((point(x, top), is_tab));
                    }
                    continue;
                }
                let segment = &text[utf16_to_byte(&text, line.columns.start)
                    ..utf16_to_byte(&text, line.columns.end)];
                let faux_indent = (line.indent_x / metrics.space_width).round() as u32;
                let columns = crate::view::guides::whitespace_columns(
                    segment,
                    line.columns.start,
                    faux_indent,
                    !line.is_last_segment,
                    options.render_whitespace,
                    &selected,
                );
                // The tabs among them, by offset in the segment.
                let mut tabs = segment
                    .encode_utf16()
                    .enumerate()
                    .filter(|(_, c)| *c == b'\t' as u16)
                    .map(|(ix, _)| ix as u32);
                let mut next_tab = tabs.next();
                for column in columns {
                    let offset = column - line.columns.start;
                    while next_tab.is_some_and(|tab| tab < offset) {
                        next_tab = tabs.next();
                    }
                    let is_tab = next_tab == Some(offset);
                    let x = layout.text_origin_x() + line.x_for_column(column);
                    marks.push((point(x, top), is_tab));
                }
            }
            layout.whitespace_marks = marks.clone();
            marks
        });

    // Monaco `WordWrapIndicatorOverlay`: `↩` at the wrapping column of each
    // view line that continues on the next one.
    let wrap_indicators = wrap_column
        .filter(|_| options.word_wrap_indicator)
        .map(|column| {
            let text = "\u{21a9}";
            let glyph = window.text_system().shape_line(
                text.into(),
                metrics.font_size,
                &[run(text.len(), &metrics.font, colors.word_wrap_indicator)],
                None,
            );
            let left = metrics.em_width * column as f32;
            let lines: Vec<&LineLayout> = layout
                .lines
                .iter()
                .filter(|line| !line.is_last_segment)
                .collect();
            layout.wrap_indicators = lines.iter().map(|line| (line.row, left)).collect();
            let marks = lines
                .iter()
                .map(|line| {
                    point(
                        layout.text_origin_x() + left,
                        layout.text_top(line.view_line),
                    )
                })
                .collect();
            (glyph, marks)
        });

    // Gutter numbers: on the first view line of each row.
    let mut gutter_numbers = Vec::new();
    if options.line_numbers != LineNumbers::Off {
        let right = bounds.left() + glyph_width + numbers_width;
        let number_cache = &mut editor.line_layout_cache;
        for line in layout.lines.iter().filter(|line| line.columns.start == 0) {
            let row = line.row;
            // Monaco `LineNumbersOverlay`: only the primary cursor's line is
            // active.
            let is_active = row == primary.row;
            // Monaco `renderFinalNewline`: the last view line, when empty.
            let is_final_newline =
                line.view_line + 1 == view_line_count && snapshot.line_len(row) == 0;
            if is_final_newline
                && options.render_final_newline == crate::options::RenderFinalNewline::Off
            {
                continue;
            }
            // Monaco `_getLineRenderLineNumber`. With `interval`, the
            // always-numbered "final" line is the model line whose number
            // equals the *view* line count (`viewModel.getLineCount()`), a
            // Monaco quirk kept on purpose: with folded or wrapped lines it
            // isn't the last model line.
            let label = match &options.line_numbers {
                LineNumbers::Custom(render) => render.render(row + 1).to_string(),
                LineNumbers::Relative if !is_active => primary.row.abs_diff(row).to_string(),
                LineNumbers::Interval
                    if !is_active && (row + 1) % 10 != 0 && row + 1 != view_line_count =>
                {
                    continue;
                }
                _ => (row + 1).to_string(),
            };
            if label.is_empty() {
                continue;
            }
            let color = line_number_colors
                .iter()
                .find(|(r, _)| *r == row)
                .map(|(_, color)| *color)
                .unwrap_or(if is_active {
                    colors.active_line_number
                } else {
                    colors.line_number
                });
            // Monaco's `dimmed-line-number`: `editorLineNumber.dimmedForeground`,
            // else the line number color at 40%, over the active color.
            let color = if is_final_newline
                && options.render_final_newline == crate::options::RenderFinalNewline::Dimmed
            {
                colors
                    .line_number_dimmed
                    .unwrap_or(colors.line_number.opacity(0.4))
            } else {
                color
            };
            let number_key = hash_line_number_inputs(&label, color);
            let shaped = number_cache.get_number(number_key, || {
                let mut shaped = window.text_system().shape_line(
                    label.clone().into(),
                    metrics.font_size,
                    &[run(label.len(), &metrics.number_font, color)],
                    None,
                );
                // Monaco's margin has the editor's letter spacing too.
                space_letters(&mut shaped, metrics.letter_spacing);
                shaped
            });
            // Right-aligned, but for the relative mode's current line
            // (`.relative-current-line-number`).
            let x = if options.line_numbers == LineNumbers::Relative && is_active {
                right - numbers_width
            } else {
                right - shaped.width
            };
            layout.line_number_styles.push((row, x, color));
            gutter_numbers.push((layout.text_top(line.view_line), shaped, x));
            layout.line_number_labels.push((row, label));
        }
    }
    editor.line_layout_cache.finish_frame();

    // Embedded views; their elements are built after this update returns so
    // host views may read the editor while rendering.
    let mut embedded = Vec::new();
    // In layout order: by view line, then ordinal, then insertion.
    let zone_specs = &*zone_specs;
    // Monaco's zones layer is in the scrolled `linesContent`, as wide as
    // the scroll width (`ViewZones.render`); the margin part is the
    // gutter's width and doesn't scroll horizontally.
    let zone_width = layout.content_width.max(text_width);
    let margin_width = text_bounds.left() - layout.bounds.left();
    // Monaco's `onComputedHeight` (`_computeWhitespaceProps`'s height, 0
    // when hidden) and `onDomNodeTop` (the zone's top when it's in view):
    // per zone, measured only when some zone has them.
    let mut zone_reports: Vec<(Option<Pixels>, Pixels)> = Vec::new();
    if editor.widgets.zone_callbacks > 0 {
        zone_reports = vec![(None, px(0.)); editor.widgets.zones.len()];
        for zone in zone_specs {
            zone_reports[zone.index].1 = zone.height;
        }
    }
    // Only zones on screen are rendered: start at the first that may be
    // (well above the viewport, so rounding can't skip one) and stop well
    // below it. Zones are in view line order, so their tops only grow.
    const ZONE_SLACK: Pixels = px(64.);
    let mut ix = zone_specs.partition_point(|zone| {
        zones.line_y((zone.after + 1) as u32, line_height) < scroll_top - ZONE_SLACK
    });
    while ix < zone_specs.len() {
        let after = zone_specs[ix].after;
        let group_end = ix
            + zone_specs[ix..]
                .iter()
                .take_while(|z| z.after == after)
                .count();
        let group_height = zone_specs[ix..group_end]
            .iter()
            .map(|zone| zone.height)
            .fold(px(0.), |a, b| a + b);
        let mut top = layout.bounds.top() + zones.line_y((after + 1) as u32, line_height)
            - group_height
            - scroll_top;
        if top > layout.bounds.bottom() + ZONE_SLACK {
            break;
        }
        if top > layout.bounds.bottom() || top + group_height < layout.bounds.top() {
            ix = group_end;
            continue;
        }
        for zone in &zone_specs[ix..group_end] {
            // Monaco `ViewZones.render`: visible when it's in the viewport.
            if !zone_reports.is_empty()
                && top < layout.bounds.bottom()
                && top + zone.height > layout.bounds.top()
            {
                zone_reports[zone.index].0 = Some(top - layout.bounds.top());
            }
            // Zone widgets (peek, the problem zone) are overlay widgets in
            // Monaco: they don't scroll horizontally.
            let bounds = if zone.full_width {
                Bounds::from_corners(
                    point(layout.bounds.left(), top),
                    point(text_bounds.left() + text_width, top + zone.height),
                )
            } else if zone.captures_wheel {
                Bounds::new(
                    point(text_bounds.left(), top),
                    size(text_width, zone.height),
                )
            } else {
                Bounds::new(
                    point(text_bounds.left() - scroll_left, top),
                    size(zone_width, zone.height),
                )
            };
            embedded.push(Embedded::Zone {
                view: zone.views.view.clone(),
                bounds,
                full_width: zone.full_width,
                captures_wheel: zone.captures_wheel,
            });
            if let Some(margin) = &zone.views.margin_view
                && !zone.full_width
                && margin_width > px(0.)
            {
                embedded.push(Embedded::ZoneMargin {
                    view: margin.clone(),
                    bounds: Bounds::new(
                        point(layout.bounds.left(), top),
                        size(margin_width, zone.height),
                    ),
                });
            }
            top += zone.height;
        }
        ix = group_end;
    }
    let mut callbacks = crate::widgets::PendingCallbacks::new();
    for (zone, (top, height)) in editor.widgets.zones.iter_mut().zip(zone_reports) {
        use crate::widgets::PendingCallback;
        if let Some(callback) = &zone.on_computed_height
            && zone.reported_height != Some(height)
        {
            zone.reported_height = Some(height);
            callbacks.push(PendingCallback::Zone(callback.clone(), height));
        }
        // Out of view: Monaco's `getScrolledTopFromAbsoluteTop(-1000000)`.
        let top = top.unwrap_or(px(-1_000_000.) - scroll_top);
        if let Some(callback) = &zone.on_dom_node_top
            && zone.reported_top != Some(top)
        {
            zone.reported_top = Some(top);
            callbacks.push(PendingCallback::Zone(callback.clone(), top));
        }
    }
    {
        let model = editor.model().clone();
        let buffer = model.read(cx).buffer();
        // Monaco `_collectWidgetBasedGlyphRenderRequest`: a glyph margin
        // widget shows once, on its range's first view line, or on the
        // first visible one while the range starts above the viewport.
        let glyph_width = layout.glyph_margin_width;
        if glyph_width > px(0.)
            && let (Some(first), Some(last)) = (layout.lines.first(), layout.lines.last())
        {
            let (first, last) = (first.view_line, last.view_line);
            for (ix, widget) in editor.widgets.glyphs.iter().enumerate() {
                let start = buffer.offset_to_point_utf16(buffer.resolve(&widget.anchor));
                let end = buffer.offset_to_point_utf16(buffer.resolve(&widget.end));
                let start = editor.view_lines.to_view(start, false).0;
                let end = editor.view_lines.to_view(end, true).0;
                if end < first || start > last {
                    continue;
                }
                let Some(line) = layout.view_line(start.max(first)) else {
                    continue;
                };
                glyph_requests.push(GlyphRequest {
                    view_line: line.view_line,
                    lane_index: glyph_lanes.lane_index(line.row, widget.lane),
                    z_index: widget.z_index,
                    glyph: None,
                    widget: Some(ix),
                });
            }
        }
        // Monaco `GlyphMarginWidgets.prepareRender`: one glyph per line and
        // lane, the highest z-index's, widgets first; a lane is a line
        // height wide.
        let lane_width = (glyph_width / glyph_lanes.required_lanes() as f32).round();
        let mut glyphs_drawn = Vec::new();
        for request in resolve_glyph_requests(glyph_requests) {
            let Some(line) = layout.view_line(request.view_line) else {
                continue;
            };
            let left = layout.bounds.left() + line_height * request.lane_index as f32;
            glyphs_drawn.push((request.view_line, request.lane_index));
            match (request.widget, request.glyph) {
                (Some(ix), _) => embedded.push(Embedded::Glyph {
                    view: editor.widgets.glyphs[ix].view.clone(),
                    bounds: Bounds::new(
                        point(left, layout.line_top(line.view_line)),
                        size(lane_width, layout.line_height_of(line.view_line)),
                    ),
                }),
                (None, Some((glyph, color))) => {
                    let (glyph, font) = crate::codicons::decoration_text(&glyph, cx);
                    let (font, font_size) = glyph_font(font, &metrics.font, metrics.font_size);
                    let shaped = window.text_system().shape_line(
                        glyph.clone(),
                        font_size,
                        &[run(glyph.len(), &font, color)],
                        None,
                    );
                    // Centered in the lane; painted at the line's height, so
                    // centered in the line too (Monaco's `.cgmr` flexbox).
                    let x = left + (lane_width - shaped.width) / 2.;
                    glyphs.push((point(x, layout.text_top(line.view_line)), shaped));
                }
                (None, None) => {}
            }
        }
        layout.glyphs_drawn = glyphs_drawn;
        layout.glyph_lanes = glyph_lanes;
        // Widgets across the whole gutter (the inline edit indicator), over
        // its glyphs, whenever there is a gutter (Monaco's
        // `InlineEditsGutterIndicator` overlay).
        let info = &layout.layout_info;
        let gutter_width = info.decorations_left + info.decorations_width - info.glyph_margin_left;
        if gutter_width > px(0.) {
            for widget in &editor.widgets.gutter {
                let row = buffer.offset_to_point(buffer.resolve(&widget.anchor)).row;
                let Some(line) = layout
                    .lines
                    .iter()
                    .find(|line| line.row == row && line.columns.start == 0)
                else {
                    continue;
                };
                embedded.push(Embedded::Glyph {
                    view: widget.view.clone(),
                    bounds: Bounds::new(
                        point(
                            layout.bounds.left() + info.glyph_margin_left,
                            layout.line_top(line.view_line),
                        ),
                        size(gutter_width, layout.line_height_of(line.view_line)),
                    ),
                });
            }
        }
        // Monaco `ContentWidget._getAnchorsCoordinates`: hidden without a
        // position or preference, or when its line isn't laid out.
        let mut pinned = Vec::new();
        for widget in &editor.widgets.content {
            // Against a box in the window (Monaco's `IAnchor`): below or
            // above it as below or above a line.
            if let Some(rect) = widget.window_anchor.filter(|_| widget.allow_overflow) {
                embedded.push(Embedded::Content {
                    view: widget.view.clone(),
                    anchor: rect.origin,
                    secondary_x: None,
                    line_height: rect.size.height,
                    preference: widget.preference.clone(),
                    overflow: Some((widget.layer, widget.room.clone())),
                    display_none: widget.display_none,
                    hooks: widget.hooks.clone(),
                });
                continue;
            }
            // Monaco `afterRender(null)` for a widget that isn't shown.
            let hidden = |callbacks: &mut crate::widgets::PendingCallbacks| {
                if let Some(hooks) = &widget.hooks {
                    hooks.report(None, callbacks);
                }
            };
            let Some(anchor) = widget
                .anchor
                .as_ref()
                .filter(|_| !widget.preference.is_empty())
            else {
                hidden(&mut callbacks);
                continue;
            };
            let affinity = widget.affinity.unwrap_or_default();
            let position = buffer.offset_to_point_utf16(buffer.resolve(anchor));
            let Some(line) = layout.line_for_point_with_affinity(position, affinity) else {
                hidden(&mut callbacks);
                continue;
            };
            // Left-aligned before injected text at a line's start.
            let x_for = |line: &LineLayout, column: u32| {
                if column == 0 && affinity == crate::widgets::PositionAffinity::LeftOfInjectedText {
                    layout.text_origin_x()
                } else {
                    layout.text_origin_x() + line.x_for_column(column)
                }
            };
            let x = x_for(line, position.column);
            // The secondary position counts only on the same view line.
            let secondary_x = widget.secondary.as_ref().and_then(|secondary| {
                let secondary = buffer.offset_to_point_utf16(buffer.resolve(secondary));
                let secondary_line = layout.line_for_point_with_affinity(secondary, affinity)?;
                (secondary_line.view_line == line.view_line)
                    .then(|| x_for(secondary_line, secondary.column))
            });
            let anchor = point(x, layout.line_top(line.view_line));
            let line_height = layout.line_height_of(line.view_line);
            if widget.pin_to_window && widget.allow_overflow {
                pinned.push((widget.id, Bounds::new(anchor, size(px(0.), line_height))));
            }
            embedded.push(Embedded::Content {
                view: widget.view.clone(),
                anchor,
                secondary_x,
                line_height,
                preference: widget.preference.clone(),
                overflow: widget
                    .allow_overflow
                    .then(|| (widget.layer, widget.room.clone())),
                display_none: widget.display_none,
                hooks: widget.hooks.clone(),
            });
        }
        for (id, bounds) in pinned {
            editor.widgets.set_window_anchor(id, bounds);
        }
    }
    for widget in &editor.widgets.overlays {
        // Monaco `GlyphHoverWidget._showAt`: right of the glyph margin (and
        // the line numbers), centered on the row's line; hidden while the
        // line isn't laid out.
        let beside_gutter = match widget.beside_gutter {
            Some(beside) => {
                let Some(line) = layout
                    .lines
                    .iter()
                    .find(|line| line.row == beside.row && line.columns.start == 0)
                else {
                    continue;
                };
                let mut x = layout.bounds.left() + layout.glyph_margin_width;
                if beside.after_line_numbers {
                    x += layout.line_numbers_width;
                }
                let center =
                    layout.line_top(line.view_line) + layout.line_height_of(line.view_line) / 2.;
                Some(point(x, center))
            }
            None => None,
        };
        embedded.push(Embedded::Overlay {
            view: widget.view.clone(),
            position: widget.position,
            stack_ordinal: widget.stack_ordinal,
            overflow: widget.allow_overflow.then_some(widget.layer),
            beside_gutter,
        });
    }

    // Monaco `PlaceholderTextContribution`: the placeholder while the
    // model is empty, each line cut off with an ellipsis.
    let mut placeholder = Vec::new();
    if editor.is_placeholder_visible()
        && let Some(text) = &options.placeholder
    {
        let mut wrapper = window
            .text_system()
            .line_wrapper(metrics.font.clone(), metrics.font_size);
        let top = layout.line_top(0);
        for (ix, line) in text.lines().enumerate() {
            let runs = [run(
                line.len(),
                &metrics.font,
                colors.placeholder_foreground,
            )];
            let (line, runs) = wrapper.truncate_line(
                SharedString::from(line.to_string()),
                text_bounds.size.width,
                "…",
                &runs,
                gpui::TruncateFrom::End,
            );
            let shaped = window
                .text_system()
                .shape_line(line, metrics.font_size, &runs, None);
            placeholder.push((
                shaped,
                point(text_bounds.left(), top + line_height * ix as f32),
            ));
        }
    }
    // Monaco's `dnd-target`: a 2px dotted line where the drag would drop,
    // in the theme type's fixed color.
    let dnd_target = editor.dnd.target.and_then(|position| {
        let line = layout.line_for_point(position)?;
        let x = layout.text_origin_x() + line.x_for_column(position.column);
        Some((
            Bounds::new(
                point(x, layout.text_top(line.view_line)),
                size(px(2.), line_height),
            ),
            editor.theme.dnd_target_color(),
        ))
    });
    layout.line_highlights = current_line_highlights(
        &layout,
        &options,
        &colors,
        editor.theme.high_contrast,
        &selections,
        &cursor_view_lines,
        focused,
    );
    layout.cursors = (
        cursors.iter().map(|cursor| cursor.bounds).collect(),
        cursor_style == CursorStyle::BlockOutline,
    );
    layout.view_selections = view_selections;
    layout.block_selection = block_selection;
    layout.gutter_bars = gutter_bars.clone();
    // The render listed last frame's sticky lines for screen readers: list
    // these in the next one.
    if window.is_a11y_active()
        && !layout
            .sticky_lines
            .iter()
            .map(|line| line.row)
            .eq(editor.aria_sticky_rows.iter().copied())
    {
        let entity = cx.entity();
        window.defer(cx, move |_, cx| entity.update(cx, |_, cx| cx.notify()));
    }
    editor.layout = Some(layout.clone());
    editor.report_layout(cx);
    editor.code_lens_layout_changed(cx);
    // Monaco `RenameWidget.afterRender(null)`: the box's line scrolled out
    // of view, so rename is cancelled.
    if editor.rename_out_of_view(cx) {
        let entity = cx.entity();
        window.defer(cx, move |_, cx| {
            entity.update(cx, |editor, cx| {
                if editor.rename_out_of_view(cx) {
                    editor.cancel_rename(true, cx);
                }
            });
        });
    }
    // Shift+F10 revealed the cursor: the menu goes below it now.
    if editor.context_menu.show_at_cursor {
        let entity = cx.entity();
        window.defer(cx, move |window, cx| {
            entity.update(cx, |editor, cx| {
                editor.show_pending_context_menu(window, cx)
            });
        });
    }
    PrepaintState {
        layout,
        selections,
        cursors,
        cursor_outline: cursor_style == CursorStyle::BlockOutline,
        gutter_numbers,
        fold_placeholders,
        fold_controls_opacity,
        decoration_quads,
        block_borders,
        decoration_underlines,
        marker_marks,
        composition_boxes,
        gutter_bars,
        lines_tooltips,
        margin_backgrounds,
        glyphs,
        lightbulb,
        lightbulb_title,
        lightbulb_tooltip: None,
        guides,
        rulers,
        whitespace,
        wrap_indicators,
        embedded,
        callbacks,
        placeholder,
        dnd_target,
        minimap_stale: std::mem::take(&mut editor.minimap_cache.stale),
        sticky: sticky_shaped,
        sticky_height,
        sticky_focused: editor.sticky.focused,
        sticky_hovered: editor.sticky.hovered,
        numbers_right,
        zone_elements: Vec::new(),
        full_width_zone_elements: Vec::new(),
        zone_margin_elements: Vec::new(),
        content_elements: Vec::new(),
        glyph_elements: Vec::new(),
        fold_tooltip: None,
        overlay_elements: Vec::new(),
        hitbox: None,
        cursor_areas: Vec::new(),
        cursor_areas_enabled: !editor.dnd.dragging()
            && editor.dnd.target.is_none()
            && !editor.dnd.copy,
        drag_cursor: editor.drag_mouse_cursor(),
        overflow_bounds: Vec::new(),
        widgets_keeping_focus: Vec::new(),
        colors,
        high_contrast: editor.theme.high_contrast,
        options,
        focused,
        cursor_visible: editor.cursor_visible,
        cursor_opacity,
        cursor_scale,
        middle_scroll_anchor: editor.animation.middle_scroll.map(|s| s.anchor),
        mouse_position: editor.animation.scrollbars.mouse_position,
        scrollbar_looks,
        overview_ruler,
    }
}

fn paint_editor(state: &mut PrepaintState, window: &mut Window, cx: &mut App) {
    let mut zone_elements = std::mem::take(&mut state.zone_elements);
    let mut full_width_zone_elements = std::mem::take(&mut state.full_width_zone_elements);
    let mut zone_margin_elements = std::mem::take(&mut state.zone_margin_elements);
    let mut content_elements = std::mem::take(&mut state.content_elements);
    let mut glyph_elements = std::mem::take(&mut state.glyph_elements);
    let mut fold_tooltip = state.fold_tooltip.take();
    let mut lightbulb_tooltip = state.lightbulb_tooltip.take();
    let mut overlay_elements = std::mem::take(&mut state.overlay_elements);
    let state = &*state;
    let layout = &state.layout;
    let colors = &state.colors;
    let bounds = layout.bounds;
    let line_height = layout.metrics.line_height;

    window.paint_quad(fill(bounds, colors.background));
    let gutter = Bounds::new(bounds.origin, size(layout.gutter_width, bounds.size.height));
    window.paint_quad(fill(gutter, colors.gutter_background));

    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        paint_current_line_highlight(state, window);
        for (bounds, color) in &state.margin_backgrounds {
            window.paint_quad(fill(*bounds, *color));
        }

        // Gutter numbers.
        for (top, shaped, x) in &state.gutter_numbers {
            let origin = point(*x, *top);
            shaped
                .paint(origin, line_height, TextAlign::Left, None, window, cx)
                .ok();
        }

        for (bounds, color) in &state.gutter_bars {
            window.paint_quad(fill(*bounds, *color));
        }
        for (origin, shaped) in &state.glyphs {
            shaped
                .paint(*origin, line_height, TextAlign::Left, None, window, cx)
                .ok();
        }
        // Monaco shows the lightbulb only while the editor has focus.
        if state.focused
            && let Some((bulb, color, icon)) = state.lightbulb
        {
            paint_lightbulb(bulb, color, icon, window, cx);
        }
        if let Some(element) = &mut lightbulb_tooltip {
            element.paint(window, cx);
        }

        // Fold controls (`editorGutter.foldingControlForeground`, 140% of
        // the font size): always for collapsed regions, otherwise per
        // option.
        for control in &layout.fold_controls {
            let opacity = if control.collapsed {
                1.
            } else {
                state.fold_controls_opacity
            };
            if opacity > 0. {
                paint_chevron(
                    control,
                    colors.folding_control_foreground.opacity(opacity),
                    layout.metrics.font_size * 1.4,
                    window,
                    cx,
                );
            }
        }

        window.with_content_mask(
            Some(ContentMask {
                bounds: layout.text_bounds,
            }),
            |window| {
                let selection_color = if state.focused {
                    colors.selection_background
                } else {
                    colors.inactive_selection_background
                };
                let origin_x = layout.text_origin_x();
                // Monaco's content overlays, bottom to top (`view.ts`):
                // selections, indent guides, decorations (whole-line ones and
                // the fold background first), whitespace and the wrap
                // indicator; then the rulers, the text and the cursors.
                // High contrast themes have square selections.
                paint_selections(
                    layout,
                    &layout.view_selections,
                    origin_x,
                    selection_color,
                    colors.background,
                    state.options.rounded_selection && !state.high_contrast,
                    window,
                );
                for (bounds, color) in &state.guides {
                    window.paint_quad(fill(*bounds, *color));
                }
                for (bounds, background, border) in &state.decoration_quads {
                    window.paint_quad(quad(
                        *bounds,
                        Corners::default(),
                        background.unwrap_or(gpui::transparent_black()),
                        Edges::all(border.map_or(px(0.), |(_, width, _)| width)),
                        border.map_or(gpui::transparent_black(), |(color, _, _)| color),
                        border.map_or(BorderStyle::Solid, |(_, _, style)| style),
                    ));
                }
                if let Some(marks) = &state.whitespace {
                    paint_whitespace(marks, layout, colors.whitespace, window);
                }
                if let Some((glyph, marks)) = &state.wrap_indicators {
                    for origin in marks {
                        glyph
                            .paint(*origin, line_height, TextAlign::Left, None, window, cx)
                            .ok();
                    }
                }
                for (bounds, color) in &state.rulers {
                    window.paint_quad(fill(*bounds, *color));
                }

                // The view lines: injected text and control character
                // backgrounds, then the text.
                for line in &layout.lines {
                    let top = layout.text_top(line.view_line);
                    for range in &line.controls {
                        let from = line.shaped.x_for_index(range.start);
                        let to = line.shaped.x_for_index(range.end);
                        window.paint_quad(fill(
                            Bounds::new(
                                point(origin_x + line.indent_x + from, top),
                                size(to - from, line_height),
                            ),
                            CONTROL_CHARACTER_BACKGROUND,
                        ));
                    }
                    for injected in &line.injected {
                        let InjectedLayout {
                            range,
                            background,
                            swatch,
                            chip,
                            text_box,
                            ..
                        } = injected;
                        let from = line.shaped.x_for_index(range.start);
                        let to = line.shaped.x_for_index(range.end);
                        if let Some(swatch) = swatch {
                            // Monaco: a 0.8em square with a 0.1em border,
                            // centered in its 1.2em of room.
                            let side = (layout.metrics.font_size * 0.8).round();
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(
                                        origin_x + line.indent_x + from + (to - from - side) / 2.,
                                        top + (line_height - side) / 2.,
                                    ),
                                    size(side, side),
                                ),
                                Corners::default(),
                                *swatch,
                                Edges::all(px(1.)),
                                colors.color_decoration_border,
                                BorderStyle::Solid,
                            ));
                        }
                        let bounds = Bounds::new(
                            point(origin_x + line.indent_x + from, top + px(1.)),
                            size(to - from, line_height - px(2.)),
                        );
                        if *chip {
                            // Monaco `.mtkoverflow`: `button.background`
                            // (`button.hoverBackground` hovered), a 1px
                            // `contrastBorder`, 4px padding and a 2px radius.
                            let bounds = injected
                                .box_bounds(
                                    &line.shaped,
                                    point(origin_x + line.indent_x, top),
                                    line_height,
                                )
                                .unwrap_or(bounds);
                            let hovered = state.mouse_position.is_some_and(|m| bounds.contains(&m));
                            let background = if hovered {
                                colors.button_hover_background
                            } else {
                                background.unwrap_or(colors.button_background)
                            };
                            window.paint_quad(quad(
                                bounds,
                                Corners::all(px(2.)),
                                background,
                                Edges::all(if colors.contrast_border.is_some() {
                                    px(1.)
                                } else {
                                    px(0.)
                                }),
                                colors.contrast_border.unwrap_or(gpui::transparent_black()),
                                BorderStyle::Solid,
                            ));
                        } else if let Some(background) = background {
                            let (bounds, corners) = match text_box {
                                // Monaco's inline box: the text's height
                                // plus its padding, centered like the text.
                                Some(text_box) => {
                                    let x = injected.background_range(&line.shaped);
                                    let height = line.shaped.text_height(range.start)
                                        + text_box.padding_y * 2.;
                                    let (left, right) = text_box.corner_radius;
                                    (
                                        Bounds::new(
                                            point(
                                                origin_x + line.indent_x + x.start,
                                                top + (line_height - height) / 2.,
                                            ),
                                            size(x.end - x.start, height),
                                        ),
                                        Corners {
                                            top_left: left,
                                            bottom_left: left,
                                            top_right: right,
                                            bottom_right: right,
                                        },
                                    )
                                }
                                None => (bounds, Corners::all(px(3.))),
                            };
                            window.paint_quad(quad(
                                bounds,
                                corners,
                                *background,
                                Edges::default(),
                                gpui::transparent_black(),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                }

                for (shaped, origin) in &state.placeholder {
                    shaped
                        .paint(*origin, line_height, TextAlign::Left, None, window, cx)
                        .ok();
                }
                for line in &layout.lines {
                    let top = layout.text_top(line.view_line);
                    line.shaped
                        .paint(
                            point(origin_x + line.indent_x, top),
                            line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                }

                for element in &mut zone_elements {
                    element.paint(window, cx);
                }

                for (origin, width, style) in &state.decoration_underlines {
                    window.paint_underline(*origin, *width, style);
                }
                for (bounds, color, radius) in &state.marker_marks {
                    window.paint_quad(fill(*bounds, *color).corner_radii(*radius));
                }
                // High contrast themes box the IME composition (Monaco
                // `nativeEditContext.css`).
                for bounds in &state.composition_boxes {
                    window.paint_quad(quad(
                        *bounds,
                        Corners::default(),
                        gpui::transparent_black(),
                        Edges::all(px(1.)),
                        colors.ime_underline,
                        BorderStyle::Solid,
                    ));
                }

                // Folded region placeholder ("⋯").
                for (x, top) in &state.fold_placeholders {
                    paint_fold_placeholder(*x, *top, layout, colors, window, cx);
                }

                if let Some((target, color)) = state.dnd_target {
                    // Dotted: 2px dashes with 2px gaps.
                    let mut y = target.top();
                    while y < target.bottom() {
                        let dash = Bounds::new(
                            point(target.left(), y),
                            size(target.size.width, px(2.).min(target.bottom() - y)),
                        );
                        window.paint_quad(fill(dash, color));
                        y += px(4.);
                    }
                }
                if state.focused && state.cursor_visible {
                    paint_cursors(state, window);
                }
            },
        );

        // Zones spanning the gutter, clipped to the text area's height.
        let text = layout.text_bounds;
        let full_width_area = Bounds::from_corners(
            point(bounds.left(), text.top()),
            point(text.right(), text.bottom()),
        );
        window.with_content_mask(
            Some(ContentMask {
                bounds: full_width_area,
            }),
            |window| {
                for element in &mut full_width_zone_elements {
                    element.paint(window, cx);
                }
                for (bounds, color, width) in &state.block_borders {
                    window.paint_quad(quad(
                        *bounds,
                        Corners::default(),
                        gpui::transparent_black(),
                        Edges::all(*width),
                        *color,
                        BorderStyle::Solid,
                    ));
                }
            },
        );

        // Content and glyph margin widgets: in the text area and the
        // gutter, under the sticky scroll (Monaco's `linesContent` and
        // margin).
        let text = layout.text_bounds;
        window.with_content_mask(Some(ContentMask { bounds: text }), |window| {
            for element in &mut content_elements {
                element.paint(window, cx);
            }
        });
        let gutter = Bounds::from_corners(
            point(bounds.left(), text.top()),
            point(text.left(), text.bottom()),
        );
        window.with_content_mask(Some(ContentMask { bounds: gutter }), |window| {
            for element in &mut zone_margin_elements {
                element.paint(window, cx);
            }
            for element in &mut glyph_elements {
                element.paint(window, cx);
            }
            if let Some(element) = &mut fold_tooltip {
                element.paint(window, cx);
            }
        });

        // Monaco's view parts in order: the scrollbars with the overview
        // ruler, the scroll shadow, then overlay widgets (the sticky scroll
        // among them) and the minimap.
        if let Some(ruler) = &state.overview_ruler {
            ruler.paint(window);
        }
        for (ix, scrollbar) in [layout.vertical_scrollbar, layout.horizontal_scrollbar]
            .into_iter()
            .enumerate()
        {
            let Some(scrollbar) = scrollbar else {
                continue;
            };
            let (opacity, hovered, dragged) = state.scrollbar_looks[ix];
            if opacity <= 0. {
                continue;
            }
            let color = if dragged {
                colors.scrollbar_slider_active
            } else if hovered {
                colors.scrollbar_slider_hover
            } else {
                colors.scrollbar_slider
            };
            window.paint_quad(fill(scrollbar.thumb, color.opacity(opacity)));
            if let Some(arrows) = scrollbar.arrows {
                for (end, arrow) in arrows.into_iter().enumerate() {
                    paint_scrollbar_arrow(
                        arrow,
                        ix == 0,
                        end == 0,
                        colors.line_number.opacity(opacity),
                        window,
                    );
                }
            }
        }
        // Monaco `ScrollDecorationViewPart`'s `.scroll-decoration`:
        // `box-shadow: scrollbar.shadow 0 6px 6px -6px inset`.
        if let Some(decoration) = layout.scroll_decoration {
            window.paint_inset_shadows(
                decoration,
                Corners::default(),
                &[gpui::BoxShadow {
                    color: colors.scrollbar_shadow,
                    offset: point(px(0.), px(SCROLL_SHADOW_HEIGHT)),
                    blur_radius: px(SCROLL_SHADOW_HEIGHT),
                    spread_radius: px(-SCROLL_SHADOW_HEIGHT),
                    inset: true,
                }],
            );
        }

        if !state.sticky.is_empty() && state.sticky_height > px(0.) {
            let background = colors.sticky_scroll_background.unwrap_or(colors.background);
            let gutter_background = colors.sticky_scroll_gutter_background.unwrap_or(background);
            let area = Bounds::new(
                bounds.origin,
                size(
                    layout.text_bounds.right() - bounds.left(),
                    state.sticky_height,
                ),
            );
            // Monaco `stickyScroll.css`: `box-shadow: editorStickyScroll.shadow
            // 0 4px 2px -2px` under the widget, then a 1px
            // `editorStickyScroll.border` bottom border.
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                if colors.sticky_scroll_shadow.a > 0. {
                    window.paint_drop_shadows(
                        area,
                        Corners::default(),
                        &[gpui::BoxShadow {
                            color: colors.sticky_scroll_shadow,
                            offset: point(px(0.), px(4.)),
                            blur_radius: px(2.),
                            spread_radius: px(-2.),
                            inset: false,
                        }],
                    );
                }
                if let Some(border) = colors.sticky_scroll_border {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(area.left(), area.bottom()),
                            size(area.size.width, px(1.)),
                        ),
                        border,
                    ));
                }
            });
            window.with_content_mask(Some(ContentMask { bounds: area }), |window| {
                // Monaco's last line has z-index 0 under the others' 1, and
                // every line is opaque, so a pushed last line slides under
                // its parent instead of drawing over it.
                let order = state
                    .sticky
                    .len()
                    .checked_sub(1)
                    .into_iter()
                    .chain(0..state.sticky.len().saturating_sub(1));
                for k in order {
                    let (ix, top, line, number) = &state.sticky[k];
                    let y = bounds.top() + *top;
                    // `editorStickyScrollGutter.background` behind the
                    // number, `editorStickyScroll.background` behind the
                    // text.
                    window.paint_quad(fill(
                        Bounds::new(
                            point(area.left(), y),
                            size(layout.text_bounds.left() - area.left(), line_height),
                        ),
                        gutter_background,
                    ));
                    let content = Bounds::new(
                        point(layout.text_bounds.left(), y),
                        size(layout.text_bounds.size.width, line_height),
                    );
                    window.paint_quad(fill(content, background));
                    // Hovered and keyboard-focused lines (Monaco
                    // `editorStickyScrollHover.background`, focus outline).
                    let focused = state.sticky_focused == Some(*ix);
                    if focused || state.sticky_hovered == Some(*ix) {
                        window.paint_quad(fill(content, colors.sticky_scroll_hover_background));
                    }
                    if focused {
                        window.paint_quad(quad(
                            content,
                            Corners::default(),
                            gpui::transparent_black(),
                            Edges::all(px(1.)),
                            colors.focus_border,
                            BorderStyle::Solid,
                        ));
                    }
                    if let Some(number) = number {
                        number
                            .paint(
                                point(state.numbers_right - number.width, y),
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            )
                            .ok();
                    }
                    window.with_content_mask(
                        Some(ContentMask {
                            bounds: Bounds::new(
                                point(layout.text_bounds.left(), area.top()),
                                size(layout.text_bounds.size.width, area.size.height),
                            ),
                        }),
                        |window| {
                            let origin_x = layout
                                .sticky_lines
                                .get(k)
                                .map_or(layout.text_bounds.left(), |l| l.origin_x);
                            line.shaped
                                .paint(
                                    point(origin_x + line.indent_x, y),
                                    line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                )
                                .ok();
                        },
                    );
                    // Its folding control (Monaco `StickyFoldingIcon`): the
                    // codicon at its 16px, the collapsed ones always shown.
                    if let Some(control) = layout.sticky_lines.get(k).and_then(|l| l.fold.as_ref())
                    {
                        let opacity = if control.collapsed {
                            1.
                        } else {
                            layout.sticky_fold_controls_opacity
                        };
                        if opacity > 0. {
                            paint_chevron(
                                control,
                                colors.folding_control_foreground.opacity(opacity),
                                px(16.),
                                window,
                                cx,
                            );
                        }
                    }
                }
            });
        }

        // Overlay widgets, above everything in the editor. Overflowing
        // widgets are deferred draws, above the rest of the window too.
        for element in &mut overlay_elements {
            element.paint(window, cx);
        }

        // Monaco's `scroll-editor-on-middle-click-dot`: 5px, half opaque.
        if let Some(anchor) = state.middle_scroll_anchor {
            let dot = Bounds::new(anchor - point(px(3.5), px(3.5)), size(px(7.), px(7.)));
            window.paint_quad(quad(
                dot,
                Corners::all(px(3.5)),
                colors.foreground.opacity(0.5),
                Edges::all(px(1.)),
                colors.background.opacity(0.5),
                BorderStyle::Solid,
            ));
        }

        // Free replaced minimap images from the atlas.
        for image in &state.minimap_stale {
            window.drop_image(image.clone()).ok();
        }
        if let (Some(minimap), Some(paint)) = (layout.minimap, layout.minimap_paint.as_ref()) {
            // The editor's background, also where it sits left of the gutter;
            // the canvas (with `minimap.background`) goes over it.
            window.paint_quad(fill(minimap.bounds, colors.background));
            // Monaco `minimap-shadow-visible`: a 6px shadow left of it while
            // the text scrolls right.
            if let Some(band) = paint.shadow {
                window.with_content_mask(Some(ContentMask { bounds: band }), |window| {
                    window.paint_drop_shadows(
                        minimap.bounds,
                        Corners::default(),
                        &[gpui::BoxShadow {
                            color: colors.scrollbar_shadow.opacity(minimap.opacity),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(6.),
                            spread_radius: px(0.),
                            inset: false,
                        }],
                    );
                });
            }
            window.with_content_mask(
                Some(ContentMask {
                    bounds: minimap.bounds,
                }),
                |window| {
                    if let Some(background) = paint.background {
                        window.paint_quad(fill(minimap.bounds, background));
                    }
                    for (image, image_bounds) in &paint.images {
                        window
                            .paint_image(
                                minimap.bounds,
                                *image_bounds,
                                Corners::default(),
                                image.clone(),
                                0,
                                false,
                            )
                            .ok();
                    }
                    for (bounds, color) in &paint.marks {
                        window.paint_quad(fill(*bounds, *color));
                    }
                    for header in &paint.section_headers {
                        if let Some((band, color)) = header.band {
                            window.paint_quad(fill(band, color));
                        }
                        if let Some((label, origin, line_height)) = &header.label {
                            label
                                .paint(*origin, *line_height, TextAlign::Left, None, window, cx)
                                .ok();
                        }
                        if let Some((separator, color)) = header.separator {
                            window.paint_quad(fill(separator, color));
                        }
                    }
                    if let Some((slider, color)) = paint.slider {
                        window.paint_quad(fill(slider, color));
                    }
                    // `minimap.autohide`: fade it into the editor's
                    // background (GPUI images have no opacity).
                    if minimap.opacity < 1. {
                        window.paint_quad(fill(
                            minimap.bounds,
                            colors.background.opacity(1. - minimap.opacity),
                        ));
                    }
                },
            );
        }
    });
}

/// A slider's length on a track of `track` pixels showing `visible` of
/// `scroll` pixels (Monaco `ScrollbarState._computeValues`:
/// `round(max(MINIMUM_SLIDER_SIZE, floor(visible * track / scroll)))`), kept
/// within the track.
fn slider_size(track: Pixels, visible: Pixels, scroll: Pixels) -> Pixels {
    let track = f32::from(track).max(0.);
    let size = (f32::from(visible) * track / f32::from(scroll).max(1.))
        .floor()
        .max(MIN_SLIDER)
        .round();
    px(size.min(track))
}

/// The scroll top revealing the cursors at `top` (clamped to
/// `max_scroll_top`): Monaco `onRevealRangeRequest` jumps there when that
/// moves the scroll a line or less, whatever the scroll type. The
/// horizontal reveal keeps the request's scroll type, as in Monaco.
fn cursor_reveal_top(
    editor: &mut CodeEditor,
    top: Pixels,
    max_scroll_top: Pixels,
    line_height: Pixels,
) -> Pixels {
    let top = top.clamp(px(0.), max_scroll_top);
    if (editor.scroll_position().y - top).abs() <= line_height {
        editor.animation.jump_vertically();
    }
    top
}

/// Monaco `ViewLines._computeScrollLeftToReveal`: the scroll left showing
/// the request's ranges on the laid-out `lines`, or `None` when one isn't
/// laid out, or cursors span lines or don't fit.
fn scroll_left_to_reveal(
    request: &crate::editor::HorizontalReveal,
    lines: &[LineLayout],
    scroll_left: Pixels,
    viewport_width: Pixels,
    right_padding: Pixels,
) -> Option<Pixels> {
    // Monaco `ViewLines.HORIZONTAL_EXTRA_PX`.
    const HORIZONTAL_EXTRA_PX: Pixels = px(30.);
    let x_of = |point: PointUtf16| {
        lines
            .iter()
            .find(|line| line.contains(point))
            .map(|line| line.x_for_column(point.column))
    };
    let mut box_start = Pixels::MAX;
    let mut box_end = px(0.);
    for range in &request.ranges {
        if request.cursors && range.start.row != range.end.row {
            return None;
        }
        let start = x_of(range.start)?;
        let end = x_of(range.end).unwrap_or(start);
        box_start = box_start.min(start.min(end)).round();
        box_end = box_end.max(start.max(end)).round();
    }
    if !request.minimal {
        box_start = (box_start - HORIZONTAL_EXTRA_PX).max(px(0.));
        box_end += right_padding;
    }
    if request.cursors && box_end - box_start > viewport_width {
        return None;
    }
    Some(px(crate::view::reveal::minimum_scrolling(
        f32::from(scroll_left),
        f32::from(scroll_left + viewport_width),
        f32::from(box_start),
        f32::from(box_end),
        false,
        false,
    )))
}

/// A scrollbar arrow: a small triangle pointing out of the bar.
fn paint_scrollbar_arrow(
    bounds: Bounds<Pixels>,
    vertical: bool,
    start: bool,
    color: Hsla,
    window: &mut Window,
) {
    let center = bounds.center();
    let r = bounds.size.width.min(bounds.size.height) * 0.3;
    let points = match (vertical, start) {
        (true, true) => [
            point(center.x, center.y - r),
            point(center.x + r, center.y + r / 2.),
            point(center.x - r, center.y + r / 2.),
        ],
        (true, false) => [
            point(center.x, center.y + r),
            point(center.x - r, center.y - r / 2.),
            point(center.x + r, center.y - r / 2.),
        ],
        (false, true) => [
            point(center.x - r, center.y),
            point(center.x + r / 2., center.y - r),
            point(center.x + r / 2., center.y + r),
        ],
        (false, false) => [
            point(center.x + r, center.y),
            point(center.x - r / 2., center.y + r),
            point(center.x - r / 2., center.y - r),
        ],
    };
    let mut path = PathBuilder::fill();
    path.move_to(points[0]);
    path.line_to(points[1]);
    path.line_to(points[2]);
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// The font and size of a glyph margin glyph: a codicon (the codicon
/// font, from [`crate::codicons::decoration_text`]) is Monaco's `cgmr
/// codicon` element, `font: 16px/1 codicon` (`codicon.css`) whatever the
/// editor's font size; other text is in the editor's font.
pub(crate) fn glyph_font(
    codicon_font: Option<Font>,
    editor_font: &Font,
    font_size: Pixels,
) -> (Font, Pixels) {
    match codicon_font {
        Some(font) => (font, px(16.)),
        None => (editor_font.clone(), font_size),
    }
}

/// Paints a shaped codicon centered in `bounds`.
pub(crate) fn paint_icon(
    shaped: ShapedLine,
    bounds: Bounds<Pixels>,
    size: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let origin = point(
        bounds.center().x - shaped.width / 2.,
        bounds.center().y - size / 2.,
    );
    shaped
        .paint(origin, size, TextAlign::Left, None, window, cx)
        .ok();
}

/// The lightbulb (Monaco `LightBulbWidget`): its 16px codicon, or without
/// the codicon font a round bulb over a small base.
pub(crate) fn paint_lightbulb(
    bounds: Bounds<Pixels>,
    color: Hsla,
    icon: crate::codicons::Codicon,
    window: &mut Window,
    cx: &mut App,
) {
    let icon_size = bounds.size.height.min(px(16.));
    if let Some(shaped) = crate::codicons::shape_icon(icon, icon_size, color, window, cx) {
        paint_icon(shaped, bounds, icon_size, window, cx);
        return;
    }
    let h = bounds.size.height;
    let center = point(
        bounds.left() + bounds.size.width / 2.,
        bounds.top() + h * 0.4,
    );
    let radius = h * 0.3;
    let mut path = PathBuilder::fill();
    for i in 0..=16 {
        let angle = std::f32::consts::TAU * i as f32 / 16.;
        let p = point(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        );
        if i == 0 {
            path.move_to(p);
        } else {
            path.line_to(p);
        }
    }
    path.close();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
    let base = Bounds::new(
        point(center.x - h * 0.13, bounds.top() + h * 0.7),
        size(h * 0.26, h * 0.16),
    );
    window.paint_quad(fill(base, color));
}

/// Monaco's current line highlight (`AbstractLineHighlightOverlay`), as
/// boxes: every cursor's view line, and with viewport wrapping every view
/// line of its model line, gets a gutter box (`renderLineHighlight`
/// `gutter` or `all`, selection or not) and a text area box (`line` or
/// `all`, only while every selection is empty). The cursor's own view
/// line also gets the border (`current-line-exact`), 1px in high contrast
/// themes; the gutter box has none while the focused editor's
/// `editor.lineHighlightBackground` fills it, and none on its right in
/// `all` mode (`current-line-margin-both`). Unfocused, the boxes take
/// `editor.inactiveLineHighlightBackground`.
fn current_line_highlights(
    layout: &EditorLayout,
    options: &EditorOptions,
    colors: &EditorColors,
    high_contrast: bool,
    selections: &[Selection],
    cursor_view_lines: &[u32],
    focused: bool,
) -> Vec<LineHighlight> {
    let mode = options.render_line_highlight;
    let shown = !options.render_line_highlight_only_when_focus || focused;
    let in_margin = matches!(mode, RenderLineHighlight::Gutter | RenderLineHighlight::All) && shown;
    let in_content = matches!(mode, RenderLineHighlight::Line | RenderLineHighlight::All)
        && selections.iter().all(|s| s.is_empty())
        && shown;
    if !in_margin && !in_content {
        return Vec::new();
    }
    let mut exact: Vec<u32> = cursor_view_lines.to_vec();
    exact.sort_unstable();
    exact.dedup();
    // Monaco `_wordWrap` is `isViewportWrapping`: the cursor's whole model
    // line is highlighted.
    let wrapped_rows: Vec<u32> = if layout.layout_info.is_viewport_wrapping {
        let mut rows: Vec<u32> = exact
            .iter()
            .filter_map(|line| layout.view_line(*line).map(|l| l.row))
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    } else {
        Vec::new()
    };
    let background = if focused {
        colors.line_highlight_background
    } else {
        colors.inactive_line_highlight_background
    };
    let border_width = if high_contrast { px(1.) } else { px(2.) };
    let bounds = layout.bounds;
    let text = layout.text_bounds;
    // `max(scrollWidth, contentWidth)` from the content's start.
    let content_width = layout.content_width.max(layout.layout_info.content_width);
    let mut boxes = Vec::new();
    for line in &layout.lines {
        let is_exact = exact.binary_search(&line.view_line).is_ok();
        if !is_exact && wrapped_rows.binary_search(&line.row).is_err() {
            continue;
        }
        let top = layout.line_top(line.view_line);
        let height = layout.line_height_of(line.view_line);
        let border = line_highlight_border(is_exact, colors, border_width);
        if in_margin {
            let margin_border = border
                .filter(|_| !(focused && colors.line_highlight_background.is_some()))
                .map(|(color, edges)| {
                    let right = if in_content { px(0.) } else { edges.right };
                    (color, Edges { right, ..edges })
                });
            boxes.push(LineHighlight {
                view_line: line.view_line,
                margin: true,
                bounds: Bounds::new(
                    point(bounds.left(), top),
                    size(text.left() - bounds.left(), height),
                ),
                background,
                border: margin_border,
            });
        }
        if in_content {
            boxes.push(LineHighlight {
                view_line: line.view_line,
                margin: false,
                bounds: Bounds::new(
                    point(layout.text_origin_x(), top),
                    size(content_width, height),
                ),
                background,
                border,
            });
        }
    }
    boxes
}

/// The current line highlight's border on the cursor's own view line.
fn line_highlight_border(
    exact: bool,
    colors: &EditorColors,
    width: Pixels,
) -> Option<(Hsla, Edges<Pixels>)> {
    colors
        .line_highlight_border
        .filter(|_| exact)
        .map(|color| (color, Edges::all(width)))
}

/// Paints [`current_line_highlights`], the text area's boxes clipped to it
/// (the vertical scrollbar included, as Monaco's run under it).
fn paint_current_line_highlight(state: &PrepaintState, window: &mut Window) {
    let layout = &state.layout;
    if layout.line_highlights.is_empty() {
        return;
    }
    let text = layout.text_bounds;
    let content_right = (text.left() + layout.layout_info.content_width).min(layout.bounds.right());
    let content_mask = Bounds::from_corners(
        point(text.left(), layout.bounds.top()),
        point(content_right.max(text.right()), layout.bounds.bottom()),
    );
    for highlight in &layout.line_highlights {
        let paint = |window: &mut Window| {
            if let Some(background) = highlight.background {
                window.paint_quad(fill(highlight.bounds, background));
            }
            if let Some((color, edges)) = highlight.border {
                window.paint_quad(quad(
                    highlight.bounds,
                    Corners::default(),
                    gpui::transparent_black(),
                    edges,
                    color,
                    BorderStyle::Solid,
                ));
            }
        };
        if highlight.margin {
            paint(window);
        } else {
            window.with_content_mask(
                Some(ContentMask {
                    bounds: content_mask,
                }),
                paint,
            );
        }
    }
}

/// Monaco's folded-region placeholder (`.inline-folded:after` in
/// `folding.css`): a plain "⋯" (U+22EF) in the editor font, in
/// `editor.foldPlaceholderForeground` (unset in high contrast themes,
/// where it takes the text color).
fn paint_fold_placeholder(
    x: Pixels,
    top: Pixels,
    layout: &EditorLayout,
    colors: &EditorColors,
    window: &mut Window,
    cx: &mut App,
) {
    const ELLIPSIS: &str = "\u{22EF}";
    let color = colors
        .fold_placeholder_foreground
        .unwrap_or(colors.foreground);
    let shaped = window.text_system().shape_line(
        ELLIPSIS.into(),
        layout.metrics.font_size,
        &[run(ELLIPSIS.len(), &layout.metrics.font, color)],
        None,
    );
    shaped
        .paint(
            point(x, top),
            layout.metrics.line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        )
        .ok();
}

/// A folding control (Monaco `foldingDecorations.ts`): its
/// [`FoldingIcon`](crate::view::folding::FoldingIcon)'s codicon (by default
/// `chevron-down` when expanded and `chevron-right` when collapsed, manual
/// ranges' too), `icon_size` big and centered (`folding.css`); without the
/// codicon font, a drawn chevron.
fn paint_chevron(
    control: &FoldControl,
    color: Hsla,
    icon_size: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let icon = control.icon().codicon(cx);
    let icon_size = icon_size.min(control.bounds.size.height);
    if let Some(shaped) = crate::codicons::shape_icon(icon, icon_size, color, window, cx) {
        paint_icon(shaped, control.bounds, icon_size, window, cx);
        return;
    }
    let center = control.bounds.center();
    let half = control.bounds.size.width.min(control.bounds.size.height) * 0.18;
    let mut path = PathBuilder::stroke(px(1.5));
    if control.collapsed {
        path.move_to(point(center.x - half / 2., center.y - half));
        path.line_to(point(center.x + half / 2., center.y));
        path.line_to(point(center.x - half / 2., center.y + half));
    } else {
        path.move_to(point(center.x - half, center.y - half / 2.));
        path.line_to(point(center.x, center.y + half / 2.));
        path.line_to(point(center.x + half, center.y - half / 2.));
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// Monaco `WhitespaceOverlay` with its default SVG rendering
/// (`_renderCircle`, `_renderArrow`): a dot a seventh of a space wide in the
/// middle of each space, and an arrow 0.8 spaces long from the start of each
/// tab, both centered vertically.
fn paint_whitespace(
    marks: &[(gpui::Point<Pixels>, bool)],
    layout: &EditorLayout,
    color: Hsla,
    window: &mut Window,
) {
    let space_width = f32::from(layout.metrics.space_width);
    let line_height = f32::from(layout.metrics.line_height);
    let radius = space_width / 7.;
    let mut arrows = PathBuilder::fill();
    let mut has_arrows = false;
    for (origin, is_tab) in marks {
        let (left, top) = (f32::from(origin.x), f32::from(origin.y));
        let cy = top + line_height / 2.;
        if *is_tab {
            // Monaco's ten-point arrow: a shaft `strokeWidth` thick and a
            // head, mirrored about the middle of the line.
            let stroke = space_width / 7.;
            let p2x = 100. / 125. * space_width;
            let p1 = (0., stroke / 2.);
            let p2 = (p2x, p1.1);
            let p3 = (p2.0 - 0.2 * p2.0, p2.1 + 0.2 * p2.0);
            let p4 = (p3.0 + 0.1 * p2.0, p3.1 + 0.1 * p2.0);
            let p5 = (p4.0 + 0.35 * p2.0, p4.1 - 0.35 * p2.0);
            let points = [
                p1,
                p2,
                p3,
                p4,
                p5,
                (p5.0, -p5.1),
                (p4.0, -p4.1),
                (p3.0, -p3.1),
                (p2.0, -p2.1),
                (p1.0, -p1.1),
            ];
            let at = |(x, y): (f32, f32)| point(px(left + x), px(cy + y));
            arrows.move_to(at(points[0]));
            for p in &points[1..] {
                arrows.line_to(at(*p));
            }
            arrows.close();
            has_arrows = true;
        } else {
            let cx = left + space_width / 2.;
            window.paint_quad(quad(
                Bounds::new(
                    point(px(cx - radius), px(cy - radius)),
                    size(px(radius * 2.), px(radius * 2.)),
                ),
                Corners::all(px(radius)),
                color,
                Edges::default(),
                gpui::transparent_black(),
                BorderStyle::Solid,
            ));
        }
    }
    if has_arrows && let Ok(path) = arrows.build() {
        window.paint_path(path, color);
    }
}

/// Paints the cursors (Monaco `ViewCursors`): each box in its color (or
/// outlined), blinking, with the character inside a block cursor drawn in
/// the cursor's background color, and in high contrast themes 1px sides in
/// that color while the primary selection isn't empty.
fn paint_cursors(state: &PrepaintState, window: &mut Window) {
    let layout = &state.layout;
    // Monaco `has-selection`: the primary selection only.
    let has_selection = state.selections.first().is_some_and(|s| !s.is_empty());
    for cursor in &state.cursors {
        let height = cursor.bounds.size.height * state.cursor_scale;
        let bounds = Bounds::new(
            point(
                cursor.bounds.left(),
                cursor.bounds.top() + (cursor.bounds.size.height - height) / 2.,
            ),
            size(cursor.bounds.size.width, height),
        );
        let color = cursor.color.opacity(state.cursor_opacity);
        let text_color = cursor.text_color.opacity(state.cursor_opacity);
        if state.cursor_outline {
            window.paint_quad(quad(
                bounds,
                Corners::default(),
                gpui::transparent_black(),
                Edges::all(px(1.)),
                color,
                BorderStyle::Solid,
            ));
        } else {
            window.paint_quad(fill(bounds, color));
        }
        if let Some((view_line, range, shift)) = &cursor.glyph
            && let Some(line) = layout.view_line(*view_line)
        {
            let origin = point(
                layout.text_origin_x() + line.indent_x,
                layout.text_top(line.view_line),
            ) + *shift;
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                line.shaped.paint_glyphs(
                    range.clone(),
                    origin,
                    layout.metrics.line_height,
                    text_color,
                    window,
                );
            });
        }
        if state.high_contrast && has_selection {
            for x in [bounds.left(), bounds.right() - px(1.)] {
                window.paint_quad(fill(
                    Bounds::new(point(x, bounds.top()), size(px(1.), bounds.size.height)),
                    text_color,
                ));
            }
        }
    }
}

/// The x range (from the text's start) of the block selection on each laid
/// out view line it covers, with one uniform visible-column range. Short
/// lines are extended to the same rectangle with the cell advance.
pub(crate) fn block_selection_rows<'a>(
    layout: &'a EditorLayout,
    data: crate::cursor::ColumnSelectData,
) -> Vec<(Pixels, Pixels, &'a LineLayout)> {
    let first_row = data.from_row.min(data.to_row);
    let last_row = data.from_row.max(data.to_row);
    let left = data.from_visible_column.min(data.to_visible_column);
    let right = data.from_visible_column.max(data.to_visible_column);
    if right <= left {
        return Vec::new();
    }
    let space_width = layout.metrics.space_width;
    let em_width = layout.metrics.em_width;
    layout
        .lines
        .iter()
        .filter(|line| (first_row..=last_row).contains(&line.view_line))
        .map(|line| {
            let from = line.x_for_visible_column(left, space_width, em_width);
            let to = line.x_for_visible_column(right, space_width, em_width);
            (from, to.max(from), line)
        })
        .collect()
}

/// The x range (from the text's start) of `selection`, in view positions,
/// on each laid out view line it covers: Monaco's `SelectionsOverlay`
/// visible ranges, extended by a character where it continues on the next
/// model line.
pub(crate) fn selection_rows<'a>(
    layout: &'a EditorLayout,
    selection: &Selection,
) -> Vec<(Pixels, Pixels, &'a LineLayout)> {
    // Monaco `typicalHalfwidthCharacterWidth`, added where the selection
    // continues on the next model line.
    let eol_width = layout.metrics.em_width;
    let start: PointUtf16 = selection.start();
    let end: PointUtf16 = selection.end();
    let mut rows = Vec::new();
    for line in &layout.lines {
        let view_line = line.view_line;
        if view_line < start.row || view_line > end.row {
            continue;
        }
        // Selected view columns of this view line.
        let from = if view_line == start.row {
            line.x_for_view_column(start.column)
        } else {
            line.x_for_view_column(line.view_start)
        };
        let to = if view_line < end.row {
            // Continues past this view line.
            line.width()
                + if line.is_last_segment {
                    eol_width
                } else {
                    px(0.)
                }
        } else {
            line.x_for_view_column(end.column)
        };
        rows.push((from, to.max(from), line));
    }
    rows
}

/// Monaco `SelectionsOverlay`: each selection (in view positions, so it
/// covers the injected text inside it) as a rectangle on each view line,
/// extended by a character where it continues on the next model line,
/// with `roundedSelection`'s outer corners rounded and its inner corners
/// joined by reverse-rounded pieces, and 1px insets between several
/// selections. Every selection's inner-corner pieces are painted before the
/// rectangles, as Monaco renders them.
fn paint_selections(
    layout: &EditorLayout,
    selections: &[Selection],
    origin_x: Pixels,
    color: Hsla,
    background: Hsla,
    rounded: bool,
    window: &mut Window,
) {
    use crate::view::selections::{CornerStyle, ROUNDED_PIECE_WIDTH, corner_styles, insets};
    // Monaco `typicalHalfwidthCharacterWidth`, added where the selection
    // continues on the next model line.
    let eol_width = layout.metrics.em_width;
    let block = layout
        .block_selection
        .map(|data| block_selection_rows(layout, data));
    let multiple = block.is_none() && selections.len() > 1;
    let radius = px(3.);
    let piece = px(ROUNDED_PIECE_WIDTH);
    // (bounds, corners) of every selection's rectangles, for the second
    // pass.
    let mut rects: Vec<(Bounds<Pixels>, Corners<Pixels>)> = Vec::new();
    let groups = block.map(|rows| vec![rows]).unwrap_or_else(|| {
        selections
            .iter()
            .filter(|s| !s.is_empty())
            .map(|selection| selection_rows(layout, selection))
            .collect()
    });
    for rows in &groups {
        let styles = (rounded && !rows.is_empty()).then(|| {
            let spans: Vec<(f32, f32)> = rows
                .iter()
                .map(|(from, to, _)| (f32::from(*from), f32::from(*to)))
                .collect();
            corner_styles(&spans, f32::from(eol_width))
        });
        for (ix, (from, to, line)) in rows.iter().enumerate() {
            let (top, bottom) = insets(ix, rows.len(), multiple);
            let line_top = layout.line_top(line.view_line);
            let bounds = Bounds::from_corners(
                point(origin_x + *from, line_top + px(top)),
                point(
                    origin_x + *to,
                    line_top + layout.line_height_of(line.view_line) - px(bottom),
                ),
            );
            let Some(styles) = styles.as_ref().map(|styles| styles[ix]) else {
                rects.push((bounds, Corners::default()));
                continue;
            };
            let round = |style: CornerStyle| {
                if style == CornerStyle::Extern {
                    radius
                } else {
                    px(0.)
                }
            };
            let is_intern = |style: CornerStyle| style == CornerStyle::Intern;
            // Reverse-rounded corners: a selection-colored piece outside
            // the rectangle, then the editor background over it with the
            // opposite corner rounded.
            for (left, top_style, bottom_style, start_side) in [
                (
                    bounds.left() - piece,
                    styles.start_top,
                    styles.start_bottom,
                    true,
                ),
                (bounds.right(), styles.end_top, styles.end_bottom, false),
            ] {
                if !is_intern(top_style) && !is_intern(bottom_style) {
                    continue;
                }
                let piece_bounds =
                    Bounds::new(point(left, bounds.top()), size(piece, bounds.size.height));
                window.paint_quad(fill(piece_bounds, color));
                let r = |intern: bool| if intern { radius } else { px(0.) };
                let corners = if start_side {
                    Corners {
                        top_right: r(is_intern(top_style)),
                        bottom_right: r(is_intern(bottom_style)),
                        ..Corners::default()
                    }
                } else {
                    Corners {
                        top_left: r(is_intern(top_style)),
                        bottom_left: r(is_intern(bottom_style)),
                        ..Corners::default()
                    }
                };
                window.paint_quad(quad(
                    piece_bounds,
                    corners,
                    background,
                    Edges::default(),
                    gpui::transparent_black(),
                    BorderStyle::Solid,
                ));
            }
            rects.push((
                bounds,
                Corners {
                    top_left: round(styles.start_top),
                    bottom_left: round(styles.start_bottom),
                    top_right: round(styles.end_top),
                    bottom_right: round(styles.end_bottom),
                },
            ));
        }
    }
    for (bounds, corners) in rects {
        if bounds.size.width <= px(0.) {
            continue;
        }
        window.paint_quad(quad(
            bounds,
            corners,
            color,
            Edges::default(),
            gpui::transparent_black(),
            BorderStyle::Solid,
        ));
    }
}

/// X range of `start..end` (model points) on `line`, or `None` if it doesn't
/// intersect. Ranges continuing past the line end stop at the text end.
///
/// As Monaco's `convertModelRangeToViewRange` (start affinity right, end
/// affinity left, and right for an empty range), a range starting at a
/// wrap point isn't on the view line before it, one ending there isn't on
/// the view line after it, and an empty range there is only on the later
/// one.
fn decoration_x_range(
    line: &LineLayout,
    start: PointUtf16,
    end: PointUtf16,
) -> Option<(Pixels, Pixels)> {
    if line.row < start.row || line.row > end.row {
        return None;
    }
    let from_col = if line.row == start.row {
        start.column
    } else {
        0
    };
    let to_col = if line.row == end.row {
        end.column
    } else {
        u32::MAX
    };
    if to_col < line.columns.start || from_col > line.columns.end {
        return None;
    }
    // At the wrap point ending this view line (there's a later one).
    if !line.is_last_segment && from_col >= line.columns.end {
        return None;
    }
    // At the wrap point starting this view line, for a non-empty range.
    if line.columns.start > 0 && to_col <= line.columns.start && from_col < to_col {
        return None;
    }
    let from = line.x_for_column(from_col.max(line.columns.start));
    let to = if to_col > line.columns.end {
        line.width()
    } else {
        line.x_for_column(to_col)
    };
    Some((from, to.max(from)))
}

/// Overlays `top` styles on `base` (both sorted, non-overlapping byte
/// ranges): `top`'s foreground replaces, font flags combine.
fn overlay_styles(
    base: &[(Range<usize>, TokenStyle)],
    top: &[(Range<usize>, TokenStyle)],
) -> Vec<(Range<usize>, TokenStyle)> {
    let mut bounds: Vec<usize> = base
        .iter()
        .chain(top.iter())
        .flat_map(|(range, _)| [range.start, range.end])
        .collect();
    bounds.sort_unstable();
    bounds.dedup();
    let mut result: Vec<(Range<usize>, TokenStyle)> = Vec::new();
    // A sweep: each list's first span that hasn't ended yet, so long lines
    // with many spans stay linear.
    let (mut base_ix, mut top_ix) = (0, 0);
    let covering = |spans: &[(Range<usize>, TokenStyle)], ix: &mut usize, start, end| {
        while *ix < spans.len() && spans[*ix].0.end <= start {
            *ix += 1;
        }
        // The last of the spans from here that cover it (later ones win).
        spans[*ix..]
            .iter()
            .take_while(|(range, _)| range.start <= start)
            .filter(|(range, _)| end <= range.end)
            .last()
            .map(|(_, style)| *style)
    };
    for pair in bounds.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let base_style = covering(base, &mut base_ix, start, end);
        let top_style = covering(top, &mut top_ix, start, end);
        let style = match (base_style, top_style) {
            (None, None) => continue,
            (Some(style), None) | (None, Some(style)) => style,
            (Some(base), Some(top)) => TokenStyle {
                foreground: top.foreground.or(base.foreground),
                bold: base.bold || top.bold,
                italic: base.italic || top.italic,
                underline: base.underline || top.underline,
                strikethrough: base.strikethrough || top.strikethrough,
                opacity: match (base.opacity, top.opacity) {
                    (Some(a), Some(b)) => Some(a * b),
                    (a, b) => a.or(b),
                },
            },
        };
        match result.last_mut() {
            Some((range, last)) if range.end == start && *last == style => range.end = end,
            _ => result.push((start..end, style)),
        }
    }
    result
}

/// An embedded view waiting to be laid out.
pub(crate) enum Embedded {
    Zone {
        view: gpui::AnyView,
        bounds: Bounds<Pixels>,
        /// Painted over the gutter, outside the text area's clip.
        full_width: bool,
        captures_wheel: bool,
    },
    /// A zone's margin part (Monaco `marginDomNode`), in the gutter.
    ZoneMargin {
        view: gpui::AnyView,
        bounds: Bounds<Pixels>,
    },
    Content {
        view: gpui::AnyView,
        /// Top-left of the anchored character's line.
        anchor: gpui::Point<Pixels>,
        /// The secondary position's x, on the same line.
        secondary_x: Option<Pixels>,
        /// The line's height.
        line_height: Pixels,
        preference: Vec<ContentWidgetPreference>,
        /// When it overflows the editor: its layer and room.
        overflow: Option<(usize, crate::widgets::OverflowRoomCell)>,
        /// Monaco `useDisplayNone`: placed, but not laid out or painted.
        display_none: bool,
        /// Monaco `beforeRender` and `afterRender`.
        hooks: Option<std::rc::Rc<crate::widgets::ContentWidgetHooks>>,
    },
    Overlay {
        view: gpui::AnyView,
        position: OverlayPosition,
        stack_ordinal: Option<i32>,
        /// When it overflows the editor: its layer.
        overflow: Option<usize>,
        /// The glyph hover's left edge and the middle of its line, in the
        /// window, to place it by instead of `position`.
        beside_gutter: Option<gpui::Point<Pixels>>,
    },
    Glyph {
        view: gpui::AnyView,
        bounds: Bounds<Pixels>,
    },
}

impl Embedded {
    /// The embedded view's entity, which identifies the widget.
    fn view_id(&self) -> gpui::EntityId {
        match self {
            Self::Zone { view, .. }
            | Self::ZoneMargin { view, .. }
            | Self::Content { view, .. }
            | Self::Overlay { view, .. }
            | Self::Glyph { view, .. } => view.entity_id(),
        }
    }
}

/// Each zone's view line (`None`: hidden), cached for `key` (the view
/// lines' generation, the text version and the zones generation).
fn zone_view_rows(
    editor: &mut CodeEditor,
    view_lines: &ViewLines,
    key: crate::widgets::ZoneRowsKey,
    cx: &App,
) -> Vec<Option<i64>> {
    let model = editor.model().clone();
    let buffer = model.read(cx).buffer();
    let cached = editor
        .widgets
        .zone_rows
        .as_ref()
        .filter(|(k, _)| *k == key)
        .map(|(_, rows)| rows.clone());
    let rows = cached.unwrap_or_else(|| {
        // Re-based on this version, so resolving stays cheap as edits
        // pile up.
        let offsets: Vec<Option<usize>> = editor
            .widgets
            .zones
            .iter_mut()
            .map(|zone| {
                let anchor = zone.anchor.as_mut()?;
                *anchor = buffer.refresh(anchor);
                Some(buffer.resolve(anchor))
            })
            .collect();
        // From the last rows through the edits since (there can be tens
        // of thousands of zones, e.g. code lenses).
        let model_id = model.entity_id();
        let zones_generation = editor.widgets.zones_generation;
        let previous = editor
            .widgets
            .zone_model_rows
            .as_ref()
            .filter(|last| last.model == model_id && last.zones_generation == zones_generation)
            .map(|last| (last.version, &last.rope, last.rows.as_slice()));
        let zone_rows = zone_model_rows(buffer, &offsets, previous);
        editor.widgets.zone_model_rows = Some(crate::widgets::ZoneModelRows {
            model: model_id,
            zones_generation,
            version: buffer.version(),
            rope: buffer.rope().clone(),
            rows: zone_rows.clone(),
        });
        let rope = buffer.rope();
        let max_row = rope.max_point().row;
        // Nothing folded or wrapped: each row is its one view line.
        let identity =
            view_lines.hidden().is_empty() && view_lines.line_count() == rope.line_count();
        offsets
            .iter()
            .zip(zone_rows)
            .zip(&editor.widgets.zones)
            .map(|((offset, row), zone)| {
                // No anchor: above the first line.
                let Some(offset) = *offset else {
                    return Some(-1);
                };
                if identity {
                    return Some(i64::from(row));
                }
                // The zone's column: its anchor's with `afterColumn`,
                // else the line's end. Measured only when needed: this
                // runs for every zone after each edit.
                let column = zone
                    .after_column
                    .then(|| buffer.offset_to_point_utf16(offset).column);
                // The position right after the zone: the next line's
                // start after a line's end (the last line's end at the
                // end of the text).
                let at_line_end = column.is_none_or(|c| c >= rope.line_len_utf16(row));
                let before_row = if at_line_end {
                    (row + 1).min(max_row)
                } else {
                    row
                };
                if !zone.show_in_hidden_areas && view_lines.is_row_hidden(before_row) {
                    return None;
                }
                if !zone.after_column && !view_lines.is_row_hidden(row) {
                    let lines = view_lines.view_lines_of_row(row);
                    return Some(lines.end.max(lines.start + 1) as i64 - 1);
                }
                let column = column.unwrap_or_else(|| rope.line_len_utf16(row));
                let point = PointUtf16::new(row, column);
                let prefer_previous = zone.after_column_affinity.prefers_previous();
                Some(view_lines.to_view(point, prefer_previous).0 as i64)
            })
            .collect()
    });
    editor.widgets.zone_rows = Some((key, rows.clone()));
    rows
}

/// The shown zones (with `rows`, their view lines) in layout order, their
/// layout and the widest minimum width.
fn zone_frame(
    zones: &[crate::widgets::ZoneState],
    rows: &[Option<i64>],
    key: crate::widgets::ZoneFrameKey,
    line_height: Pixels,
    padding_top: Pixels,
    mut specs: Vec<ZoneSpec>,
) -> crate::widgets::ZoneFrame {
    specs.clear();
    specs.extend(
        zones
            .iter()
            .zip(rows)
            .enumerate()
            .filter_map(|(index, (zone, after))| {
                let height = match zone.height {
                    crate::widgets::ZoneHeight::Lines(lines) => line_height * lines,
                    crate::widgets::ZoneHeight::Pixels(height) => height,
                };
                Some(ZoneSpec {
                    index,
                    after: (*after)?,
                    ordinal: zone.ordinal,
                    height,
                    views: zone.views.clone(),
                    full_width: zone.full_width,
                    captures_wheel: zone.captures_wheel,
                })
            }),
    );
    // Monaco `LinesLayout`: zones after the same view line by ordinal, ties
    // in insertion order (a stable sort).
    if !specs.is_sorted_by_key(|zone| (zone.after, zone.ordinal)) {
        specs.sort_by_key(|zone| (zone.after, zone.ordinal));
    }
    // The heights by view line, then insertion (the order they're summed
    // in), and `padding.top` before everything but the view zones above
    // the first line.
    let mut order: Vec<(i64, usize, Pixels)> = specs
        .iter()
        .map(|zone| (zone.after, zone.index, zone.height))
        .collect();
    if !order.is_sorted_by_key(|(after, index, _)| (*after, *index)) {
        order.sort_by_key(|(after, index, _)| (*after, *index));
    }
    let mut heights: Vec<(i64, Pixels)> = Vec::with_capacity(order.len() + 1);
    heights.extend(order.iter().map(|(after, _, height)| (*after, *height)));
    if padding_top > px(0.) {
        let at = heights.partition_point(|(after, _)| *after <= -1);
        heights.insert(at, (-1, padding_top));
    }
    crate::widgets::ZoneFrame {
        key,
        specs: std::rc::Rc::new(specs),
        layout: ZoneLayout::new(heights),
        min_width: zones
            .iter()
            .map(|zone| zone.min_width)
            .fold(px(0.), Pixels::max),
    }
}

/// Each zone's model row in `buffer`, by its anchor's offset (`None`: no
/// anchor, row 0). With `previous` (the text version, its text and the
/// rows then) for the same zones, rows outside the edits since move by the
/// lines those added or removed, and only zones in edited text are looked
/// up again; otherwise all of them are, in one forward pass over the text.
pub(crate) fn zone_model_rows(
    buffer: &text::Buffer,
    offsets: &[Option<usize>],
    previous: Option<(text::Version, &Rope, &[u32])>,
) -> Vec<u32> {
    // Beyond this many edits (multi-cursor typing, a replace all), looking
    // every row up is about as fast.
    const MAX_EDITS: usize = 64;
    let rope = buffer.rope();
    if let Some((version, old_rope, old_rows)) = previous
        && old_rows.len() == offsets.len()
    {
        let patch = buffer.edits_since(version);
        if patch.edits().len() <= MAX_EDITS {
            // Per edit: where it is in the current text, and how far it
            // moved the rows after it (those of the edits before included).
            let edits: Vec<(Range<usize>, i64)> = patch
                .edits()
                .iter()
                .map(|edit| {
                    let new_row = rope.offset_to_point(edit.new.end).row;
                    let old_row = old_rope.offset_to_point(edit.old.end).row;
                    (edit.new.clone(), i64::from(new_row) - i64::from(old_row))
                })
                .collect();
            return offsets
                .iter()
                .zip(old_rows)
                .map(|(offset, &old_row)| {
                    let Some(offset) = *offset else {
                        return 0;
                    };
                    let after = edits.partition_point(|(range, _)| range.start <= offset);
                    match after.checked_sub(1).map(|ix| &edits[ix]) {
                        // Before every edit.
                        None => old_row,
                        // In edited text.
                        Some((range, _)) if offset <= range.end => rope.offset_to_point(offset).row,
                        Some((_, delta)) => (i64::from(old_row) + delta) as u32,
                    }
                })
                .collect();
        }
    }
    let mut order: Vec<usize> = (0..offsets.len())
        .filter(|&i| offsets[i].is_some())
        .collect();
    order.sort_by_key(|&i| offsets[i]);
    let sorted: Vec<usize> = order.iter().filter_map(|&i| offsets[i]).collect();
    let mut rows = vec![0u32; offsets.len()];
    for (&i, point) in order.iter().zip(rope.offsets_to_points(&sorted)) {
        rows[i] = point.row;
    }
    rows
}

/// A view zone as laid out this frame.
pub(crate) struct ZoneSpec {
    /// Its index in `Widgets::zones`.
    index: usize,
    /// The view line it's after (-1: above the first line).
    after: i64,
    /// Monaco's ordinal among zones after the same view line.
    ordinal: i64,
    height: Pixels,
    views: std::rc::Rc<crate::widgets::ZoneViews>,
    full_width: bool,
    captures_wheel: bool,
}

/// Monaco `ContentWidget._reduceAnchorCoordinates`: the anchor's x moved
/// toward the secondary position's, keeping a full-width character's width
/// of a `width` wide widget over the primary position.
fn reduce_anchor_x(
    primary: Pixels,
    secondary: Option<Pixels>,
    width: Pixels,
    char: Pixels,
) -> Pixels {
    let Some(secondary) = secondary else {
        return primary;
    };
    if secondary < primary {
        secondary.max(primary - width + char)
    } else {
        secondary.min(primary + width - char)
    }
}

/// Where overflowing widgets paint among GPUI's deferred draws: above
/// GPUI's usual popovers (priority 1), then by their layer.
const OVERFLOW_PRIORITY: usize = 2;

/// An overflowing widget, wrapped to block the mouse from what's under it
/// (Monaco's overflow widgets are outside the editor's scrollable element,
/// so neither the editor nor the page under them gets their wheel or
/// clicks), with the arrow pointer. A widget that asks for a part beside
/// its anchored one in `room` (the suggest widget's details panel) blocks
/// it under those two parts only, and the rest of its box lets the mouse
/// through (Monaco's suggest list and details are separate widgets).
fn overflowing(
    view: gpui::AnyView,
    room: Option<crate::widgets::OverflowRoomCell>,
) -> gpui::AnyElement {
    // Under the view, so it blocks only what's under the widget. Read once
    // the view has rendered and asked for its parts.
    let blocker = gpui::canvas(
        move |bounds, window, _| {
            let asked = room
                .and_then(|room| room.anchor())
                .and_then(|asked| Some((asked.anchor_box, asked.beside?)));
            let (part, beside) = match asked {
                Some((anchor_box, beside)) => (anchor_box, Some(beside)),
                None => (Bounds::new(point(px(0.), px(0.)), bounds.size), None),
            };
            std::iter::once(part)
                .chain(beside)
                .map(|part| {
                    let part = Bounds::new(bounds.origin + part.origin, part.size);
                    window.insert_hitbox(part, HitboxBehavior::BlockMouse)
                })
                .collect::<Vec<_>>()
        },
        |_, hitboxes, window, _| {
            for hitbox in &hitboxes {
                window.set_cursor_style(MouseCursor::Arrow, hitbox);
            }
        },
    )
    .absolute()
    .size_full();
    gpui::div()
        .relative()
        .child(blocker)
        .child(view)
        .into_any_element()
}

/// Lays out a content widget's view at its min-content size, again at
/// `max_width` when that's wider (Monaco's `maxWidth` on the widget's
/// node). With `overflow`, its room, it wraps it as an overflowing widget.
/// A `fixed` size (Monaco `beforeRender`'s) is used instead of measuring.
fn layout_capped(
    view: &gpui::AnyView,
    overflow: Option<&crate::widgets::OverflowRoomCell>,
    max_width: Pixels,
    fixed: Option<gpui::Size<Pixels>>,
    window: &mut Window,
    cx: &mut App,
) -> (gpui::AnyElement, gpui::Size<Pixels>) {
    let element = |view: &gpui::AnyView| match overflow {
        Some(room) => overflowing(view.clone(), Some(room.clone())),
        None => view.clone().into_any_element(),
    };
    if let Some(fixed) = fixed {
        let mut element = element(view);
        element.layout_as_root(
            size(
                AvailableSpace::Definite(fixed.width),
                AvailableSpace::Definite(fixed.height),
            ),
            window,
            cx,
        );
        return (element, fixed);
    }
    let mut measured_element = element(view);
    let measured = measured_element.layout_as_root(
        size(AvailableSpace::MinContent, AvailableSpace::MinContent),
        window,
        cx,
    );
    if measured.width <= max_width.max(px(0.)) {
        return (measured_element, measured);
    }
    let mut capped = element(view);
    let measured = capped.layout_as_root(
        size(
            AvailableSpace::Definite(max_width.max(px(0.))),
            AvailableSpace::MinContent,
        ),
        window,
        cx,
    );
    (capped, measured)
}

/// An overlay widget laid out, waiting to be placed with the others.
struct PendingOverlay {
    view: Option<gpui::EntityId>,
    element: gpui::AnyElement,
    measured: gpui::Size<Pixels>,
    position: OverlayPosition,
    stack_ordinal: Option<i32>,
    overflow: Option<usize>,
    beside_gutter: Option<gpui::Point<Pixels>>,
}

/// The visible parts of the embedded views, for the editor's hit testing,
/// bottom-most first.
#[derive(Default)]
struct WidgetHits {
    bounds: Vec<Bounds<Pixels>>,
    kinds: Vec<crate::mouse_target::EmbeddedKind>,
    views: Vec<gpui::EntityId>,
    captures_wheel: Vec<bool>,
    /// The overflowing widgets, their layers and views; above the rest.
    overflowing: Vec<(
        Bounds<Pixels>,
        crate::mouse_target::EmbeddedKind,
        usize,
        gpui::EntityId,
    )>,
    /// The view of the widget being pushed.
    view: Option<gpui::EntityId>,
}

impl WidgetHits {
    fn push(
        &mut self,
        visible: Bounds<Pixels>,
        kind: crate::mouse_target::EmbeddedKind,
        captures_wheel: bool,
    ) {
        if visible.is_empty() {
            return;
        }
        self.bounds.push(visible);
        self.kinds.push(kind);
        self.views
            .push(self.view.unwrap_or(gpui::EntityId::from(0u64)));
        self.captures_wheel.push(captures_wheel);
    }

    /// An overflowing content or overlay widget, painted at `layer`.
    fn push_overflowing(
        &mut self,
        visible: Bounds<Pixels>,
        kind: crate::mouse_target::EmbeddedKind,
        layer: usize,
    ) {
        if !visible.is_empty() {
            let view = self.view.unwrap_or(gpui::EntityId::from(0u64));
            self.overflowing.push((visible, kind, layer, view));
        }
    }

    /// Puts the overflowing widgets last, in paint order; returns their
    /// bounds.
    fn finish(&mut self) -> Vec<Bounds<Pixels>> {
        self.overflowing.sort_by_key(|(_, _, layer, _)| *layer);
        for (bounds, kind, _, view) in &self.overflowing {
            self.bounds.push(*bounds);
            self.kinds.push(*kind);
            self.views.push(*view);
            self.captures_wheel.push(true);
        }
        self.overflowing
            .iter()
            .map(|(bounds, _, _, _)| *bounds)
            .collect()
    }
}

#[cfg(test)]
mod fold_control_tests {
    use gpui::TestAppContext;

    use crate::CodeEditor;
    use crate::options::ShowFoldingControls;

    /// Monaco's `linesDecorationsTooltip` on the folding controls.
    #[gpui::test]
    fn folding_controls_have_tooltips(cx: &mut TestAppContext) {
        cx.update(crate::init);
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let mut editor = CodeEditor::with_text("a {\n    b\n    c\n}\n", window, cx);
            let mut options = editor.options().clone();
            options.show_folding_controls = ShowFoldingControls::Always;
            editor.update_options(options, cx);
            editor
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let control = editor.read_with(cx, |e, _| e.fold_controls_for_tests()[0].1);
        cx.simulate_mouse_move(control.center(), None, gpui::Modifiers::none());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.simulate_mouse_move(
            control.center() + gpui::point(gpui::px(1.), gpui::px(0.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(crate::tooltip::RENDERED.with(|r| {
            r.borrow()
                .iter()
                .any(|text| text == "Click to collapse the range.")
        }));
    }

    /// Monaco's `linesDecorationsTooltip` on a decoration's
    /// `linesDecorationsClassName`.
    #[gpui::test]
    fn line_decorations_have_tooltips(cx: &mut TestAppContext) {
        assert!(line_decoration_tooltip_at(gpui::px(0.), cx));
    }

    /// Monaco's `.cldr` element is `decorationsWidth` wide, so its title
    /// shows over the folding column too.
    #[gpui::test]
    fn line_decoration_tooltips_cover_the_folding_column(cx: &mut TestAppContext) {
        // The bar is 2px into the 10px line decorations area, which the
        // 16px folding column follows.
        assert!(line_decoration_tooltip_at(gpui::px(14.), cx));
    }

    /// Whether hovering `dx` right of the center of a decoration's gutter
    /// bar shows its tooltip.
    fn line_decoration_tooltip_at(dx: gpui::Pixels, cx: &mut TestAppContext) -> bool {
        cx.update(crate::init);
        let (editor, cx) =
            cx.add_window_view(|window, cx| CodeEditor::with_text("a\nb\nc\n", window, cx));
        editor.update(cx, |editor, cx| {
            editor.delta_decorations(
                &[],
                vec![(
                    text::PointUtf16::new(1, 0)..text::PointUtf16::new(1, 1),
                    crate::DecorationOptions {
                        gutter_bar: Some(gpui::red()),
                        lines_decorations_tooltip: Some("Changed line".into()),
                        ..Default::default()
                    },
                )],
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let bar = editor.read_with(cx, |e, _| e.layout.as_ref().unwrap().gutter_bars[0].0);
        let at = bar.center() + gpui::point(dx, gpui::px(0.));
        cx.simulate_mouse_move(at, None, gpui::Modifiers::none());
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        cx.simulate_mouse_move(
            at + gpui::point(gpui::px(0.), gpui::px(1.)),
            None,
            gpui::Modifiers::none(),
        );
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        crate::tooltip::RENDERED.with(|r| r.borrow().iter().any(|t| t == "Changed line"))
    }
}

#[cfg(test)]
mod block_decoration_tests {
    //! Monaco `BlockDecorations.render`: where a block decoration's box
    //! goes, with `blockIsAfterEnd` and `blockDoesNotCollapse`.

    use gpui::px;

    use super::{ZoneLayout, block_extent};
    use crate::decorations::BlockDecoration;

    /// 10px lines, a 5px zone above view line 2 and a 7px one below it.
    fn zones() -> ZoneLayout {
        ZoneLayout::new(vec![(1, px(5.)), (2, px(7.))])
    }

    #[test]
    fn blocks_span_the_zones_around_their_lines() {
        let block = BlockDecoration::default();
        // Rows 2..=2: from above its zone to below its own.
        assert_eq!(
            block_extent(&block, 2..3, false, &zones(), px(10.)),
            (px(20.), px(42.))
        );
        // The first line has nothing above.
        assert_eq!(
            block_extent(&block, 0..1, false, &zones(), px(10.)),
            (px(0.), px(10.))
        );
    }

    #[test]
    fn an_empty_range_collapses_unless_told_not_to() {
        let block = BlockDecoration::default();
        // Only the zone above line 2.
        assert_eq!(
            block_extent(&block, 2..3, true, &zones(), px(10.)),
            (px(20.), px(25.))
        );
        let block = BlockDecoration {
            does_not_collapse: true,
            ..Default::default()
        };
        assert_eq!(
            block_extent(&block, 2..3, true, &zones(), px(10.)),
            (px(20.), px(42.))
        );
    }

    #[test]
    fn after_end_covers_the_zones_below() {
        let block = BlockDecoration {
            is_after_end: true,
            ..Default::default()
        };
        assert_eq!(
            block_extent(&block, 2..3, true, &zones(), px(10.)),
            (px(35.), px(42.))
        );
    }
}

#[cfg(test)]
mod decoration_option_tests {
    //! Monaco's `showIfCollapsed`, injected text `tokens` and the
    //! decoration fonts, as the line layout reads them.

    use std::sync::Arc;

    use gpui::{FontStyle, FontWeight};
    use text::PointUtf16;

    use super::*;
    use crate::decorations::{Decoration, DecorationId, DecorationOptions};

    fn decoration(id: u64, range: Range<usize>, options: DecorationOptions) -> Decoration {
        Decoration {
            id: DecorationId(id),
            range,
            options: Arc::new(options),
            owner: None,
        }
    }

    fn points(decorations: &[Decoration]) -> Vec<(PointUtf16, PointUtf16, &Decoration)> {
        decorations
            .iter()
            .map(|d| {
                (
                    PointUtf16::new(0, d.range.start as u32),
                    PointUtf16::new(0, d.range.end as u32),
                    d,
                )
            })
            .collect()
    }

    fn text(content: &str) -> Option<InjectedText> {
        Some(InjectedText {
            content: content.to_string().into(),
            ..Default::default()
        })
    }

    /// Monaco `getInjectedTextInInterval`: an empty range's injected text
    /// shows only with `showIfCollapsed`; a non-empty range's always does.
    #[test]
    fn injected_text_on_empty_ranges_needs_show_if_collapsed() {
        let decorations = [
            decoration(
                1,
                2..2,
                DecorationOptions {
                    before: text("hidden"),
                    ..Default::default()
                },
            ),
            decoration(
                2,
                3..3,
                DecorationOptions {
                    after: text("shown"),
                    show_if_collapsed: true,
                    ..Default::default()
                },
            ),
            decoration(
                3,
                4..6,
                DecorationOptions {
                    before: text("ranged"),
                    ..Default::default()
                },
            ),
        ];
        let injections = row_injections(0, &points(&decorations));
        let contents: Vec<(u32, &str)> = injections
            .iter()
            .map(|(column, _, text, _)| (*column, text.content.as_ref()))
            .collect();
        assert_eq!(contents, [(3, "shown"), (4, "ranged")]);
    }

    /// Monaco's `fontFamily`, `fontWeight` and `fontStyle` become font
    /// spans over the decorated text.
    #[test]
    fn decoration_fonts() {
        let decorations = [decoration(
            1,
            1..4,
            DecorationOptions {
                font_family: Some("Courier".into()),
                font_weight: Some(FontWeight::BOLD),
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            },
        )];
        let theme = Theme::vs_dark();
        let (_, _, fonts) = decoration_styles_and_injections(
            0,
            0..8,
            &[],
            &points(&decorations),
            &EditorOptions::default(),
            &theme.colors,
        );
        assert_eq!(
            fonts,
            [(
                1..4,
                DecorationFont {
                    family: Some("Courier".into()),
                    size: None,
                    weight: Some(FontWeight::BOLD),
                    style: Some(FontStyle::Italic),
                }
            )]
        );
    }

    /// Monaco `_renderNormalDecoration`: with `showIfCollapsed`, an empty or
    /// narrow range is a typical character wide, centered.
    #[test]
    fn collapsed_ranges_widen() {
        use gpui::px;
        assert_eq!(
            widen_collapsed(px(20.), px(20.), px(8.)),
            (px(16.), px(24.))
        );
        assert_eq!(
            widen_collapsed(px(20.), px(22.), px(8.)),
            (px(17.), px(25.))
        );
        // Wide enough already.
        assert_eq!(
            widen_collapsed(px(20.), px(30.), px(8.)),
            (px(20.), px(30.))
        );
        // Not past the line's start.
        assert_eq!(widen_collapsed(px(0.), px(0.), px(8.)), (px(0.), px(8.)));
    }

    /// Monaco's injected text `tokens`: each part of the text in its
    /// token's style, the rest in the text's.
    #[test]
    fn injected_text_tokens() {
        let red = TokenStyle {
            foreground: Some(gpui::red()),
            ..Default::default()
        };
        let bold = TokenStyle {
            bold: true,
            ..Default::default()
        };
        let text = InjectedText {
            content: "let x".into(),
            style: bold,
            tokens: Some(Arc::from([(0..3, red)])),
            ..Default::default()
        };
        assert_eq!(injected_text_style(&text, 0..3), red);
        assert_eq!(injected_text_style(&text, 1..2), red);
        assert_eq!(injected_text_style(&text, 3..5), bold);
    }
}

#[cfg(test)]
mod marker_mark_tests {
    //! Monaco `squiggly-hint`'s dots and the high contrast `squiggly-*`
    //! borders (`codeEditorWidget.ts`'s theming participant, `editor.css`).

    use super::*;
    use crate::MarkerSeverity as S;

    fn marks(
        severity: S,
        untagged: bool,
        width: f32,
        colors: &EditorColors,
    ) -> Vec<(Bounds<Pixels>, Hsla, Pixels)> {
        marker_marks_for(
            severity,
            untagged,
            (px(10.), px(10. + width)),
            px(20.),
            colors,
        )
    }

    #[test]
    fn hints_draw_three_dots() {
        let colors = EditorColors::vs_dark();
        let dots = marks(S::Hint, true, 16., &colors);
        let color = colors.editor_hint_foreground.unwrap();
        assert_eq!(
            dots,
            [10., 14., 18.]
                .map(|x| (
                    Bounds::new(point(px(x), px(17.)), size(px(2.), px(2.))),
                    color,
                    px(1.)
                ))
                .to_vec()
        );
        // Clipped to the range, as CSS clips the background.
        assert_eq!(marks(S::Hint, true, 7., &colors).len(), 2);
        // A tagged hint has no dots (unnecessary or deprecated instead).
        assert!(marks(S::Hint, false, 16., &colors).is_empty());
        // Squiggles have no marks outside high contrast.
        assert!(marks(S::Error, true, 16., &colors).is_empty());
    }

    #[test]
    fn high_contrast_draws_double_and_dotted_borders() {
        let colors = EditorColors::hc_black();
        let error = marks(S::Error, true, 16., &colors);
        let border = colors.editor_error_border.unwrap();
        let line = |top: f32| {
            (
                Bounds::new(point(px(10.), px(top)), size(px(16.), px(1.))),
                border,
                px(0.),
            )
        };
        assert_eq!(error, vec![line(16.), line(19.)]);
        assert_eq!(marks(S::Warning, true, 16., &colors).len(), 2);
        assert_eq!(marks(S::Info, true, 16., &colors).len(), 2);
        // No hint foreground in high contrast: a dotted border, 2px dots
        // 2px apart.
        let hint = marks(S::Hint, true, 16., &colors);
        assert_eq!(hint.len(), 4);
        assert!(
            hint.iter()
                .all(|(b, c, _)| b.top() == px(18.) && Some(*c) == colors.editor_hint_border)
        );
    }
}

#[cfg(test)]
mod decoration_overlay_tests {
    //! Monaco's `DecorationsOverlay` (`decorations.ts`): the pieces each
    //! decoration paints on a line, and their order.

    use gpui::{AppContext as _, Entity, Hsla, TestAppContext, VisualTestContext, px};

    use super::*;
    use crate::decorations::DecorationOptions;
    use crate::{CodeEditor, TextModel};

    fn options(f: impl FnOnce(&mut DecorationOptions)) -> DecorationOptions {
        let mut options = DecorationOptions::default();
        f(&mut options);
        options
    }

    /// `_renderNormalDecoration` without the line layout: the line break's
    /// half character, `showIfCollapsed`, `shouldFillLineOnLineBreak` and
    /// the minimum width.
    #[test]
    fn normal_decoration_ranges() {
        let half = px(8.);
        let end = px(500.);
        let range = |x, options: &DecorationOptions, continues, ends_row| {
            normal_decoration_range(x, options, continues, ends_row, end, half)
        };
        // An empty piece stays empty: Monaco's 0px element.
        let plain = DecorationOptions::default();
        assert_eq!(
            range((px(10.), px(10.)), &plain, true, true),
            (px(10.), px(10.))
        );
        // `includeNewLines`: on a model line's last view line only, and not
        // on the range's last line.
        let find = options(|o| o.include_new_lines = true);
        assert_eq!(
            range((px(10.), px(40.)), &find, true, true),
            (px(10.), px(48.))
        );
        assert_eq!(
            range((px(10.), px(40.)), &find, true, false),
            (px(10.), px(40.))
        );
        assert_eq!(
            range((px(10.), px(40.)), &find, false, true),
            (px(10.), px(40.))
        );
        // An empty line inside a match: half a character, then not widened
        // again.
        let find = options(|o| {
            o.include_new_lines = true;
            o.show_if_collapsed = true;
        });
        assert_eq!(range((px(0.), px(0.)), &find, true, true), (px(0.), px(8.)));
        // An empty match is widened around its center.
        assert_eq!(
            range((px(20.), px(20.)), &find, false, true),
            (px(16.), px(24.))
        );
        let fill = options(|o| o.should_fill_line_on_line_break = true);
        assert_eq!(range((px(10.), px(40.)), &fill, true, true), (px(10.), end));
        assert_eq!(
            range((px(10.), px(40.)), &fill, false, true),
            (px(10.), px(40.))
        );
        // CSS `min-width`.
        let snippet = options(|o| o.min_width = px(2.));
        assert_eq!(
            range((px(10.), px(10.)), &snippet, false, true),
            (px(10.), px(12.))
        );
        assert_eq!(
            range((px(10.), px(30.)), &snippet, false, true),
            (px(10.), px(30.))
        );
    }

    fn setup<'a>(
        text: &str,
        cx: &'a mut TestAppContext,
    ) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
        cx.update(crate::init);
        let text = text.to_string();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let model = cx.new(|_| TextModel::new(&text));
            CodeEditor::new(model, window, cx)
        });
        draw(cx);
        (editor, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(300));
        }
        cx.run_until_parked();
    }

    fn decorate(
        editor: &Entity<CodeEditor>,
        decorations: Vec<(Range<usize>, DecorationOptions)>,
        cx: &mut VisualTestContext,
    ) {
        editor.update(cx, |e, cx| {
            e.model().update(cx, |model, cx| {
                model.delta_decorations(None, &[], decorations, cx)
            });
        });
        draw(cx);
    }

    /// The last frame's quads, in paint order.
    fn painted() -> Vec<DecorationQuad> {
        DECORATION_QUADS.with(|quads| quads.borrow().clone())
    }

    /// The painted quads with `background`, in paint order, as x ranges
    /// from the text's origin.
    fn quads(
        editor: &Entity<CodeEditor>,
        background: Hsla,
        cx: &mut VisualTestContext,
    ) -> Vec<(Pixels, Pixels)> {
        draw(cx);
        let origin = editor.read_with(cx, |e, _| e.layout.as_ref().unwrap().text_origin_x());
        painted()
            .iter()
            .filter(|(_, b, _)| *b == Some(background))
            .map(|(bounds, _, _)| {
                (
                    round(bounds.left() - origin),
                    round(bounds.right() - origin),
                )
            })
            .collect()
    }

    /// To a hundredth of a pixel.
    fn round(x: Pixels) -> Pixels {
        (x * 100.).round() / 100.
    }

    /// The painted backgrounds among `colors`, in paint order.
    fn order(colors: &[Hsla], cx: &mut VisualTestContext) -> Vec<Hsla> {
        draw(cx);
        painted()
            .iter()
            .filter_map(|(_, background, _)| *background)
            .filter(|b| colors.contains(b))
            .collect()
    }

    fn em_width(editor: &Entity<CodeEditor>, cx: &mut VisualTestContext) -> Pixels {
        round(editor.read_with(cx, |e, _| e.layout.as_ref().unwrap().metrics.em_width))
    }

    fn x(editor: &Entity<CodeEditor>, row: u32, column: u32, cx: &mut VisualTestContext) -> Pixels {
        editor.read_with(cx, |e, _| {
            let layout = e.layout.as_ref().unwrap();
            let line = layout.lines.iter().find(|line| line.row == row).unwrap();
            round(line.x_for_column(column))
        })
    }

    /// Monaco paints a 0px element for an empty piece: an empty decoration,
    /// an empty line inside a range or a range's end at column 1. Only a
    /// `min-width` (the snippet placeholder's) or an outline shows.
    #[gpui::test]
    fn empty_pieces_draw_nothing(cx: &mut TestAppContext) {
        let (editor, cx) = setup("abc\n\ndef\n", cx);
        let red = gpui::red();
        let green = gpui::green();
        let blue = gpui::blue();
        decorate(
            &editor,
            vec![
                (1..1, options(|o| o.background = Some(red))),
                // "abc\n\n": rows 0 and 1, and the end at row 2 column 0.
                (0..5, options(|o| o.background = Some(green))),
                (
                    6..6,
                    options(|o| {
                        o.background = Some(blue);
                        o.min_width = px(2.);
                    }),
                ),
                (2..2, options(|o| o.outline = Some((red, px(1.))))),
            ],
            cx,
        );
        assert_eq!(quads(&editor, red, cx), []);
        let abc = x(&editor, 0, 3, cx);
        assert_eq!(quads(&editor, green, cx), [(px(0.), abc)]);
        let blue_x = x(&editor, 2, 1, cx);
        assert_eq!(quads(&editor, blue, cx), [(blue_x, blue_x + px(2.))]);
        // The final tab stop's outline: around a 0px box.
        let outlines: Vec<Pixels> = painted()
            .iter()
            .filter(|(_, _, border)| *border == Some((red, px(1.), BorderStyle::Solid)))
            .map(|(bounds, _, _)| round(bounds.size.width))
            .collect();
        assert_eq!(outlines, [px(2.)]);
    }

    /// Monaco `prepareRender`: whole-line decorations first, then the
    /// others, each in z-index order.
    #[gpui::test]
    fn whole_line_decorations_paint_first(cx: &mut TestAppContext) {
        let (editor, cx) = setup("abc\ndef\n", cx);
        let red = gpui::red();
        let green = gpui::green();
        let blue = gpui::blue();
        decorate(
            &editor,
            vec![
                (1..2, options(|o| o.background = Some(red))),
                (
                    0..1,
                    options(|o| {
                        o.background = Some(green);
                        o.is_whole_line = true;
                        o.z_index = 20;
                    }),
                ),
                (
                    2..3,
                    options(|o| {
                        o.background = Some(blue);
                        o.z_index = -5;
                    }),
                ),
            ],
            cx,
        );
        assert_eq!(order(&[red, green, blue], cx), [green, blue, red]);
    }

    /// Monaco's `folded-background` is a whole-line decoration (z-index 0)
    /// in the decorations overlay: over the selections and guides, under
    /// the other decorations and the whole-line ones above z-index 0.
    #[gpui::test]
    fn fold_background_is_a_whole_line_decoration(cx: &mut TestAppContext) {
        let (editor, cx) = setup("a {\n    b\n}\nc\n", cx);
        draw(cx);
        editor.update(cx, |e, cx| e.fold(cx));
        let fold = editor.read_with(cx, |e, _| e.theme().colors.fold_background);
        let red = gpui::red();
        let green = gpui::green();
        let blue = gpui::blue();
        decorate(
            &editor,
            vec![
                (0..1, options(|o| o.background = Some(red))),
                (
                    0..1,
                    options(|o| {
                        o.background = Some(green);
                        o.is_whole_line = true;
                        o.z_index = 1;
                    }),
                ),
                (
                    0..1,
                    options(|o| {
                        o.background = Some(blue);
                        o.is_whole_line = true;
                    }),
                ),
            ],
            cx,
        );
        assert_eq!(
            order(&[red, green, blue, fold], cx),
            [blue, fold, green, red]
        );
    }

    /// Monaco `findDecorations.ts`: find matches have `showIfCollapsed`, so
    /// an empty regex match is a character wide and a match ending at
    /// column 1 stops at the line before; `findMatch` adds the line breaks.
    #[gpui::test]
    fn find_matches_show_if_collapsed(cx: &mut TestAppContext) {
        let (editor, cx) = setup("ab;\ncd\n\nef", cx);
        let find = |query: &str, cx: &mut VisualTestContext| {
            editor.update(cx, |e, cx| {
                let mut options = e.find_options().clone();
                options.query = query.into();
                options.is_regex = true;
                e.change_find_options(options, false, cx);
                e.start_find_model_for_tests(cx);
            });
        };
        let (current, other) = editor.read_with(cx, |e, _| {
            let colors = &e.theme().colors;
            (
                colors.find_match_background,
                colors.find_match_highlight_background,
            )
        });
        let em = em_width(&editor, cx);
        let all = |cx: &mut VisualTestContext| {
            let mut all = quads(&editor, current, cx);
            all.extend(quads(&editor, other, cx));
            all
        };

        // An empty match on the empty line: a character wide.
        find("^$", cx);
        assert_eq!(all(cx), [(px(0.), em)]);

        // `;\n`: to the end of the line, nothing on the next.
        find(";\\n", cx);
        let semicolon = x(&editor, 0, 2, cx);
        let line_end = x(&editor, 0, 3, cx);
        assert_eq!(all(cx), [(semicolon, line_end)]);

        // `d\n\ne`: each line break half a character wide, the empty
        // line's included.
        find("d\\n\\ne", cx);
        let d = x(&editor, 1, 1, cx);
        let d_end = x(&editor, 1, 2, cx);
        let e_end = x(&editor, 3, 1, cx);
        assert_eq!(
            all(cx),
            [(d, round(d_end + em)), (px(0.), em), (px(0.), e_end)]
        );
    }

    /// Monaco `unicodeHighlighter.ts`: `showIfCollapsed`, so a zero-width
    /// space is a character wide.
    #[gpui::test]
    fn unicode_highlights_show_if_collapsed(cx: &mut TestAppContext) {
        let (editor, cx) = setup("a\u{200b}b\n", cx);
        draw(cx);
        let border = editor.read_with(cx, |e, _| e.theme().colors.unicode_highlight_border);
        let em = em_width(&editor, cx);
        let boxes: Vec<Pixels> = painted()
            .iter()
            .filter(|(_, _, b)| *b == Some((border, px(1.), BorderStyle::Solid)))
            .map(|(bounds, _, _)| round(bounds.size.width))
            .collect();
        assert_eq!(boxes, [em]);
    }

    /// The view lines (indices into the layout's lines) the painted quads
    /// with `background` are on, in paint order.
    fn view_lines(
        editor: &Entity<CodeEditor>,
        background: Hsla,
        cx: &mut VisualTestContext,
    ) -> Vec<usize> {
        draw(cx);
        let tops: Vec<Pixels> = editor.read_with(cx, |e, _| {
            let layout = e.layout.as_ref().unwrap();
            layout
                .lines
                .iter()
                .map(|line| layout.line_top(line.view_line))
                .collect()
        });
        painted()
            .iter()
            .filter(|(_, b, _)| *b == Some(background))
            .map(|(bounds, _, _)| tops.iter().position(|t| *t == bounds.top()).unwrap())
            .collect()
    }

    /// Monaco `convertModelRangeToViewRange`: a range starting at a wrap
    /// point has no piece on the view line before, one ending there none on
    /// the view line after, and an empty one there is on the later line.
    #[gpui::test]
    fn wrap_point_pieces(cx: &mut TestAppContext) {
        let (editor, cx) = setup("aaaa bbbb cccc", cx);
        editor.update(cx, |e, cx| {
            let mut options = e.options().clone();
            options.word_wrap = crate::options::WordWrap::WordWrapColumn;
            options.word_wrap_column = 5;
            e.update_options(options, cx);
        });
        draw(cx);
        let wrap = editor.read_with(cx, |e, _| e.layout.as_ref().unwrap().lines[1].columns.start);
        assert!(wrap > 0);
        let wrap_offset = wrap as usize;
        let (red, green, blue) = (gpui::red(), gpui::green(), gpui::blue());
        let collapsed = |color: Hsla| {
            options(|o| {
                o.background = Some(color);
                o.show_if_collapsed = true;
            })
        };
        decorate(
            &editor,
            vec![
                (wrap_offset..wrap_offset + 4, collapsed(red)),
                (0..wrap_offset, collapsed(green)),
                (wrap_offset..wrap_offset, collapsed(blue)),
            ],
            cx,
        );
        assert_eq!(view_lines(&editor, red, cx), [1]);
        assert_eq!(view_lines(&editor, green, cx), [0]);
        assert_eq!(view_lines(&editor, blue, cx), [1]);
        // The empty one is a character wide at the later line's start.
        let em = em_width(&editor, cx);
        let blue_box = quads(&editor, blue, cx);
        assert_eq!(blue_box.len(), 1);
        assert_eq!(blue_box[0].1 - blue_box[0].0, em);
    }

    /// Monaco `_renderNormalDecorations`: touching or overlapping
    /// decorations that paint the same merge into one box.
    #[gpui::test]
    fn touching_decorations_merge(cx: &mut TestAppContext) {
        let (editor, cx) = setup("foo(), bar\n", cx);
        let (red, green, blue) = (gpui::red(), gpui::green(), gpui::blue());
        let boxed = |color: Hsla| {
            options(|o| {
                o.background = Some(color);
                o.border = Some(gpui::white());
            })
        };
        decorate(
            &editor,
            vec![
                // `()`: touching, one box.
                (3..4, boxed(red)),
                (4..5, boxed(red)),
                // `ba` and `ar`: overlapping, one box.
                (7..9, boxed(green)),
                (8..10, boxed(green)),
                // `f` and `o`: not touching, two boxes.
                (0..1, boxed(blue)),
                (2..3, boxed(blue)),
                // Touching but painting differently: its own box.
                (5..6, boxed(gpui::black())),
            ],
            cx,
        );
        assert_eq!(
            quads(&editor, red, cx),
            [(x(&editor, 0, 3, cx), x(&editor, 0, 5, cx))]
        );
        assert_eq!(
            quads(&editor, green, cx),
            [(x(&editor, 0, 7, cx), x(&editor, 0, 10, cx))]
        );
        assert_eq!(quads(&editor, blue, cx).len(), 2);
        assert_eq!(quads(&editor, gpui::black(), cx).len(), 1);
    }

    /// Monaco's bracket match: the cursor between `()` boxes both brackets
    /// with one `editorBracketMatch.border` box.
    #[gpui::test]
    fn bracket_match_pair_is_one_box(cx: &mut TestAppContext) {
        use gpui::Focusable as _;
        let (editor, cx) = setup("foo()\n", cx);
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        editor.update(cx, |e, cx| {
            e.set_selections(&[Selection::collapsed(PointUtf16::new(0, 4))], cx)
        });
        let background = editor.read_with(cx, |e, _| e.theme().colors.bracket_match_background);
        assert_eq!(
            quads(&editor, background, cx),
            [(x(&editor, 0, 3, cx), x(&editor, 0, 5, cx))]
        );
    }

    /// Monaco `highlightDecorations.css`: selection highlights are full
    /// strength with a border only in a focused editor, else half as opaque
    /// with no border; they stay while unfocused.
    #[gpui::test]
    fn selection_highlights_fade_when_unfocused(cx: &mut TestAppContext) {
        use gpui::Focusable as _;
        let (editor, cx) = setup("foo bar foo\n", cx);
        let mut theme = editor.read_with(cx, |e, _| (**e.theme()).clone());
        let border = gpui::red();
        theme.colors.selection_highlight_border = Some(border);
        editor.update(cx, |e, cx| e.set_theme(std::sync::Arc::new(theme), cx));
        cx.update(|window, cx| window.focus(&editor.focus_handle(cx), cx));
        editor.update(cx, |e, cx| {
            e.set_selections(
                &[Selection {
                    anchor: PointUtf16::new(0, 0),
                    head: PointUtf16::new(0, 3),
                }],
                cx,
            )
        });
        let full = editor.read_with(cx, |e, _| e.theme().colors.selection_highlight_background);
        let second = (x(&editor, 0, 8, cx), x(&editor, 0, 11, cx));
        assert!(quads(&editor, full, cx).contains(&second));
        assert!(
            painted()
                .iter()
                .any(|(_, background, b)| *background == Some(full)
                    && b.is_some_and(|(color, _, _)| color == border))
        );

        cx.update(|window, cx| window.blur(cx));
        assert!(quads(&editor, full, cx).is_empty());
        let faded = full.opacity(0.5);
        assert!(quads(&editor, faded, cx).contains(&second));
        assert!(
            painted()
                .iter()
                .filter(|(_, background, _)| *background == Some(faded))
                .all(|(_, _, border)| border.is_none())
        );
    }

    /// Monaco's high contrast find decorations: the current match has a
    /// 2px border (`.currentFindMatch`), the others a dotted one (dashed
    /// here).
    #[gpui::test]
    fn high_contrast_find_borders(cx: &mut TestAppContext) {
        let (editor, cx) = setup("ab ab ab\n", cx);
        editor.update(cx, |e, cx| {
            e.set_theme(std::sync::Arc::new(Theme::hc_black()), cx);
            let mut options = e.find_options().clone();
            options.query = "ab".into();
            e.change_find_options(options, false, cx);
            e.start_find_model_for_tests(cx);
            e.find_next(cx);
        });
        let (current, other, backgrounds) = editor.read_with(cx, |e, _| {
            let colors = &e.theme().colors;
            (
                colors.find_match_border.unwrap(),
                colors.find_match_highlight_border.unwrap(),
                [
                    Some(colors.find_match_background),
                    Some(colors.find_match_highlight_background),
                ],
            )
        });
        draw(cx);
        let borders: Vec<(Hsla, Pixels, BorderStyle)> = painted()
            .iter()
            .filter(|(_, background, _)| backgrounds.contains(background))
            .filter_map(|(_, _, border)| *border)
            .collect();
        let count = |border| borders.iter().filter(|b| **b == border).count();
        assert_eq!(
            count((other, px(1.), BorderStyle::Dashed)),
            2,
            "{borders:?}"
        );
        assert_eq!(
            count((current, px(2.), BorderStyle::Solid)),
            1,
            "{borders:?}"
        );
    }
}

#[cfg(test)]
mod view_line_text_tests {
    use super::{Substitute, grapheme_containing, substitute};

    /// Monaco `_renderLine`: a NUL is `&#00;` (U+FFFD) without
    /// `renderControlCharacters`, and its control picture with it.
    #[test]
    fn nul_shows_as_the_replacement_character() {
        assert_eq!(substitute('\0', false), Some(Substitute::Replacement));
        assert_eq!(
            substitute('\0', true),
            Some(Substitute::Picture('\u{2400}'))
        );
        assert_eq!(substitute('\u{7}', false), None);
    }

    /// Monaco `strings.getCharContainingOffset`, in UTF-8 bytes.
    #[test]
    fn graphemes_containing_an_offset() {
        // Decomposed `é`: from either code point, the whole grapheme.
        let text = "e\u{301}x";
        assert_eq!(grapheme_containing(text, 0), Some(0..3));
        assert_eq!(grapheme_containing(text, 1), Some(0..3));
        assert_eq!(grapheme_containing(text, 3), Some(3..4));
        assert_eq!(grapheme_containing(text, 4), None);
        // A ZWJ family and a flag are one grapheme each.
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        assert_eq!(grapheme_containing(family, 0), Some(0..family.len()));
        let flags = "\u{1f1e9}\u{1f1ea}\u{1f1eb}\u{1f1f7}";
        assert_eq!(grapheme_containing(flags, 0), Some(0..8));
        assert_eq!(grapheme_containing(flags, 8), Some(8..16));
    }
}

#[cfg(test)]
mod glyph_font_tests {
    use gpui::{font, px};

    use super::glyph_font;
    use crate::codicons::codicon_font;

    /// Monaco's glyph margin codicons are 16px (`codicon.css`), whatever
    /// the editor's font size; other glyph text follows the editor font.
    #[test]
    fn codicon_glyphs_are_16px() {
        let editor_font = font("Menlo");
        for size in [px(12.), px(14.), px(20.)] {
            let (codicon, codicon_size) = glyph_font(Some(codicon_font()), &editor_font, size);
            assert_eq!((codicon, codicon_size), (codicon_font(), px(16.)));
            let (text, text_size) = glyph_font(None, &editor_font, size);
            assert_eq!((text, text_size), (editor_font.clone(), size));
        }
    }
}

#[cfg(test)]
mod gutter_font_tests {
    use gpui::{Font, FontFeatures, font, px};

    use super::{FontMeasurements, TextMetrics, guide_left, tabular_figures};

    /// Monaco `.line-numbers { font-variant-numeric: tabular-nums }`: the
    /// line numbers' font adds `tnum`, keeping the editor's features.
    #[test]
    fn line_numbers_use_tabular_figures() {
        let base = Font {
            features: FontFeatures(std::sync::Arc::new(vec![
                ("liga".into(), 0),
                ("tnum".into(), 0),
            ])),
            ..font("Helvetica")
        };
        let numbers = tabular_figures(&base);
        assert_eq!(
            *numbers.features.0,
            vec![("liga".to_string(), 0), ("tnum".to_string(), 1)]
        );
        assert_eq!(numbers.family, base.family);
    }

    /// Monaco `IndentGuidesOverlay`: guides are `spaceWidth` apart, not
    /// `typicalHalfwidthCharacterWidth` (they differ in proportional fonts).
    #[test]
    fn guides_are_placed_by_the_space_width() {
        let metrics = TextMetrics {
            font: font("Helvetica"),
            number_font: font("Helvetica"),
            font_size: px(14.),
            line_height: px(19.),
            em_width: px(8.),
            space_width: px(4.),
            max_digit_width: px(8.),
            measurements: std::sync::Arc::new(FontMeasurements {
                font: font("Helvetica"),
                font_size: px(14.),
                ligatures_off: true,
                letter_spacing: px(0.),
                typical_halfwidth_character_width: px(8.),
                typical_fullwidth_character_width: px(14.),
                space_width: px(4.),
                middot_width: px(4.),
                wsmiddot_width: px(4.),
                max_digit_width: px(8.),
                is_monospace: false,
                can_use_halfwidth_rightwards_arrow: true,
            }),
            pixel_ratio: 2.,
            render_control_characters: false,
            full_width_cell: None,
            letter_spacing: px(0.),
        };
        assert_eq!(guide_left(&metrics, 1), px(0.));
        // The level-2 guide of 4-space indents, on the indented code.
        assert_eq!(guide_left(&metrics, 5), px(16.));
    }
}

#[cfg(test)]
mod inline_selected_text_tests {
    use super::inline_selected_text_color;
    use crate::theme::Theme;

    /// Monaco adds `inline-selected-text` only in high-contrast themes
    /// (`ViewLine.renderLine`'s `isHighContrast` check), and its color rule
    /// skips a transparent `editor.selectionForeground`.
    #[test]
    fn selection_foreground_recolors_only_in_high_contrast_themes() {
        let red = gpui::hsla(0., 1., 0.5, 1.);
        let mut dark = Theme::vs_dark();
        dark.colors.selection_foreground = Some(red);
        assert_eq!(inline_selected_text_color(&dark), None);
        let mut high_contrast = Theme::hc_black();
        high_contrast.colors.selection_foreground = Some(red);
        assert_eq!(inline_selected_text_color(&high_contrast), Some(red));
        high_contrast.colors.selection_foreground = Some(gpui::hsla(0., 1., 0.5, 0.));
        assert_eq!(inline_selected_text_color(&high_contrast), None);
    }
}

#[cfg(test)]
mod zone_model_rows_tests {
    use super::zone_model_rows;
    use text::{Bias, Buffer};

    /// Each anchor's row, looked up directly.
    fn direct(buffer: &Buffer, offsets: &[Option<usize>]) -> Vec<u32> {
        offsets
            .iter()
            .map(|offset| offset.map_or(0, |o| buffer.rope().offset_to_point(o).row))
            .collect()
    }

    /// The rows carried through edits (one or several batches, undo, edits
    /// touching anchors from either side, adding and removing lines) are
    /// the rows looked up again.
    #[test]
    fn rows_follow_edits() {
        let text: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let mut buffer = Buffer::new(&text);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound.max(1) as u64) as usize
        };
        let mut anchors: Vec<Option<text::Anchor>> = (0..300)
            .map(|i| {
                (i % 17 != 0).then(|| {
                    let bias = if i % 2 == 0 { Bias::Left } else { Bias::Right };
                    buffer.anchor_at(next(buffer.len() + 1), bias)
                })
            })
            .collect();
        anchors.push(Some(buffer.anchor_at(buffer.len(), Bias::Right)));
        let resolve = |buffer: &Buffer, anchors: &[Option<text::Anchor>]| -> Vec<Option<usize>> {
            anchors
                .iter()
                .map(|a| a.as_ref().map(|a| buffer.resolve(a)))
                .collect()
        };
        let offsets = resolve(&buffer, &anchors);
        let mut last = (
            buffer.version(),
            buffer.rope().clone(),
            zone_model_rows(&buffer, &offsets, None),
        );
        assert_eq!(last.2, direct(&buffer, &offsets));
        let inserts = ["", "x", "\n", "a\nb", "\n\n\n", "long text\nwith lines\n"];
        for round in 0..300 {
            for _ in 0..1 + next(3) {
                if round % 23 == 22 {
                    buffer.undo();
                    continue;
                }
                let mut edits = Vec::new();
                let mut at = 0;
                for _ in 0..1 + next(4) {
                    let len = buffer.len();
                    if at >= len {
                        break;
                    }
                    let start = at + next((len - at).min(400));
                    let end = (start + next(40)).min(len);
                    edits.push((start..end, inserts[next(inserts.len())]));
                    at = end + 1;
                }
                buffer.edit(edits).unwrap();
            }
            let offsets = resolve(&buffer, &anchors);
            let rows = zone_model_rows(&buffer, &offsets, Some((last.0, &last.1, &last.2)));
            assert_eq!(rows, direct(&buffer, &offsets), "round {round}");
            last = (buffer.version(), buffer.rope().clone(), rows);
        }
    }

    /// Without edits since, the rows are the last ones.
    #[test]
    fn rows_without_edits_are_kept() {
        let buffer = Buffer::new("a\nb\nc\n");
        let offsets = [Some(0), None, Some(4)];
        let stale = [7, 0, 9];
        let rows = zone_model_rows(
            &buffer,
            &offsets,
            Some((buffer.version(), buffer.rope(), &stale)),
        );
        assert_eq!(rows, stale);
        // A different number of zones: looked up again.
        let rows = zone_model_rows(
            &buffer,
            &offsets,
            Some((buffer.version(), buffer.rope(), &[1])),
        );
        assert_eq!(rows, [0, 0, 2]);
    }
}

#[cfg(test)]
mod highlight_query_cache_tests {
    use super::{HighlightQueryCache, HighlightSource};
    use crate::model::TextModel;
    use crate::theme::Theme;
    use gpui::{AppContext as _, TestAppContext};

    /// Cached highlights are the uncached ones: for the same range of the
    /// same parse (read again, not queried), through edits the parse
    /// hasn't caught up with, for other ranges and after a new parse.
    #[gpui::test]
    fn cached_highlights_match_uncached(cx: &mut TestAppContext) {
        cx.update(|cx| crate::set_language_registry(cx, gpui_monaco_languages::registry()));
        let text: String = (0..40)
            .map(|i| format!("fn f{i}() {{ let s = \"{i}\"; }} // {i}\n"))
            .collect();
        let model = cx.new(|_| TextModel::new(&text).with_language("rust"));
        model.update(cx, |model, cx| model.ensure_syntax(cx));
        cx.run_until_parked();
        let theme = Theme::vs_dark();
        let mut cache = HighlightQueryCache::default();
        let mut check = |model: &TextModel, range: std::ops::Range<usize>| {
            let source = HighlightSource::new(model).unwrap();
            let cached = source.highlights_cached(&theme, range.clone(), Some(&mut cache));
            assert!(!cached.is_empty());
            assert_eq!(cached, source.highlights(&theme, range));
            // What's kept is for the model's latest parse.
            let last = cache.last.as_ref().unwrap();
            assert!(last.state.ptr_eq(&model.syntax_snapshot().unwrap().state));
            last.spans.clone()
        };
        let spans = model.read_with(cx, |model, _| check(model, 100..600));
        let again = model.read_with(cx, |model, _| check(model, 100..600));
        assert!(std::sync::Arc::ptr_eq(&spans, &again));
        // Typing after the range, before the reparse: the same spans.
        model.update(cx, |model, cx| model.edit([(700..700, "x")], cx).unwrap());
        let lagging = model.read_with(cx, |model, _| {
            assert_ne!(
                model.syntax_snapshot().unwrap().text.version(),
                model.version()
            );
            check(model, 100..600)
        });
        assert!(std::sync::Arc::ptr_eq(&spans, &lagging));
        // Typing inside it: shifted through the edit.
        model.update(cx, |model, cx| model.edit([(300..300, "\"")], cx).unwrap());
        model.read_with(cx, |model, _| check(model, 100..601));
        model.read_with(cx, |model, _| check(model, 0..900));
        // A new parse is queried again.
        cx.run_until_parked();
        let parsed = model.read_with(cx, |model, _| check(model, 0..900));
        let again = model.read_with(cx, |model, _| check(model, 0..900));
        assert!(std::sync::Arc::ptr_eq(&parsed, &again));
        // The replaced reads (older parses among them) wait to be dropped
        // off the main thread, and only they do.
        model.read_with(cx, |model, _| {
            let latest = &model.syntax_snapshot().unwrap().state;
            assert!(
                cache
                    .retired
                    .iter()
                    .any(|query| !query.state.ptr_eq(latest))
            );
            assert!(cache.last.as_ref().unwrap().state.ptr_eq(latest));
        });
        cx.update(|cx| cache.drop_retired(cx));
        assert!(cache.retired.is_empty());
        assert!(cache.last.is_some());
    }

    /// Highlights carried over from the parse before are what a query of
    /// the new parse gives: random edits in several languages (injections
    /// among them), each read over a moving window after its reparse.
    #[gpui::test]
    fn carried_highlights_match_a_query(cx: &mut TestAppContext) {
        cx.update(|cx| crate::set_language_registry(cx, gpui_monaco_languages::registry()));
        let rust = include_str!("../../../examples/playground/samples/sample.rs");
        let html = "<!doctype html>\n<html>\n<head>\n<style>\nbody { color: red; }\n.a::after { content: \"x\"; }\n</style>\n<script>\nconst re = /a+b/g;\nfunction f(x) { return `t ${x}`; } // c\n</script>\n</head>\n<body class=\"b\">\n<!-- comment -->\n<p>Text &amp; more</p>\n</body>\n</html>\n".repeat(6);
        let markdown = "# Title\n\nSome *emphasis* and `code`.\n\n```rust\nfn main() { let s = \"x\"; }\n```\n\n- item [link](http://a.b)\n> quote\n\n".repeat(8);
        let javascript = "/** doc */\nclass A extends B {\n  m(x) { return x ? 'a' : \"b\" + `c${x}`; }\n}\nconst r = /x\\/y/i; // end\n/* block\n comment */\n".repeat(10);
        let inserts = [
            "\"", "'", "`", "/*", "*/", "//", "\n", "{", "}", "(", ")", "<", ">", "<!--", "-->",
            "```", "#", "*", "x", "fn ", "let ", " ", "\\",
        ];
        let theme = Theme::vs_dark();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut carried = 0;
        for (language, text) in [
            ("rust", rust),
            ("html", html.as_str()),
            ("markdown", markdown.as_str()),
            ("javascript", javascript.as_str()),
        ] {
            let model = cx.new(|_| TextModel::new(text).with_language(language));
            model.update(cx, |model, cx| model.ensure_syntax(cx));
            cx.run_until_parked();
            let mut cache = HighlightQueryCache::default();
            let mut window = 0usize;
            for _ in 0..150 {
                // The window moves now and then, as when scrolling, or
                // jumps.
                match next(6) {
                    0 => window = next(text.len()),
                    1 | 2 => window = (window + next(400)).saturating_sub(200),
                    _ => {}
                }
                let read = |model: &TextModel, cache: &mut HighlightQueryCache, window: usize| {
                    let len = model.buffer().len();
                    let start = model
                        .buffer()
                        .clip_offset(window.min(len), text::Bias::Left);
                    let end = model
                        .buffer()
                        .clip_offset((start + 1500).min(len), text::Bias::Right);
                    let source = HighlightSource::new(model).unwrap();
                    let cached = source.highlights_cached(&theme, start..end, Some(cache));
                    assert_eq!(
                        cached,
                        source.highlights(&theme, start..end),
                        "{language}: {start}..{end} of {:?}",
                        model.buffer().text()
                    );
                };
                model.read_with(cx, |model, _| read(model, &mut cache, window));
                let edits = 1 + next(3);
                model.update(cx, |model, cx| {
                    for _ in 0..edits {
                        let len = model.buffer().len();
                        let at = model.buffer().clip_offset(next(len + 1), text::Bias::Left);
                        let edit = if next(3) == 0 {
                            let end = model
                                .buffer()
                                .clip_offset((at + 1 + next(8)).min(len), text::Bias::Right);
                            (at..end, "")
                        } else {
                            (at..at, inserts[next(inserts.len())])
                        };
                        model.edit([edit], cx).unwrap();
                    }
                });
                model.read_with(cx, |model, _| read(model, &mut cache, window));
                cx.run_until_parked();
                // Scrolled before the new parse is drawn.
                if next(2) == 0 {
                    window = (window + next(600)).saturating_sub(300);
                }
                carried += model.read_with(cx, |model, _| model.parse_change().is_some() as usize);
                model.read_with(cx, |model, _| read(model, &mut cache, window));
            }
        }
        assert!(carried > 300);
    }
}

#[cfg(test)]
mod utf16_column_tests {
    use super::utf16_column_to_byte;
    use text::{PointUtf16, Rope};

    /// A row's UTF-16 column is at the byte the rope puts it: inside a
    /// surrogate pair at the pair's start, past the end at the end.
    #[test]
    fn columns_match_the_rope() {
        let rope = Rope::from("ab\u{1F600}c\u{e9}\td\nnext");
        let line = rope.line(0);
        for column in 0..12 {
            assert_eq!(
                utf16_column_to_byte(&line, column),
                rope.point_utf16_to_offset(PointUtf16::new(0, column)),
                "column {column}"
            );
        }
    }
}

#[cfg(test)]
mod shape_chunk_tests {
    use super::{SHAPE_WHOLE_MAX, shape_chunk_bounds};

    fn text(seed: u64, len: usize) -> String {
        let pieces = [
            "var ", "a=b+c;", "f(x,y)", "{k:v}", "if(c>9)", "return ", "[1,2]",
        ];
        let mut state = seed;
        let mut text = String::new();
        while text.len() < len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            text.push_str(pieces[(state >> 33) as usize % pieces.len()]);
        }
        text
    }

    fn chunks(text: &str) -> Vec<String> {
        shape_chunk_bounds(text)
            .windows(2)
            .map(|pair| text[pair[0]..pair[1]].to_string())
            .collect()
    }

    /// Short lines are one chunk; long ones are cut after delimiters.
    #[test]
    fn cuts_after_delimiters() {
        let short = "x;".repeat(SHAPE_WHOLE_MAX / 2);
        assert_eq!(shape_chunk_bounds(&short), [0, short.len()]);
        let long = text(1, 20_000);
        let bounds = shape_chunk_bounds(&long);
        assert!(bounds.len() > 20);
        assert_eq!((bounds[0], *bounds.last().unwrap()), (0, long.len()));
        for pair in bounds.windows(2) {
            assert!(pair[0] < pair[1]);
        }
        for &cut in &bounds[1..bounds.len() - 1] {
            assert!(b" ;,})>".contains(&long.as_bytes()[cut - 1]));
        }
    }

    /// Typing near the start of a long line, or its end moving (as
    /// `stopRenderingLineAfter` cuts it), leaves all but the chunks next
    /// to the change with the same text, so they stay in GPUI's layout
    /// cache.
    #[test]
    fn edits_keep_the_other_chunks() {
        let long = text(2, 20_000);
        let before = chunks(&long);
        for at in [0, 3, 100, 1000] {
            for insert in ["x", "xx", ";", "abc def"] {
                let mut edited = long.clone();
                edited.insert_str(at, insert);
                let after = chunks(&edited);
                let kept = after.iter().filter(|c| before.contains(c)).count();
                assert!(
                    kept + 3 >= after.len(),
                    "{at} {insert:?}: {kept} of {}",
                    after.len()
                );
            }
        }
        let after = chunks(&long[..long.len() - 7]);
        let kept = after.iter().filter(|c| before.contains(c)).count();
        assert_eq!(kept + 1, after.len());
    }
}

#[cfg(test)]
mod blank_run_tests {
    use super::{color_blank_runs_like_neighbors, run};
    use gpui::{FontWeight, Hsla, UnderlineStyle, font, hsla, px};

    fn colors(runs: &[gpui::TextRun]) -> Vec<Hsla> {
        runs.iter().map(|run| run.color).collect()
    }

    #[test]
    fn spaces_take_a_neighbors_color() {
        let font = font("Menlo");
        let (keyword, plain, name) = (
            hsla(0.6, 1., 0.5, 1.),
            hsla(0., 0., 0.8, 1.),
            hsla(0.1, 1., 0.5, 1.),
        );
        // "    let x = 1;": indent, `let`, ` `, `x`, ` = 1;`.
        let display = "    let x = 1;";
        let mut runs = vec![
            run(4, &font, plain),
            run(3, &font, keyword),
            run(1, &font, plain),
            run(1, &font, name),
            run(5, &font, plain),
        ];
        color_blank_runs_like_neighbors(display, &mut runs);
        // The indent takes the next run's color, the space the previous
        // one's; runs with text keep theirs.
        assert_eq!(colors(&runs), [keyword, keyword, keyword, name, plain]);
    }

    #[test]
    fn spaces_keep_their_color_where_it_shows_or_fonts_differ() {
        let font = font("Menlo");
        let bold = gpui::Font {
            weight: FontWeight::BOLD,
            ..font.clone()
        };
        let (a, b, c) = (
            hsla(0.6, 1., 0.5, 1.),
            hsla(0., 0., 0.8, 1.),
            hsla(0.1, 1., 0.5, 1.),
        );
        let display = "a b c d";
        let mut runs = vec![
            run(1, &bold, a),
            // Differs in font from both neighbors.
            run(1, &font, b),
            run(1, &bold, c),
            // Underlined: its color shows.
            run(1, &bold, b),
            run(1, &bold, c),
            run(2, &bold, a),
        ];
        runs[3].underline = Some(UnderlineStyle {
            color: None,
            thickness: px(1.),
            wavy: false,
        });
        color_blank_runs_like_neighbors(display, &mut runs);
        assert_eq!(colors(&runs), [a, b, c, b, c, a]);
    }
}
