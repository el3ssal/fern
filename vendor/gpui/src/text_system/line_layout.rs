use crate::{FontId, GlyphId, Pixels, PlatformTextSystem, Point, SharedString, Size, point, px};
use collections::FxHashMap;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use super::LineWrapper;

/// Whether the paragraph direction is right-to-left, by the first strong
/// directional character (the Unicode bidi rule for paragraph direction).
/// Digits, punctuation, and spaces are weak/neutral and skipped.
pub(crate) fn is_rtl_paragraph(text: &str) -> bool {
    for ch in text.chars() {
        match ch {
            // Hebrew, Arabic, Arabic Supplement/Extended, presentation forms.
            '\u{0590}'..='\u{05FF}'
            | '\u{0600}'..='\u{06FF}'
            | '\u{0750}'..='\u{077F}'
            | '\u{08A0}'..='\u{08FF}'
            | '\u{FB1D}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFF}'
                if ch.is_alphabetic() && !ch.is_numeric() =>
            {
                return true;
            }
            _ if ch.is_alphabetic() && !ch.is_numeric() => return false,
            _ => {}
        }
    }
    false
}

/// A laid out and styled line of text
#[derive(Default, Debug)]
pub struct LineLayout {
    /// The font size for this line
    pub font_size: Pixels,
    /// The width of the line
    pub width: Pixels,
    /// The ascent of the line
    pub ascent: Pixels,
    /// The descent of the line
    pub descent: Pixels,
    /// The shaped runs that make up this line
    pub runs: Vec<ShapedRun>,
    /// The length of the line in utf-8 bytes
    pub len: usize,
}

/// A run of text that has been shaped .
#[derive(Debug, Clone)]
pub struct ShapedRun {
    /// The font id for this run
    pub font_id: FontId,
    /// The glyphs that make up this run
    pub glyphs: Vec<ShapedGlyph>,
}

/// A single glyph, ready to paint.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    /// The ID for this glyph, as determined by the text system.
    pub id: GlyphId,

    /// The position of this glyph in its containing line.
    pub position: Point<Pixels>,

    /// The index of this glyph in the original text.
    pub index: usize,

    /// Whether this glyph is an emoji
    pub is_emoji: bool,
}

/// Split glyphs in paint order at a byte index, returning `(prefix, suffix)` with
/// suffix indices rebased and positions shifted by `x_offset`.
///
/// Glyph byte indices do not necessarily increase left to right: a right-to-left
/// run is shaped in visual order, so its indices descend, and a run joining
/// directions can be unordered. Adapted from zed PR #67281, which records the
/// order in a `ShapedGlyphs` wrapper; here the order is classified by scanning,
/// keeping `ShapedRun::glyphs` a plain `Vec` so the other platform crates at
/// the pinned rev keep compiling unchanged.
fn split_glyphs_at_index(
    glyphs: &[ShapedGlyph],
    byte_index: usize,
    x_offset: Pixels,
) -> (Vec<ShapedGlyph>, Vec<ShapedGlyph>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Order {
        Constant,
        Ascending,
        Descending,
        Unordered,
    }
    let mut order = Order::Constant;
    for pair in glyphs.windows(2) {
        let between = match pair[0].index.cmp(&pair[1].index) {
            std::cmp::Ordering::Less => Order::Ascending,
            std::cmp::Ordering::Equal => Order::Constant,
            std::cmp::Ordering::Greater => Order::Descending,
        };
        order = match (order, between) {
            (Order::Constant, other) | (other, Order::Constant) => other,
            (Order::Ascending, Order::Ascending) => Order::Ascending,
            (Order::Descending, Order::Descending) => Order::Descending,
            _ => Order::Unordered,
        };
        if order == Order::Unordered {
            break;
        }
    }

    let rebase = |glyph: &ShapedGlyph| ShapedGlyph {
        index: glyph.index - byte_index,
        position: point(glyph.position.x - x_offset, glyph.position.y),
        ..*glyph
    };
    match order {
        Order::Constant | Order::Ascending => {
            let split_pos = glyphs.partition_point(|glyph| glyph.index < byte_index);
            (
                glyphs[..split_pos].to_vec(),
                glyphs[split_pos..].iter().map(rebase).collect(),
            )
        }
        Order::Descending => {
            let split_pos = glyphs.partition_point(|glyph| glyph.index >= byte_index);
            (
                glyphs[split_pos..].to_vec(),
                glyphs[..split_pos].iter().map(rebase).collect(),
            )
        }
        Order::Unordered => {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for glyph in glyphs {
                if glyph.index < byte_index {
                    left.push(glyph.clone());
                } else {
                    right.push(rebase(glyph));
                }
            }
            (left, right)
        }
    }
}

impl LineLayout {
    /// All glyphs in paint (visual) order.
    fn glyphs(&self) -> Vec<&ShapedGlyph> {
        self.runs.iter().flat_map(|run| &run.glyphs).collect()
    }

    /// The advance of the glyph at visual position `pos`: the distance to
    /// the next visual glyph, or to the line's right edge for the last one.
    fn glyph_advance(&self, glyphs: &[&ShapedGlyph], pos: usize) -> Pixels {
        let x = glyphs[pos].position.x;
        let next_x = glyphs.get(pos + 1).map_or(self.width, |next| next.position.x);
        (next_x - x).max(px(0.))
    }

    /// Whether the glyph at visual position `pos` belongs to a
    /// right-to-left segment. Direction is read from the glyph's logical
    /// neighbours, not its visual ones: at a direction boundary the visual
    /// neighbour belongs to the other segment, which used to mark the last
    /// Latin word of an Arabic-first line as RTL (and vice versa), putting
    /// its end caret inside the word.
    fn glyph_is_rtl(&self, glyphs: &[&ShapedGlyph], pos: usize) -> bool {
        let glyph = glyphs[pos];
        // The next logical character decides: it sits left of this glyph
        // exactly in an RTL segment. The previous character cannot decide
        // at a segment start, where it is a neutral (space) or belongs to
        // the other segment. Only the last character falls back to it.
        let next_logical = glyphs
            .iter()
            .filter(|other| other.index > glyph.index)
            .min_by_key(|other| other.index);
        if let Some(next) = next_logical
            && next.position.x != glyph.position.x
        {
            return next.position.x < glyph.position.x;
        }
        glyphs
            .iter()
            .filter(|other| other.index < glyph.index)
            .max_by_key(|other| other.index)
            .is_some_and(|prev| prev.position.x > glyph.position.x)
    }

    /// The index for the character at the given x coordinate
    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        if x >= self.width {
            None
        } else {
            // The glyph whose visual span contains `x`: the one with the
            // greatest left edge not past `x`, whatever segment it is in.
            self.glyphs()
                .into_iter()
                .filter(|glyph| glyph.position.x <= x)
                .max_by(|a, b| {
                    a.position
                        .x
                        .partial_cmp(&b.position.x)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|glyph| glyph.index)
                .or(Some(0))
        }
    }

    /// closest_index_for_x returns the character boundary closest to the given x coordinate
    /// (e.g. to handle aligning up/down arrow keys)
    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        self.closest_index_for_x_in_range(x, 0..=self.len)
    }

    /// Like [`Self::closest_index_for_x`], restricted to caret boundaries in
    /// `range` — one wrapped row, so a click on a row of a mixed-direction
    /// paragraph cannot land on a boundary of another row whose synthetic
    /// x happens to be nearer.
    pub fn closest_index_for_x_in_range(
        &self,
        x: Pixels,
        range: std::ops::RangeInclusive<usize>,
    ) -> usize {
        // Glyph indices do not necessarily ascend left-to-right (RTL runs
        // descend), so compare against every caret boundary directly.
        let mut best_index = *range.start();
        let mut best_distance = f32::MAX;
        let mut candidates: Vec<usize> = self
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
            .filter(|index| range.contains(index))
            .collect();
        if range.contains(&self.len) {
            candidates.push(self.len);
        }
        candidates.sort_unstable();
        candidates.dedup();
        for index in candidates {
            let distance = (self.caret_x_for_index(index) - x).0.abs();
            if distance < best_distance {
                best_distance = distance;
                best_index = index;
            }
        }
        best_index
    }

    /// The x advance up to the given index: the left edge of the first
    /// glyph at or after it in logical order. Scanning in visual order
    /// for the first index `>= index` lands in the wrong segment of a
    /// mixed-direction line, whose visual order is not its logical order.
    pub fn x_for_index(&self, index: usize) -> Pixels {
        let glyphs = self.glyphs();
        if index == 0 {
            return glyphs.first().map_or(px(0.), |glyph| glyph.position.x);
        }
        glyphs
            .iter()
            .filter(|glyph| glyph.index >= index)
            .min_by_key(|glyph| glyph.index)
            .map_or(self.width, |glyph| glyph.position.x)
    }

    /// The caret x for a byte index: before a right-to-left character the
    /// caret sits at its glyph's right edge, after the last character of an
    /// RTL segment at its left edge; LTR characters use their left edge
    /// before and right edge after. Mixed-direction lines resolve each
    /// boundary by the segment it belongs to.
    pub fn caret_x_for_index(&self, index: usize) -> Pixels {
        let glyphs = self.glyphs();
        if let Some(pos) = glyphs.iter().position(|glyph| glyph.index == index) {
            if self.glyph_is_rtl(&glyphs, pos) {
                return glyphs[pos].position.x + self.glyph_advance(&glyphs, pos);
            }
            return glyphs[pos].position.x;
        }
        if index >= self.len
            && let Some((pos, glyph)) = glyphs
                .iter()
                .enumerate()
                .max_by_key(|(_, glyph)| glyph.index)
        {
            if self.glyph_is_rtl(&glyphs, pos) {
                return glyph.position.x;
            }
            return glyph.position.x + self.glyph_advance(&glyphs, pos);
        }
        self.x_for_index(index)
    }

    /// The corresponding Font at the given index
    pub fn font_id_for_index(&self, index: usize) -> Option<FontId> {
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return Some(run.font_id);
                }
            }
        }
        None
    }

    /// Split this layout at a byte index, returning `(prefix, suffix)`.
    ///
    /// - `prefix` contains glyphs for bytes `[0, byte_index)` with original positions.
    ///   Its width equals the x-advance up to the split point.
    /// - `suffix` contains glyphs for bytes `[byte_index, len)` with positions
    ///   shifted left so the first glyph starts at x=0, and byte indices rebased to 0.
    /// - `font_size`, `ascent`, and `descent` are copied to both halves.
    pub fn split_at(&self, byte_index: usize) -> (LineLayout, LineLayout) {
        let x_offset = self.x_for_index(byte_index);

        // Partition glyph runs. A single run may contribute glyphs to both halves.
        let mut left_runs = Vec::new();
        let mut right_runs = Vec::new();

        for run in &self.runs {
            let (left_glyphs, right_glyphs) =
                split_glyphs_at_index(&run.glyphs, byte_index, x_offset);

            if !left_glyphs.is_empty() {
                left_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: left_glyphs,
                });
            }

            if !right_glyphs.is_empty() {
                right_runs.push(ShapedRun {
                    font_id: run.font_id,
                    glyphs: right_glyphs,
                });
            }
        }

        let left = LineLayout {
            font_size: self.font_size,
            width: x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: left_runs,
            len: byte_index,
        };

        let right = LineLayout {
            font_size: self.font_size,
            width: self.width - x_offset,
            ascent: self.ascent,
            descent: self.descent,
            runs: right_runs,
            len: self.len - byte_index,
        };

        (left, right)
    }

    fn compute_wrap_boundaries(
        &self,
        text: &str,
        wrap_width: Pixels,
        max_lines: Option<usize>,
    ) -> SmallVec<[WrapBoundary; 1]> {
        let mut boundaries = SmallVec::new();
        let mut first_non_whitespace_ix = None;
        let mut last_candidate_ix = None;
        let mut last_candidate_x = px(0.);
        let mut last_boundary = WrapBoundary {
            run_ix: 0,
            glyph_ix: 0,
        };
        let mut last_boundary_x = px(0.);
        let mut prev_ch = '\0';
        let mut glyphs = self
            .runs
            .iter()
            .enumerate()
            .flat_map(move |(run_ix, run)| {
                run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| {
                    let character = text[glyph.index..].chars().next().unwrap();
                    (
                        WrapBoundary { run_ix, glyph_ix },
                        character,
                        glyph.position.x,
                    )
                })
            })
            .peekable();

        while let Some((boundary, ch, x)) = glyphs.next() {
            if ch == '\n' {
                continue;
            }

            // Here is very similar to `LineWrapper::wrap_line` to determine text wrapping,
            // but there are some differences, so we have to duplicate the code here.
            if LineWrapper::is_word_char(ch) {
                if prev_ch == ' ' && ch != ' ' && first_non_whitespace_ix.is_some() {
                    last_candidate_ix = Some(boundary);
                    last_candidate_x = x;
                }
            } else {
                if ch != ' ' && first_non_whitespace_ix.is_some() {
                    last_candidate_ix = Some(boundary);
                    last_candidate_x = x;
                }
            }

            if ch != ' ' && first_non_whitespace_ix.is_none() {
                first_non_whitespace_ix = Some(boundary);
            }

            let next_x = glyphs.peek().map_or(self.width, |(_, _, x)| *x);
            let width = next_x - last_boundary_x;

            // A space hangs past the row end instead of wrapping: only the
            // next word character may trigger the boundary (at its own
            // start). Otherwise typing a space at the end of a full row
            // moves the last word to the next row, and typing the next
            // letter moves it back.
            if ch != ' ' && width > wrap_width && boundary > last_boundary {
                // When used line_clamp, we should limit the number of lines.
                if let Some(max_lines) = max_lines
                    && boundaries.len() >= max_lines.saturating_sub(1)
                {
                    break;
                }

                if let Some(last_candidate_ix) = last_candidate_ix.take() {
                    last_boundary = last_candidate_ix;
                    last_boundary_x = last_candidate_x;
                } else {
                    last_boundary = boundary;
                    last_boundary_x = x;
                }
                boundaries.push(last_boundary);
            }
            prev_ch = ch;
        }

        boundaries
    }

    /// Wrap an RTL paragraph in logical order.
    ///
    /// Glyphs arrive in visual (left-to-right) order, so the generic wrap
    /// scan cuts the paragraph from its logical end and paints the rows in
    /// reverse, clipping the start of every Arabic row at the right edge.
    /// Here segments are chosen by scanning glyphs in logical (byte index)
    /// order, then a synthetic layout is built whose glyphs are ordered
    /// segment by segment (visual order within a segment) with x rebased
    /// cumulatively, which is exactly the monotonic shape `paint_line` and
    /// its wrap boundaries assume. Painted right-aligned, each row starts
    /// at the right edge in logical reading order.
    ///
    /// Returns `None` when the paragraph fits on one row; the caller then
    /// keeps the original layout and right alignment alone suffices.
    fn rtl_wrapped_layout(
        &self,
        text: &str,
        wrap_width: Pixels,
        max_lines: Option<usize>,
    ) -> Option<(LineLayout, SmallVec<[WrapBoundary; 1]>)> {
        #[derive(Clone)]
        struct Entry {
            font_id: FontId,
            glyph: ShapedGlyph,
            advance: Pixels,
        }

        let mut entries: Vec<Entry> = self
            .runs
            .iter()
            .flat_map(|run| {
                run.glyphs.iter().map(|glyph| Entry {
                    font_id: run.font_id,
                    glyph: glyph.clone(),
                    advance: px(0.),
                })
            })
            .collect();
        if entries.is_empty() {
            return None;
        }
        // Advance of each glyph from its visual neighbours.
        let mut visual: Vec<usize> = (0..entries.len()).collect();
        visual.sort_by(|&a, &b| {
            entries[a]
                .glyph
                .position
                .x
                .partial_cmp(&entries[b].glyph.position.x)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for (pos, &ix) in visual.iter().enumerate() {
            let x = entries[ix].glyph.position.x;
            let next_x = visual
                .get(pos + 1)
                .map_or(self.width, |&next| entries[next].glyph.position.x);
            entries[ix].advance = (next_x - x).max(px(0.));
        }
        // Logical order for segment choice.
        let mut logical: Vec<usize> = (0..entries.len()).collect();
        logical.sort_by_key(|&ix| entries[ix].glyph.index);

        let max_boundaries = max_lines.map_or(usize::MAX, |lines| lines.saturating_sub(1));
        let mut segments: Vec<std::ops::Range<usize>> = Vec::new();
        let mut segment_start = 0usize;
        let mut segment_width = px(0.);
        let mut last_candidate: Option<usize> = None;
        for pos in 0..logical.len() {
            let entry = &entries[logical[pos]];
            let ch = text[entry.glyph.index..].chars().next().unwrap_or(' ');
            // As in `compute_wrap_boundaries`, a space hangs past the row
            // end: it never breaks the segment by itself, so typing a
            // space at the end of a full row cannot move the last word
            // to the next row (and the next letter move it back).
            if ch != ' '
                && pos > segment_start
                && segment_width + entry.advance > wrap_width
                && segments.len() < max_boundaries
            {
                let break_pos = last_candidate
                    .filter(|&candidate| candidate > segment_start && candidate <= pos)
                    .unwrap_or(pos);
                segments.push(segment_start..break_pos);
                segment_start = break_pos;
                segment_width = logical[break_pos..=pos]
                    .iter()
                    .map(|&ix| entries[ix].advance)
                    .sum();
                last_candidate = None;
            } else {
                segment_width += entry.advance;
            }
            if ch == ' ' && pos + 1 < logical.len() {
                last_candidate = Some(pos + 1);
            }
        }
        segments.push(segment_start..logical.len());
        if segments.len() < 2 {
            return None;
        }

        let mut runs: Vec<ShapedRun> = Vec::new();
        let mut boundaries = SmallVec::new();
        let mut cumulative_x = px(0.);
        for (segment_ix, segment) in segments.iter().enumerate() {
            let mut segment_entries: Vec<&Entry> =
                segment.clone().map(|pos| &entries[logical[pos]]).collect();
            segment_entries.sort_by(|a, b| {
                a.glyph
                    .position
                    .x
                    .partial_cmp(&b.glyph.position.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let min_x = segment_entries
                .iter()
                .map(|entry| entry.glyph.position.x)
                .fold(Pixels::MAX, Pixels::min);
            let max_right = segment_entries
                .iter()
                .map(|entry| entry.glyph.position.x + entry.advance)
                .fold(px(0.), Pixels::max);
            if segment_ix > 0 {
                boundaries.push(WrapBoundary {
                    run_ix: runs.len(),
                    glyph_ix: 0,
                });
            }
            for (entry_ix, entry) in segment_entries.into_iter().enumerate() {
                let glyph = ShapedGlyph {
                    position: point(
                        cumulative_x + (entry.glyph.position.x - min_x),
                        entry.glyph.position.y,
                    ),
                    ..entry.glyph
                };
                // A segment always starts a fresh run so its wrap boundary
                // points at glyph 0 of that run.
                match runs.last_mut() {
                    Some(run) if entry_ix > 0 && run.font_id == entry.font_id => {
                        run.glyphs.push(glyph)
                    }
                    _ => runs.push(ShapedRun {
                        font_id: entry.font_id,
                        glyphs: vec![glyph],
                    }),
                }
            }
            cumulative_x += max_right - min_x;
        }

        Some((
            LineLayout {
                font_size: self.font_size,
                width: cumulative_x,
                ascent: self.ascent,
                descent: self.descent,
                runs,
                len: self.len,
            },
            boundaries,
        ))
    }
}

/// A line of text that has been wrapped to fit a given width
#[derive(Default, Debug)]
pub struct WrappedLineLayout {
    /// The line layout, pre-wrapping.
    pub unwrapped_layout: Arc<LineLayout>,

    /// The boundaries at which the line was wrapped
    pub wrap_boundaries: SmallVec<[WrapBoundary; 1]>,

    /// The width of the line, if it was wrapped
    pub wrap_width: Option<Pixels>,
}

/// A boundary at which a line was wrapped
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WrapBoundary {
    /// The index in the run just before the line was wrapped
    pub run_ix: usize,
    /// The index of the glyph just before the line was wrapped
    pub glyph_ix: usize,
}

impl WrappedLineLayout {
    /// The length of the underlying text, in utf8 bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.unwrapped_layout.len
    }

    /// The width of this line, in pixels, whether or not it was wrapped.
    pub fn width(&self) -> Pixels {
        self.wrap_width
            .unwrap_or(Pixels::MAX)
            .min(self.unwrapped_layout.width)
    }

    /// The size of the whole wrapped text, for the given line_height.
    /// can span multiple lines if there are multiple wrap boundaries.
    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        Size {
            width: self.width(),
            height: line_height * (self.wrap_boundaries.len() + 1),
        }
    }

    /// The ascent of a line in this layout
    pub fn ascent(&self) -> Pixels {
        self.unwrapped_layout.ascent
    }

    /// The descent of a line in this layout
    pub fn descent(&self) -> Pixels {
        self.unwrapped_layout.descent
    }

    /// The wrap boundaries in this layout
    pub fn wrap_boundaries(&self) -> &[WrapBoundary] {
        &self.wrap_boundaries
    }

    /// The font size of this layout
    pub fn font_size(&self) -> Pixels {
        self.unwrapped_layout.font_size
    }

    /// The runs in this layout, sans wrapping
    pub fn runs(&self) -> &[ShapedRun] {
        &self.unwrapped_layout.runs
    }

    /// The index corresponding to a given position in this layout for the given line height.
    ///
    /// See also [`Self::closest_index_for_position`].
    pub fn index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, false)
    }

    /// The closest index to a given position in this layout for the given line height.
    ///
    /// Closest means the character boundary closest to the given position.
    ///
    /// See also [`LineLayout::closest_index_for_x`].
    pub fn closest_index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, true)
    }

    fn _index_for_position(
        &self,
        mut position: Point<Pixels>,
        line_height: Pixels,
        closest: bool,
    ) -> Result<usize, usize> {
        let wrapped_line_ix = (position.y / line_height) as usize;

        let wrapped_line_start_index;
        let wrapped_line_start_x;
        if wrapped_line_ix > 0 {
            let Some(line_start_boundary) = self.wrap_boundaries.get(wrapped_line_ix - 1) else {
                return Err(0);
            };
            let run = &self.unwrapped_layout.runs[line_start_boundary.run_ix];
            let glyph = &run.glyphs[line_start_boundary.glyph_ix];
            wrapped_line_start_index = glyph.index;
            wrapped_line_start_x = glyph.position.x;
        } else {
            wrapped_line_start_index = 0;
            wrapped_line_start_x = Pixels::ZERO;
        };

        let wrapped_line_end_index;
        let wrapped_line_end_x;
        if wrapped_line_ix < self.wrap_boundaries.len() {
            let next_wrap_boundary_ix = wrapped_line_ix;
            let next_wrap_boundary = self.wrap_boundaries[next_wrap_boundary_ix];
            let run = &self.unwrapped_layout.runs[next_wrap_boundary.run_ix];
            let glyph = &run.glyphs[next_wrap_boundary.glyph_ix];
            wrapped_line_end_index = glyph.index;
            wrapped_line_end_x = glyph.position.x;
        } else {
            wrapped_line_end_index = self.unwrapped_layout.len;
            wrapped_line_end_x = self.unwrapped_layout.width;
        };

        let mut position_in_unwrapped_line = position;
        position_in_unwrapped_line.x += wrapped_line_start_x;
        if position_in_unwrapped_line.x < wrapped_line_start_x {
            Err(wrapped_line_start_index)
        } else if position_in_unwrapped_line.x >= wrapped_line_end_x {
            Err(wrapped_line_end_index)
        } else {
            if closest {
                Ok(self.unwrapped_layout.closest_index_for_x_in_range(
                    position_in_unwrapped_line.x,
                    wrapped_line_start_index..=wrapped_line_end_index,
                ))
            } else {
                // The shaper can place a trailing zero-width wrap boundary glyph slightly past
                // the line's width, so the row can extend past where `index_for_x` has glyphs.
                self.unwrapped_layout
                    .index_for_x(position_in_unwrapped_line.x)
                    .ok_or(wrapped_line_end_index)
            }
        }
    }

    /// Returns the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize, line_height: Pixels) -> Option<Point<Pixels>> {
        let mut line_start_ix = 0;
        let mut line_end_indices = self
            .wrap_boundaries
            .iter()
            .map(|wrap_boundary| {
                let run = &self.unwrapped_layout.runs[wrap_boundary.run_ix];
                let glyph = &run.glyphs[wrap_boundary.glyph_ix];
                glyph.index
            })
            .chain([self.len()])
            .enumerate();
        for (ix, line_end_ix) in line_end_indices {
            let line_y = ix as f32 * line_height;
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix;
                continue;
            } else {
                // The row's left edge in unwrapped coordinates is its wrap
                // boundary glyph's x (0 for the first row) — not
                // `x_for_index(line_start_ix)`, which for an RTL row is the
                // row's rightmost glyph.
                let line_start_x = if ix == 0 {
                    Pixels::ZERO
                } else {
                    let boundary = self.wrap_boundaries[ix - 1];
                    self.unwrapped_layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix]
                        .position
                        .x
                };
                let x = self.unwrapped_layout.caret_x_for_index(index) - line_start_x;
                return Some(point(x, line_y));
            }
        }

        None
    }
}

pub(crate) struct LineLayoutCache {
    previous_frame: Mutex<FrameCache>,
    current_frame: RwLock<FrameCache>,
    platform_text_system: Arc<dyn PlatformTextSystem>,
    /// Advances when [`TextSystem::add_fonts`] successfully changes the font database.
    font_generation: Arc<AtomicUsize>,
    /// Records the generation represented by both frame caches.
    cached_font_generation: AtomicUsize,
}

#[derive(Default)]
struct FrameCache {
    lines: FxHashMap<Arc<CacheKey>, Arc<LineLayout>>,
    wrapped_lines: FxHashMap<Arc<CacheKey>, Arc<WrappedLineLayout>>,
    used_lines: Vec<Arc<CacheKey>>,
    used_wrapped_lines: Vec<Arc<CacheKey>>,

    // Content-addressable caches keyed by caller-provided text hash + layout params.
    // These allow cache hits without materializing a contiguous `SharedString`.
    //
    // IMPORTANT: To support allocation-free lookups, we store these maps using a key type
    // (`HashedCacheKeyRef`) that can be computed without building a contiguous `&str`/`SharedString`.
    // On miss, we allocate once and store under an owned `HashedCacheKey`.
    lines_by_hash: FxHashMap<Arc<HashedCacheKey>, Arc<LineLayout>>,
    wrapped_lines_by_hash: FxHashMap<Arc<HashedCacheKey>, Arc<WrappedLineLayout>>,
    used_lines_by_hash: Vec<Arc<HashedCacheKey>>,
    used_wrapped_lines_by_hash: Vec<Arc<HashedCacheKey>>,
}

#[derive(Clone, Default)]
pub(crate) struct LineLayoutIndex {
    font_generation: usize,
    lines_index: usize,
    wrapped_lines_index: usize,
    lines_by_hash_index: usize,
    wrapped_lines_by_hash_index: usize,
}

impl LineLayoutCache {
    pub fn new(
        platform_text_system: Arc<dyn PlatformTextSystem>,
        font_generation: Arc<AtomicUsize>,
    ) -> Self {
        let cached_font_generation = font_generation.load(Ordering::Acquire);
        Self {
            previous_frame: Mutex::default(),
            current_frame: RwLock::default(),
            platform_text_system,
            font_generation,
            cached_font_generation: AtomicUsize::new(cached_font_generation),
        }
    }

    pub fn layout_index(&self) -> LineLayoutIndex {
        let font_generation = self.clear_if_font_generation_changed();
        let frame = self.current_frame.read();
        LineLayoutIndex {
            font_generation,
            lines_index: frame.used_lines.len(),
            wrapped_lines_index: frame.used_wrapped_lines.len(),
            lines_by_hash_index: frame.used_lines_by_hash.len(),
            wrapped_lines_by_hash_index: frame.used_wrapped_lines_by_hash.len(),
        }
    }

    pub fn reuse_layouts(&self, range: Range<LineLayoutIndex>) {
        let font_generation = self.clear_if_font_generation_changed();
        if range.start.font_generation != font_generation
            || range.end.font_generation != font_generation
        {
            return;
        }
        let mut current_frame = &mut *self.current_frame.write();
        let mut previous_frame = &mut *self.previous_frame.lock();

        for key in &previous_frame.used_lines[range.start.lines_index..range.end.lines_index] {
            if let Some((key, line)) = previous_frame.lines.remove_entry(key) {
                current_frame.lines.insert(key, line);
            }
            current_frame.used_lines.push(key.clone());
        }

        for key in &previous_frame.used_wrapped_lines
            [range.start.wrapped_lines_index..range.end.wrapped_lines_index]
        {
            if let Some((key, line)) = previous_frame.wrapped_lines.remove_entry(key) {
                current_frame.wrapped_lines.insert(key, line);
            }
            current_frame.used_wrapped_lines.push(key.clone());
        }

        for key in &previous_frame.used_lines_by_hash
            [range.start.lines_by_hash_index..range.end.lines_by_hash_index]
        {
            if let Some((key, line)) = previous_frame.lines_by_hash.remove_entry(key) {
                current_frame.lines_by_hash.insert(key, line);
            }
            current_frame.used_lines_by_hash.push(key.clone());
        }

        for key in &previous_frame.used_wrapped_lines_by_hash
            [range.start.wrapped_lines_by_hash_index..range.end.wrapped_lines_by_hash_index]
        {
            if let Some((key, line)) = previous_frame.wrapped_lines_by_hash.remove_entry(key) {
                current_frame.wrapped_lines_by_hash.insert(key, line);
            }
            current_frame.used_wrapped_lines_by_hash.push(key.clone());
        }
    }

    pub fn truncate_layouts(&self, index: LineLayoutIndex) {
        let font_generation = self.clear_if_font_generation_changed();
        if index.font_generation != font_generation {
            return;
        }
        let mut current_frame = &mut *self.current_frame.write();
        current_frame.used_lines.truncate(index.lines_index);
        current_frame
            .used_wrapped_lines
            .truncate(index.wrapped_lines_index);
        current_frame
            .used_lines_by_hash
            .truncate(index.lines_by_hash_index);
        current_frame
            .used_wrapped_lines_by_hash
            .truncate(index.wrapped_lines_by_hash_index);
    }

    pub fn finish_frame(&self) {
        let _font_generation = self.clear_if_font_generation_changed();
        let mut curr_frame = self.current_frame.write();
        let mut prev_frame = self.previous_frame.lock();
        std::mem::swap(&mut *prev_frame, &mut *curr_frame);
        curr_frame.lines.clear();
        curr_frame.wrapped_lines.clear();
        curr_frame.used_lines.clear();
        curr_frame.used_wrapped_lines.clear();

        curr_frame.lines_by_hash.clear();
        curr_frame.wrapped_lines_by_hash.clear();
        curr_frame.used_lines_by_hash.clear();
        curr_frame.used_wrapped_lines_by_hash.clear();
    }

    pub fn layout_wrapped_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        wrap_width: Option<Pixels>,
        max_lines: Option<usize>,
    ) -> Arc<WrappedLineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            wrap_width,
            force_width: None,
        } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.wrapped_lines.get(key) {
            return layout.clone();
        }

        let previous_frame_entry = self.previous_frame.lock().wrapped_lines.remove_entry(key);
        if let Some((key, layout)) = previous_frame_entry {
            let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
            current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);
            layout
        } else {
            drop(current_frame);
            let text = SharedString::from(text);
            let unwrapped_layout = self.layout_line::<&SharedString>(&text, font_size, runs, None);
            let (unwrapped_layout, wrap_boundaries) = if let Some(wrap_width) = wrap_width {
                if is_rtl_paragraph(text.as_ref())
                    && let Some((layout, boundaries)) =
                        unwrapped_layout.rtl_wrapped_layout(text.as_ref(), wrap_width, max_lines)
                {
                    (Arc::new(layout), boundaries)
                } else {
                    let boundaries = unwrapped_layout.compute_wrap_boundaries(
                        text.as_ref(),
                        wrap_width,
                        max_lines,
                    );
                    (unwrapped_layout, boundaries)
                }
            } else {
                (unwrapped_layout, SmallVec::new())
            };
            let layout = Arc::new(WrappedLineLayout {
                unwrapped_layout,
                wrap_boundaries,
                wrap_width,
            });
            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                wrap_width,
                force_width: None,
            });

            let mut current_frame = self.current_frame.write();
            current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);

            layout
        }
    }

    pub fn layout_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        force_width: Option<Pixels>,
    ) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let _font_generation = self.clear_if_font_generation_changed();
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            wrap_width: None,
            force_width,
        } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.lines.get(key) {
            return layout.clone();
        }

        let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
        if let Some((key, layout)) = self.previous_frame.lock().lines.remove_entry(key) {
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        } else {
            let text = SharedString::from(text);
            let mut layout = self
                .platform_text_system
                .layout_line(&text, font_size, runs);

            if let Some(force_width) = force_width {
                apply_force_width_to_layout(&mut layout, force_width);
            }

            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                wrap_width: None,
                force_width,
            });
            let layout = Arc::new(layout);
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        }
    }

    /// Try to retrieve a previously-shaped line layout using a caller-provided content hash.
    ///
    /// This is a *non-allocating* cache probe: it does not materialize any text. If the layout
    /// is not already cached in either the current frame or previous frame, returns `None`.
    ///
    /// Contract (caller enforced):
    /// - Same `text_hash` implies identical text content (collision risk accepted by caller).
    /// - `text_len` should be the UTF-8 byte length of the text (helps reduce accidental collisions).
    pub fn try_layout_line_by_hash(
        &self,
        text_hash: u64,
        text_len: usize,
        font_size: Pixels,
        runs: &[FontRun],
        force_width: Option<Pixels>,
    ) -> Option<Arc<LineLayout>> {
        let _font_generation = self.clear_if_font_generation_changed();
        let key_ref = HashedCacheKeyRef {
            text_hash,
            text_len,
            font_size,
            runs,
            wrap_width: None,
            force_width,
        };

        let current_frame = self.current_frame.read();
        if let Some((_, layout)) = current_frame.lines_by_hash.iter().find(|(key, _)| {
            HashedCacheKeyRef {
                text_hash: key.text_hash,
                text_len: key.text_len,
                font_size: key.font_size,
                runs: key.runs.as_slice(),
                wrap_width: key.wrap_width,
                force_width: key.force_width,
            } == key_ref
        }) {
            return Some(layout.clone());
        }

        let previous_frame = self.previous_frame.lock();
        if let Some((_, layout)) = previous_frame.lines_by_hash.iter().find(|(key, _)| {
            HashedCacheKeyRef {
                text_hash: key.text_hash,
                text_len: key.text_len,
                font_size: key.font_size,
                runs: key.runs.as_slice(),
                wrap_width: key.wrap_width,
                force_width: key.force_width,
            } == key_ref
        }) {
            return Some(layout.clone());
        }

        None
    }

    /// Layout a line of text using a caller-provided content hash as the cache key.
    ///
    /// This enables cache hits without materializing a contiguous `SharedString` for `text`.
    /// If the cache misses, `materialize_text` is invoked to produce the `SharedString` for shaping.
    ///
    /// Contract (caller enforced):
    /// - Same `text_hash` implies identical text content (collision risk accepted by caller).
    /// - `text_len` should be the UTF-8 byte length of the text (helps reduce accidental collisions).
    pub fn layout_line_by_hash(
        &self,
        text_hash: u64,
        text_len: usize,
        font_size: Pixels,
        runs: &[FontRun],
        force_width: Option<Pixels>,
        materialize_text: impl FnOnce() -> SharedString,
    ) -> Arc<LineLayout> {
        let _font_generation = self.clear_if_font_generation_changed();
        let key_ref = HashedCacheKeyRef {
            text_hash,
            text_len,
            font_size,
            runs,
            wrap_width: None,
            force_width,
        };

        // Fast path: already cached (no allocation).
        let current_frame = self.current_frame.upgradable_read();
        if let Some((_, layout)) = current_frame.lines_by_hash.iter().find(|(key, _)| {
            HashedCacheKeyRef {
                text_hash: key.text_hash,
                text_len: key.text_len,
                font_size: key.font_size,
                runs: key.runs.as_slice(),
                wrap_width: key.wrap_width,
                force_width: key.force_width,
            } == key_ref
        }) {
            return layout.clone();
        }

        let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);

        // Try to reuse from previous frame without allocating; do a linear scan to find a matching key.
        // (We avoid `drain()` here because it would eagerly move all entries.)
        let mut previous_frame = self.previous_frame.lock();
        if let Some(existing_key) = previous_frame
            .used_lines_by_hash
            .iter()
            .find(|key| {
                HashedCacheKeyRef {
                    text_hash: key.text_hash,
                    text_len: key.text_len,
                    font_size: key.font_size,
                    runs: key.runs.as_slice(),
                    wrap_width: key.wrap_width,
                    force_width: key.force_width,
                } == key_ref
            })
            .cloned()
        {
            if let Some((key, layout)) = previous_frame.lines_by_hash.remove_entry(&existing_key) {
                current_frame
                    .lines_by_hash
                    .insert(key.clone(), layout.clone());
                current_frame.used_lines_by_hash.push(key);
                return layout;
            }
        }

        let text = materialize_text();
        let mut layout = self
            .platform_text_system
            .layout_line(&text, font_size, runs);

        if let Some(force_width) = force_width {
            apply_force_width_to_layout(&mut layout, force_width);
        }

        let key = Arc::new(HashedCacheKey {
            text_hash,
            text_len,
            font_size,
            runs: SmallVec::from(runs),
            wrap_width: None,
            force_width,
        });
        let layout = Arc::new(layout);
        current_frame
            .lines_by_hash
            .insert(key.clone(), layout.clone());
        current_frame.used_lines_by_hash.push(key);
        layout
    }

    fn clear_if_font_generation_changed(&self) -> usize {
        let font_generation = self.font_generation.load(Ordering::Acquire);
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        let mut current_frame = self.current_frame.write();
        if self.cached_font_generation.load(Ordering::Acquire) == font_generation {
            return font_generation;
        }

        *current_frame = FrameCache::default();
        *self.previous_frame.lock() = FrameCache::default();
        self.cached_font_generation
            .store(font_generation, Ordering::Release);
        font_generation
    }
}

// Combining marks (e.g. Thai vowel signs, Arabic diacritics) are shaped by
// HarfBuzz at the same x position as their base character. The force-width
// loop must not advance the cell counter for these zero-advance glyphs,
// otherwise they get displaced into the next cell. We detect them by checking
// whether shaped x has advanced by at least half a cell beyond the last base.
fn apply_force_width_to_layout(layout: &mut LineLayout, force_width: Pixels) {
    let mut glyph_pos: usize = 0;
    // NEG_INFINITY ensures the first glyph is always classified as a base.
    let mut last_base_shaped_x = px(f32::NEG_INFINITY);
    let mut last_base_actual_x = px(0.);

    for run in layout.runs.iter_mut() {
        for glyph in run.glyphs.iter_mut() {
            let shaped_x = glyph.position.x;

            if shaped_x > last_base_shaped_x + force_width * 0.5 {
                let forced_x = glyph_pos * force_width;
                if (shaped_x - forced_x).abs() > px(1.) {
                    glyph.position.x = forced_x;
                }
                last_base_shaped_x = shaped_x;
                last_base_actual_x = glyph.position.x;
                glyph_pos += 1;
            } else {
                glyph.position.x = last_base_actual_x + (shaped_x - last_base_shaped_x);
            }
        }
    }
}

/// A run of text with a single font.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[expect(missing_docs)]
pub struct FontRun {
    pub len: usize,
    pub font_id: FontId,
}

trait AsCacheKeyRef {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_>;
}

#[derive(Clone, Debug, Eq)]
struct CacheKey {
    text: SharedString,
    font_size: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct CacheKeyRef<'a> {
    text: &'a str,
    font_size: Pixels,
    runs: &'a [FontRun],
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

#[derive(Clone, Debug)]
struct HashedCacheKey {
    text_hash: u64,
    text_len: usize,
    font_size: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

#[derive(Copy, Clone)]
struct HashedCacheKeyRef<'a> {
    text_hash: u64,
    text_len: usize,
    font_size: Pixels,
    runs: &'a [FontRun],
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

impl PartialEq for dyn AsCacheKeyRef + '_ {
    fn eq(&self, other: &dyn AsCacheKeyRef) -> bool {
        self.as_cache_key_ref() == other.as_cache_key_ref()
    }
}

impl PartialEq for HashedCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.text_hash == other.text_hash
            && self.text_len == other.text_len
            && self.font_size == other.font_size
            && self.runs.as_slice() == other.runs.as_slice()
            && self.wrap_width == other.wrap_width
            && self.force_width == other.force_width
    }
}

impl Eq for HashedCacheKey {}

impl Hash for HashedCacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text_hash.hash(state);
        self.text_len.hash(state);
        self.font_size.hash(state);
        self.runs.as_slice().hash(state);
        self.wrap_width.hash(state);
        self.force_width.hash(state);
    }
}

impl PartialEq for HashedCacheKeyRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.text_hash == other.text_hash
            && self.text_len == other.text_len
            && self.font_size == other.font_size
            && self.runs == other.runs
            && self.wrap_width == other.wrap_width
            && self.force_width == other.force_width
    }
}

impl Eq for HashedCacheKeyRef<'_> {}

impl Hash for HashedCacheKeyRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text_hash.hash(state);
        self.text_len.hash(state);
        self.font_size.hash(state);
        self.runs.hash(state);
        self.wrap_width.hash(state);
        self.force_width.hash(state);
    }
}

impl Eq for dyn AsCacheKeyRef + '_ {}

impl Hash for dyn AsCacheKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state)
    }
}

impl AsCacheKeyRef for CacheKey {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        CacheKeyRef {
            text: &self.text,
            font_size: self.font_size,
            runs: self.runs.as_slice(),
            wrap_width: self.wrap_width,
            force_width: self.force_width,
        }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_cache_key_ref().eq(&other.as_cache_key_ref())
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state);
    }
}

impl<'a> Borrow<dyn AsCacheKeyRef + 'a> for Arc<CacheKey> {
    fn borrow(&self) -> &(dyn AsCacheKeyRef + 'a) {
        self.as_ref() as &dyn AsCacheKeyRef
    }
}

impl AsCacheKeyRef for CacheKeyRef<'_> {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        *self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GlyphId;

    fn glyph_at(x: f32, index: usize) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(0),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        }
    }

    #[test]
    fn split_preserves_glyph_order_for_any_index_order() {
        // Adapted from zed PR #67281's split test, without the ShapedGlyphs wrapper.
        for indices in [
            [1, 1, 1, 1],
            [0, 0, 2, 3],
            [3, 1, 1, 0],
            [1, 3, 0, 2],
            [0, 2, 1, 0],
        ] {
            let source: Vec<_> = indices
                .iter()
                .enumerate()
                .map(|(x, &index)| glyph_at(x as f32, index))
                .collect();
            for split in 0..=4 {
                let (left, right) = split_glyphs_at_index(&source, split, px(10.));
                for (half, is_right) in [(left, false), (right, true)] {
                    let actual = half.iter().map(|g| (g.index, g.position.x));
                    let expected = source
                        .iter()
                        .filter(|g| (g.index >= split) == is_right)
                        .map(|g| {
                            if is_right {
                                (g.index - split, g.position.x - px(10.))
                            } else {
                                (g.index, g.position.x)
                            }
                        });
                    assert!(actual.eq(expected), "indices={indices:?}, split={split}");
                }
            }
        }
    }

    #[test]
    fn rtl_paragraph_detection() {
        assert!(is_rtl_paragraph("مذاكرة Data Structures الساعة 5"));
        assert!(is_rtl_paragraph("  123 שלום"));
        assert!(!is_rtl_paragraph("Data Structures مذاكرة"));
        assert!(!is_rtl_paragraph("123 ..."));
        // Weak characters inside RTL ranges (Arabic-Indic digits, Arabic
        // punctuation) are not strong and must not set paragraph direction.
        assert!(!is_rtl_paragraph("\u{0661}\u{0662}\u{0663}"));
        assert!(!is_rtl_paragraph("\u{060c} 123"));
        assert!(is_rtl_paragraph(
            "\u{0661} \u{0645}\u{0630}\u{0627}\u{0643}\u{0631}\u{0629}"
        ));
        assert!(!is_rtl_paragraph(""));
    }

    #[test]
    fn rtl_wrap_segments_in_logical_order() {
        // "אב גד הו": three 2-letter words, glyphs shaped in visual order
        // (logical index descending as x ascends), 10px per glyph.
        let text = "אב גד הו";
        let indices = [12, 10, 9, 7, 5, 4, 2, 0];
        let glyphs: Vec<_> = indices
            .iter()
            .enumerate()
            .map(|(x, &index)| glyph_at(x as f32 * 10., index))
            .collect();
        let mut layout = make_layout(glyphs);
        layout.width = px(80.);
        layout.len = text.len();

        let (wrapped, boundaries) = layout
            .rtl_wrapped_layout(text, px(50.), None)
            .expect("two rows");
        assert_eq!(boundaries.len(), 1);
        // Row 1 is the logical first segment "אב גד " (the space after גד
        // hangs past the 50px row instead of wrapping גד down), row 2 is
        // "הו"; x is monotonic across the synthetic layout.
        let order: Vec<usize> = wrapped
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.index))
            .collect();
        assert_eq!(order, vec![9, 7, 5, 4, 2, 0, 12, 10]);
        let xs: Vec<f32> = wrapped
            .runs
            .iter()
            .flat_map(|run| run.glyphs.iter().map(|glyph| f32::from(glyph.position.x)))
            .collect();
        assert!(xs.windows(2).all(|pair| pair[0] <= pair[1]), "{xs:?}");
        let boundary = boundaries[0];
        assert_eq!(
            wrapped.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index,
            12
        );
    }

    #[test]
    fn trailing_space_hangs_instead_of_wrapping_last_word() {
        // LTR: "aaa bbb " is 80px in a 75px row. Only the trailing space
        // overflows, so nothing wraps; typing a letter wraps just it.
        let text = "aaa bbb ";
        let glyphs: Vec<_> = (0..text.len())
            .map(|index| glyph_at(index as f32 * 10., index))
            .collect();
        let mut layout = make_layout(glyphs);
        layout.width = px(80.);
        layout.len = text.len();
        assert!(
            layout
                .compute_wrap_boundaries(text, px(75.), None)
                .is_empty()
        );

        let text = "aaa bbb c";
        let glyphs: Vec<_> = (0..text.len())
            .map(|index| glyph_at(index as f32 * 10., index))
            .collect();
        let mut layout = make_layout(glyphs);
        layout.width = px(90.);
        layout.len = text.len();
        let boundaries = layout.compute_wrap_boundaries(text, px(75.), None);
        assert_eq!(boundaries.len(), 1);
        assert_eq!(
            layout.runs[boundaries[0].run_ix].glyphs[boundaries[0].glyph_ix].index,
            8
        );
    }

    #[test]
    fn rtl_trailing_space_hangs_instead_of_wrapping_last_word() {
        // "אב גד " (and mixed "אב ab "): glyphs in visual order, 10px each,
        // 60px total in a 55px row. Only the trailing space overflows.
        for (text, indices) in [
            ("אב גד ", [9, 7, 5, 4, 2, 0]),
            ("אב ab ", [7, 6, 5, 4, 2, 0]),
        ] {
            let glyphs: Vec<_> = indices
                .iter()
                .enumerate()
                .map(|(x, &index)| glyph_at(x as f32 * 10., index))
                .collect();
            let mut layout = make_layout(glyphs);
            layout.width = px(60.);
            layout.len = text.len();
            assert!(
                layout.rtl_wrapped_layout(text, px(55.), None).is_none(),
                "{text:?} must not wrap on its trailing space"
            );
        }
    }

    fn make_layout(glyphs: Vec<ShapedGlyph>) -> LineLayout {
        LineLayout {
            font_size: px(16.),
            width: px(100.),
            ascent: px(12.),
            descent: px(4.),
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
            }],
            len: 0,
        }
    }

    fn glyph_x_positions(layout: &LineLayout) -> Vec<f32> {
        layout.runs[0]
            .glyphs
            .iter()
            .map(|g| f32::from(g.position.x))
            .collect()
    }

    #[test]
    fn test_force_width_latin_unchanged() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(8., 1), glyph_at(16., 2)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_marks_not_advanced() {
        let cell_width = px(8.);
        // Simulates Thai "กี" — base consonant at x=0, combining vowel also at x=0
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // ี (combining mark, same x)
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0.]);
    }

    #[test]
    fn test_force_width_base_after_combining_mark() {
        let cell_width = px(8.);
        let mut layout = make_layout(vec![glyph_at(0., 0), glyph_at(0., 3), glyph_at(8., 6)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 8.]);
    }

    #[test]
    fn test_force_width_multiple_combining_marks() {
        let cell_width = px(8.);
        // Simulates "ก้" — base + vowel + tone mark (two combining marks stacked)
        let mut layout = make_layout(vec![
            glyph_at(0., 0), // ก (base)
            glyph_at(0., 3), // vowel (combining)
            glyph_at(0., 6), // tone mark (combining)
            glyph_at(8., 9), // next base
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0., 0., 0., 8.]);
    }

    #[test]
    fn test_force_width_corrects_drifted_base_positions() {
        let cell_width = px(8.);
        // Font metrics don't perfectly match cell grid — glyphs drift >1px from cell boundary
        let mut layout = make_layout(vec![
            glyph_at(0.5, 0),  // within 1px tolerance, kept as-is
            glyph_at(10.2, 1), // >1px off from 8.0, corrected
            glyph_at(19.8, 2), // >1px off from 16.0, corrected
        ]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 8., 16.]);
    }

    #[test]
    fn test_force_width_combining_mark_after_within_tolerance_base() {
        let cell_width = px(8.);
        // Base glyph is within 1px of grid so it keeps its shaped position.
        // The combining mark must align to the base's actual position, not the grid slot.
        let mut layout = make_layout(vec![glyph_at(0.5, 0), glyph_at(0.5, 3)]);

        apply_force_width_to_layout(&mut layout, cell_width);

        let positions = glyph_x_positions(&layout);
        assert_eq!(positions, vec![0.5, 0.5]);
    }
}
