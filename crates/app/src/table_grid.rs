//! Data tables as real cells (NSTextTable) in the Rich view. Child module of `ui`.
//!
//! The document (`mail_core::html_text::RichDoc::grids`, built when `prep::grid_tables()` is on) holds each cell as its own paragraph(s) with
//! its row, column and spans; the cell text already carries links and bold. Here each cell gets an NSTextTableBlock, the columns get measured
//! widths (a minimum from the longest unbreakable word, a preferred width from the longest cell, shared out like a browser does it), number
//! columns are right aligned, and a table wider than the pane makes the text container as wide as the table, so the pane scrolls sideways
//! (the paragraphs outside tables keep the pane width with a negative tail indent).
//!
//! Findings behind the choices (prototype, branch proto/nstexttable):
//! - TextKit 1 stacks the cells after a cell holding SARA AM (U+0E33) on top of one another; the core writes it as two characters in cells.
//! - Automatic column widths split evenly and break words mid-word, so the widths are set here (fixed layout).
//! - Layout is about 50-70 microseconds per cell on the window thread, hence `GRID_MAX_CELLS` in the core.
use super::*;
use objc2::Message;
use mail_core::html_text::{Grid, RichDoc};
use objc2_app_kit::{NSTextBlock, NSTextBlockDimension, NSTextBlockLayer, NSTextBlockValueType, NSTextTable, NSTextTableBlock, NSTextTableLayoutAlgorithm};

/// Cell padding (each side) and border, in points.
const PAD: f64 = 4.0;
const BORDER: f64 = 0.5;
/// A cell is drawn its asked width plus this much (padding and a border on each side) when the asked width binds, whether it is a
/// single cell or one that spans columns, so a cell asked for `pitch - CELL_EDGE` takes exactly `pitch`. (A cell whose text is narrower than
/// the asked width shrinks to the text: the table can come out narrower than planned, never wider.)
const CELL_EDGE: f64 = 9.0;
/// Room added to every measured width: a column sized exactly to its widest cell wraps it once padding and rounding are added.
const SLACK: f64 = 4.0;
/// Thai has no spaces and breaks anywhere; keep at least this many characters of a Thai word together.
const THAI_MIN_CHARS: usize = 10;
/// One column never asks for more than this (a long text cell wraps instead).
const PREF_CAP: f64 = 360.0;
const MIN_CAP: f64 = 160.0;

/// How a table's columns fit the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// every column at its preferred width
    Natural,
    /// shared out between minimum and preferred widths
    Shrunk,
    /// even the minimums do not fit: the pane scrolls sideways
    Scroll,
}

fn has_thai(s: &str) -> bool { s.chars().any(|c| ('\u{0E00}'..='\u{0E7F}').contains(&c)) }

/// Digits with the usual number punctuation.
fn is_num(t: &str) -> bool {
    let t = t.trim();
    !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || ",.%$฿()+-–—/: ".contains(c)) && t.chars().any(|c| c.is_ascii_digit())
}

/// Column widths in points (padding and border included) from each column's minimum and preferred width, for a pane of `avail` points.
/// Returns the widths to draw with, how they fit, and the preferred widths. Pure, so it is unit tested.
pub fn share_widths(min: &[f64], pref: &[f64], avail: f64) -> (Vec<f64>, Fit, Vec<f64>) {
    let n = min.len();
    let pad = 2.0 * PAD + BORDER;
    let pref: Vec<f64> = (0..n).map(|c| pref[c].max(min[c])).collect();
    let natural: Vec<f64> = pref.iter().map(|w| w + pad).collect();
    let room = avail - pad * n as f64;
    let (sum_min, sum_pref): (f64, f64) = (min.iter().sum(), pref.iter().sum());
    if sum_pref <= room { return (natural.clone(), Fit::Natural, natural); }
    if sum_min <= room {
        let extra = room - sum_min;
        let span = (sum_pref - sum_min).max(1.0);
        return ((0..n).map(|c| min[c] + extra * (pref[c] - min[c]) / span + pad).collect(), Fit::Shrunk, natural);
    }
    // the minimums do not fit: draw every column at its preferred width and let the pane scroll
    (natural.clone(), Fit::Scroll, natural)
}

impl Controller {
    fn grid_font_at(&self, attr: &NSMutableAttributedString, at: usize, fallback: &NSFont) -> Retained<NSFont> {
        // SAFETY: a null effective-range pointer is allowed; `at` is inside the string.
        let f = unsafe { attr.attribute_atIndex_effectiveRange(NSFontAttributeName, at, std::ptr::null_mut()) };
        f.and_then(|f| f.downcast::<NSFont>().ok()).unwrap_or_else(|| fallback.retain())
    }

    fn grid_token_width(&self, text: &str, font: &NSFont) -> f64 {
        let s = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str(text));
        // SAFETY: NSFontAttributeName takes an NSFont.
        unsafe { s.addAttribute_value_range(NSFontAttributeName, font, NSRange::new(0, s.length())); }
        s.size().width
    }

    /// Style the cells of every grid of `doc` in `attr` (whose text is the header block, `head16` UTF-16 units, then `doc.text`).
    /// Returns the width the text container needs: `avail`, or more when a table has to scroll sideways.
    pub(super) fn apply_grids(&self, attr: &NSMutableAttributedString, doc: &RichDoc, head16: usize, avail: f64) -> f64 {
        if doc.grids.is_empty() { return avail; }
        let t0 = std::time::Instant::now();
        let base = self.font_for(&Style::default());
        let mut container = avail;
        let mut extents: Vec<(usize, usize)> = Vec::new();
        // byte offsets of doc.text -> UTF-16 offsets, with one forward-moving cursor (grids and their cells are in text order)
        let (mut cb, mut cu) = (0usize, 0usize);
        let mut off16 = |b: usize| -> usize { cu += doc.text[cb..b].encode_utf16().count(); cb = b; head16 + cu };
        let mut cells_done = 0usize;
        for g in &doc.grids {
            let ranges: Vec<NSRange> = g.cells.iter().map(|c| { let (a, b) = (off16(c.start), off16(c.end)); NSRange::new(a, b - a) }).collect();
            let (Some(first), Some(last)) = (ranges.first(), ranges.last()) else { continue };
            extents.push((first.location, last.location + last.length));
            let (widths, fit) = self.apply_grid(attr, g, &ranges, avail, &base);
            if fit == Fit::Scroll { container = container.max(widths.iter().sum::<f64>()); }
            cells_done += g.cells.len();
        }
        if container > avail + 0.5 { self.tail_indent_outside(attr, &extents, container - avail); }
        if std::env::var_os("MMAIL_GRID_TIMING").is_some() {
            let firsts: Vec<String> = doc.grids.iter().filter_map(|g| g.cells.first()).map(|c| doc.text[c.start..c.end].trim().chars().take(24).collect()).collect();
            println!("GRID {} table(s), {cells_done} cells styled in {:.1} ms (pane {avail:.0} pt, container {container:.0} pt), first cells {firsts:?}", doc.grids.len(), t0.elapsed().as_secs_f64() * 1000.0);
        }
        container
    }

    /// One grid: measure, choose widths, set the blocks. Returns the widths used and the fit.
    fn apply_grid(&self, attr: &NSMutableAttributedString, g: &Grid, ranges: &[NSRange], avail: f64, base: &NSFont) -> (Vec<f64>, Fit) {
        let n = g.ncols.max(1);
        let (mut min, mut pref) = (vec![0.0f64; n], vec![0.0f64; n]);
        let mut texts: Vec<String> = Vec::with_capacity(ranges.len());
        for (cell, r) in g.cells.iter().zip(ranges) {
            // the cell without its own newline
            let body = NSRange::new(r.location, r.length.saturating_sub(1));
            let text = attr.attributedSubstringFromRange(body).string().to_string();
            if cell.p.cs == 1 && cell.p.col < n && !text.is_empty() {
                let c = cell.p.col;
                pref[c] = pref[c].max((attr.attributedSubstringFromRange(body).size().width + SLACK).min(PREF_CAP));
                let font = self.grid_font_at(attr, r.location, base);
                for tok in text.split_whitespace() {
                    let probe: String = if has_thai(tok) { tok.chars().take(THAI_MIN_CHARS).collect() } else { tok.to_string() };
                    min[c] = min[c].max((self.grid_token_width(&probe, &font) + SLACK).min(MIN_CAP));
                }
            }
            texts.push(text);
        }
        let (widths, fit, _) = share_widths(&min, &pref, avail);
        // whole points: the layout floors a cell's width, so with a fractional plan the columns of one row would differ from another row's. A
        // shared-out table rounds down so it never grows past the pane; the others round up so no text is squeezed by a fraction.
        let widths: Vec<f64> = widths.iter().map(|w| if fit == Fit::Shrunk { w.floor() } else { w.ceil() }).collect();
        if std::env::var_os("MMAIL_GRID_TIMING").is_some() { println!("GRID planned widths (column pitch): {:?} fit {fit:?}, sum {:.1}", widths.iter().map(|w| (w * 10.0).round() / 10.0).collect::<Vec<_>>(), widths.iter().sum::<f64>()); }
        // number columns: at least 60% of the filled body cells are numbers
        let numeric: Vec<bool> = (0..n).map(|c| {
            let col: Vec<&str> = g.cells.iter().zip(&texts).filter(|(x, _)| x.p.col == c && x.p.cs == 1 && x.p.row >= g.header_rows).map(|(_, t)| t.as_str()).filter(|t| !t.trim().is_empty()).collect();
            col.len() >= 2 && col.iter().filter(|t| is_num(t)).count() * 100 >= col.len() * 60
        }).collect();

        let table = NSTextTable::new();
        table.setNumberOfColumns(n);
        table.setLayoutAlgorithm(NSTextTableLayoutAlgorithm::FixedLayoutAlgorithm);
        table.setCollapsesBorders(true);
        for (cell, r) in g.cells.iter().zip(ranges) {
            let p = cell.p;
            if p.col >= n { continue; }
            // Every cell, spanning or not, is asked for its covered columns' pitch less CELL_EDGE. A spanning cell must have a width of its own
            // (without one it is sized by its text and the row shifts), and the pitches are whole points so the layout's rounding cannot make
            // a row's columns differ from another's.
            let block = {
                let b = NSTextTableBlock::initWithTable_startingRow_rowSpan_startingColumn_columnSpan(NSTextTableBlock::alloc(), &table, p.row as isize, p.rs as isize, p.col as isize, p.cs as isize);
                let covered: f64 = widths[p.col..(p.col + p.cs).min(n)].iter().sum();
                let content = covered - CELL_EDGE;
                b.setValue_type_forDimension(content.max(1.0), NSTextBlockValueType::AbsoluteValueType, NSTextBlockDimension::Width);
                b.setWidth_type_forLayer(BORDER, NSTextBlockValueType::AbsoluteValueType, NSTextBlockLayer::Border);
                b.setWidth_type_forLayer(PAD, NSTextBlockValueType::AbsoluteValueType, NSTextBlockLayer::Padding);
                b.setBorderColor(Some(&NSColor::separatorColor()));
                if p.row < g.header_rows { b.setBackgroundColor(Some(&NSColor::quaternaryLabelColor())); }
                b
            };
            let block: Retained<NSTextBlock> = Retained::into_super(block);
            let ps = self.para();
            ps.setTextBlocks(&NSArray::from_retained_slice(&[block]));
            if numeric[p.col] && p.cs == 1 { ps.setAlignment(NSTextAlignment::Right); }
            // SAFETY: NSParagraphStyleAttributeName takes an NSParagraphStyle.
            unsafe { attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, *r); }
        }
        (widths, fit)
    }

    /// Paragraphs outside the tables keep the pane width when the text container is wider: a negative tail indent pulls their right
    /// edge back. Existing indents (lists, quotes, open cards) are kept.
    fn tail_indent_outside(&self, attr: &NSMutableAttributedString, extents: &[(usize, usize)], extra: f64) {
        let total = attr.length();
        let mut gaps: Vec<(usize, usize)> = Vec::with_capacity(extents.len() + 1);
        let mut pos = 0usize;
        for &(s, e) in extents { if s > pos { gaps.push((pos, s)); } pos = pos.max(e); }
        if pos < total { gaps.push((pos, total)); }
        for (from, to) in gaps {
            let mut at = from;
            while at < to {
                let pr = attr.string().paragraphRangeForRange(NSRange::new(at, 0));
                let end = (pr.location + pr.length).max(at + 1);
                // SAFETY: the effective range pointer may be null; `at` is inside the string.
                let old = unsafe { attr.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, at, std::ptr::null_mut()) };
                let ps: Retained<NSMutableParagraphStyle> = match old.as_ref().and_then(|p| p.downcast_ref::<NSParagraphStyle>()) {
                    Some(o) => o.mutableCopy(),
                    None => self.para(),
                };
                ps.setTailIndent(-extra);
                // SAFETY: NSParagraphStyleAttributeName takes an NSParagraphStyle.
                unsafe { attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, NSRange::new(pr.location, end - pr.location)); }
                at = end;
            }
        }
    }

    /// Make the Rich text container `container` points wide (a table scrolls sideways) or back to the pane width. Cheap when nothing changes.
    pub(super) fn set_rich_width(&self, tv: &NSTextView, container: f64, avail: f64) {
        let wide = container > avail + 0.5;
        let (Some(sc), Some(cont)) = (self.ivars().rich_scroll.get(), unsafe { tv.textContainer() }) else { return };
        if !wide && !self.ivars().rich_wide.get() { return; }
        // SAFETY: the scroll view, text view and container belong to the Rich pane.
        unsafe {
            let inset = tv.textContainerInset().width;
            if wide {
                sc.setHasHorizontalScroller(true);
                cont.setWidthTracksTextView(false);
                cont.setContainerSize(NSSize::new(container, 1.0e7));
                tv.setHorizontallyResizable(true);
                tv.setMaxSize(NSSize::new(1.0e7, 1.0e7));
                tv.setFrameSize(NSSize::new(container + 2.0 * inset, tv.frame().size.height));
            } else {
                sc.setHasHorizontalScroller(false);
                tv.setHorizontallyResizable(false);
                cont.setWidthTracksTextView(true);
                let w = sc.contentSize().width;
                tv.setFrameSize(NSSize::new(w, tv.frame().size.height));
                cont.setContainerSize(NSSize::new((w - 2.0 * inset).max(1.0), 1.0e7));
            }
        }
        self.ivars().rich_wide.set(wide);
    }

    // ---- for the self-tests

    /// Every paragraph of the Rich text that is a table cell: (row, row span, column, column span, UTF-16 start of the paragraph).
    pub fn rich_cells_for_test(&self) -> Vec<(isize, isize, isize, isize, usize)> {
        let Some(tv) = self.ivars().rich.get() else { return vec![] };
        // SAFETY: the storage belongs to the view; ranges come from the string itself.
        let Some(st) = (unsafe { tv.textStorage() }) else { return vec![] };
        let mut out = Vec::new();
        let mut at = 0usize;
        while at < st.length() {
            let pr = st.string().paragraphRangeForRange(NSRange::new(at, 0));
            // SAFETY: a null effective-range pointer is allowed; `at` is inside the string.
            let ps = unsafe { st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, at, std::ptr::null_mut()) };
            if let Some(b) = ps.as_ref().and_then(|p| p.downcast_ref::<NSParagraphStyle>()).and_then(|p| p.textBlocks().firstObject()) {
                if let Some(c) = b.downcast_ref::<NSTextTableBlock>() { out.push((c.startingRow(), c.rowSpan(), c.startingColumn(), c.columnSpan(), at)); }
            }
            at = (pr.location + pr.length).max(at + 1);
        }
        out
    }

    /// Rows of table cells whose cells the text layout drew on top of one another (the first glyph of a later column not to the right
    /// of the one before): the SARA AM problem. 0 is right.
    pub fn rich_stacked_rows_for_test(&self) -> usize {
        let Some(tv) = self.ivars().rich.get() else { return 0 };
        let mut by_row: std::collections::BTreeMap<isize, Vec<(isize, usize)>> = Default::default();
        for (r, _, c, _, at) in self.rich_cells_for_test() { by_row.entry(r).or_default().push((c, at)); }
        // SAFETY: the layout manager and container belong to this view; the offsets are inside the text.
        unsafe {
            let (Some(lm), Some(cont)) = (tv.layoutManager(), tv.textContainer()) else { return 0 };
            lm.ensureLayoutForTextContainer(&cont);
            by_row.values_mut().filter(|cells| {
                let mut cells: Vec<(isize, usize)> = cells.to_vec();
                cells.sort();
                let xs: Vec<f64> = cells.iter().map(|&(_, at)| {
                    let g = lm.glyphIndexForCharacterAtIndex(at);
                    lm.lineFragmentRectForGlyphAtIndex_effectiveRange(g, std::ptr::null_mut()).origin.x + lm.locationForGlyphAtIndex(g).x
                }).collect();
                xs.windows(2).any(|w| w[1] <= w[0])
            }).count()
        }
    }

    /// Left edge and width of every table cell as the layout drew it: (row, column, column span, x, width).
    pub fn rich_cell_rects_for_test(&self) -> Vec<(isize, isize, isize, f64, f64)> {
        let Some(tv) = self.ivars().rich.get() else { return vec![] };
        let mut out = Vec::new();
        // SAFETY: the layout manager, container and storage belong to this view; offsets come from the string itself.
        unsafe {
            let (Some(lm), Some(cont), Some(st)) = (tv.layoutManager(), tv.textContainer(), tv.textStorage()) else { return out };
            lm.ensureLayoutForTextContainer(&cont);
            let mut at = 0usize;
            while at < st.length() {
                let pr = st.string().paragraphRangeForRange(NSRange::new(at, 0));
                let ps = st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, at, std::ptr::null_mut());
                if let Some(b) = ps.as_ref().and_then(|p| p.downcast_ref::<NSParagraphStyle>()).and_then(|p| p.textBlocks().firstObject()) {
                    if let Some(c) = b.downcast_ref::<NSTextTableBlock>() {
                        let g = lm.glyphIndexForCharacterAtIndex(at);
                        let r = lm.layoutRectForTextBlock_atIndex_effectiveRange(&b, g, std::ptr::null_mut());
                        out.push((c.startingRow(), c.startingColumn(), c.columnSpan(), r.origin.x, r.size.width));
                    }
                }
                at = (pr.location + pr.length).max(at + 1);
            }
        }
        out
    }

    /// (alignment as an integer, tail indent) of the paragraph holding `needle` in the Rich view.
    pub fn rich_para_for_test(&self, needle: &str) -> Option<(isize, f64)> {
        let st = unsafe { self.ivars().rich.get()?.textStorage() }?;
        let i = self.rich_index_of(needle)?;
        // SAFETY: a null effective-range pointer is allowed; `i` is inside the string.
        let obj = unsafe { st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, i, std::ptr::null_mut()) }?;
        let ps = obj.downcast_ref::<NSParagraphStyle>()?;
        Some((ps.alignment().0, ps.tailIndent()))
    }

    /// Is `needle` in the Rich view a link?
    pub fn rich_link_at_for_test(&self, needle: &str) -> bool {
        let Some(st) = (unsafe { self.ivars().rich.get().and_then(|t| t.textStorage()) }) else { return false };
        let Some(i) = self.rich_index_of(needle) else { return false };
        // SAFETY: a null effective-range pointer is allowed; `i` is inside the string.
        unsafe { st.attribute_atIndex_effectiveRange(NSLinkAttributeName, i, std::ptr::null_mut()) }.is_some()
    }

    /// (text container width, does it follow the view's width, horizontal scroller on) of the Rich view.
    pub fn rich_width_for_test(&self) -> Option<(f64, bool, bool)> {
        let tv = self.ivars().rich.get()?;
        let sc = self.ivars().rich_scroll.get()?;
        // SAFETY: the container belongs to the view.
        let cont = unsafe { tv.textContainer() }?;
        Some((cont.containerSize().width, cont.widthTracksTextView(), sc.hasHorizontalScroller()))
    }

    /// The width the Rich text may use for ordinary text (the pane minus the insets), for comparing with the above.
    pub fn rich_pane_width_for_test(&self) -> f64 { self.ivars().rich.get().map_or(0.0, |t| self.text_avail_width(t)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_that_fit_keep_their_preferred_width() {
        let (w, fit, _) = share_widths(&[30.0, 30.0], &[60.0, 80.0], 400.0);
        assert_eq!(fit, Fit::Natural);
        assert_eq!(w, vec![60.0 + 8.5, 80.0 + 8.5]);
    }

    #[test]
    fn a_table_too_wide_for_its_preferred_widths_is_shared_out_above_the_minimums_and_fills_the_pane() {
        let (min, pref) = ([40.0, 40.0, 40.0], [100.0, 200.0, 100.0]);
        let (w, fit, _) = share_widths(&min, &pref, 300.0);
        assert_eq!(fit, Fit::Shrunk);
        assert!(w.iter().zip(&min).all(|(w, m)| *w >= m + 8.5 - 1e-9), "never below a minimum: {w:?}");
        assert!((w.iter().sum::<f64>() - 300.0).abs() < 1e-6, "fills the pane: {w:?}");
        assert!(w[1] > w[0] && w[1] > w[2], "the wider column gets more: {w:?}");
    }

    #[test]
    fn when_even_the_minimums_do_not_fit_the_columns_keep_their_preferred_widths_and_the_pane_scrolls() {
        let (w, fit, natural) = share_widths(&[100.0; 6], &[150.0; 6], 400.0);
        assert_eq!(fit, Fit::Scroll);
        assert_eq!(w, natural);
        assert!(w.iter().sum::<f64>() > 400.0);
    }

    #[test]
    fn number_columns_are_recognised() {
        for t in ["1,250", "33.3%", "(12.00)", "-5", "24/01/2020", "09:30"] { assert!(is_num(t), "{t}"); }
        for t in ["", "abc", "A421", "-", "n/a"] { assert!(!is_num(t), "{t}"); }
    }
}
