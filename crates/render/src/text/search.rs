//! Literal search in normalized page text, retaining the original glyph owners.
//!
//! The page text is read as one string, with spans mapping its bytes back to the glyphs they came
//! from. Words and lines are separated by one space, except where a line of Chinese or Japanese
//! runs on to the next: a break between two such characters is no word break, so it reads as
//! nothing and "検知機構" is found when the line ends after "検知". A Latin compatibility ligature
//! (U+FB00–U+FB06) reads as its letters in the page and in the query, so "office" finds
//! "o\u{FB03}ce". A word divided by a hyphen at the end of a line is also found whole: where a
//! line ends in a hyphen between two letters, the text is searched a second time without the
//! hyphen and the line break ("example" finds "exam-" + "ple") and a third time with the hyphen
//! but without the break ("exam-ple"). A hit in any reading counts; where hits from different
//! readings overlap, the one that starts first is kept (the longer on a tie). A soft hyphen needs
//! no second reading: it draws nothing, and a line that ends in one always runs on.
use super::device::ligature_str;
use super::{PageText, fold_char};
use std::ops::Range;

/// How a line ending in a hyphen between two letters is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hyphen {
    /// As written: the hyphen, then a line break (a space).
    Written,
    /// One word: neither the hyphen nor the break.
    Joined,
    /// A hyphenated compound: the hyphen, but no break.
    Kept,
}

/// The characters from `byte` on in the haystack came from `start..end`: one glyph of a page, or
/// the bytes of one character of a string.
#[derive(Clone, Copy)]
struct Span {
    byte: usize,
    start: usize,
    end: usize,
}

/// Text as search reads it, reused across the readings of a page.
#[derive(Default)]
struct ReadingBuf {
    haystack: String,
    spans: Vec<Span>,
    /// The haystack offsets of the characters that come right after a skipped ZERO WIDTH SPACE, in
    /// order. It draws nothing, but it is a word boundary (UAX #29 breaks on both sides of it),
    /// which Thai and Khmer write between words with no visible gap, so whole-word search still
    /// sees two words there.
    zws_bytes: Vec<usize>,
    pending_zws: bool,
    /// The last character pushed other than a variation selector, kept as characters are pushed so
    /// a long run of selectors costs no rescan.
    last_base: Option<char>,
}

impl ReadingBuf {
    fn clear(&mut self) {
        self.haystack.clear();
        self.spans.clear();
        self.zws_bytes.clear();
        self.pending_zws = false;
        self.last_base = None;
    }

    fn push_span(&mut self, byte: usize, start: usize, end: usize) {
        if self.spans.last().is_none_or(|last| (last.start, last.end) != (start, end)) {
            self.spans.push(Span { byte, start, end });
        }
    }

    /// Push `c` from `start..end`: an invisible character is skipped, and whitespace is one space.
    fn push_char(&mut self, c: char, start: usize, end: usize) {
        if is_invisible(c) {
            self.pending_zws |= c == '\u{200B}';
            return;
        }
        let c = if c.is_whitespace() { ' ' } else { c };
        if c != ' ' || !self.haystack.ends_with(' ') {
            let byte = self.haystack.len();
            self.push_span(byte, start, end);
            self.haystack.push(c);
            if !is_variation_selector(c) {
                self.last_base = Some(c);
            }
            if self.pending_zws && c != ' ' {
                self.zws_bytes.push(byte);
            }
            self.pending_zws = false;
        }
    }

    /// A word gap before glyph `owner`.
    fn push_space(&mut self, owner: usize) {
        if !self.haystack.is_empty() && !self.haystack.ends_with(' ') {
            let byte = self.haystack.len();
            self.push_span(byte, owner, owner.saturating_add(1));
            self.haystack.push(' ');
            self.last_base = Some(' ');
            self.pending_zws = false;
        }
    }
}

/// `c` as search reads it, passed to `push`: a compatibility ligature as its letters, anything
/// else folded with [`super::fold_case`] unless `sensitive`.
fn fold(c: char, sensitive: bool, mut push: impl FnMut(char)) {
    match ligature_str(c) {
        Some(letters) => letters.chars().for_each(push),
        None if sensitive => push(c),
        None => fold_char(c).for_each(push),
    }
}

/// The query read as page text is, without the spaces at its ends.
fn normalize_query(query: &str, sensitive: bool) -> String {
    let mut buf = ReadingBuf::default();
    for c in query.chars() {
        fold(c, sensitive, |c| buf.push_char(c, 0, 0));
    }
    buf.haystack.trim_matches(' ').to_owned()
}

/// A visible hyphen that can divide a word at a line end: HYPHEN-MINUS and HYPHEN. A SOFT HYPHEN
/// (ISO 32000-2 §14.8.2.3) is invisible instead: find skips it, and a line that ends in one runs on.
fn is_hyphen(c: char) -> bool {
    matches!(c, '-' | '\u{2010}')
}

/// Whether a line break separates glyph `i` from the glyph before it.
fn breaks_before(page: &PageText, i: usize) -> bool {
    i.checked_sub(1).and_then(|previous| page.line_of.get(previous)).zip(page.line_of.get(i)).is_some_and(|(a, b)| a != b)
}

pub(super) fn find(page: &PageText, query: &str, sensitive: bool, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = normalize_query(query, sensitive);
    if needle.is_empty() {
        return Vec::new();
    }
    let divided: Vec<bool> = (0..page.glyphs.len()).map(|i| divides(page, i)).collect();
    let readings: &[Hyphen] = if divided.contains(&true) { &[Hyphen::Written, Hyphen::Joined, Hyphen::Kept] } else { &[Hyphen::Written] };
    let prefix = prefix_table(needle.as_bytes());
    let mut buf = ReadingBuf::default();
    let mut hits: Vec<(Range<usize>, usize)> = Vec::new();
    for (r, &reading) in readings.iter().enumerate() {
        fill_reading(page, &divided, reading, sensitive, &mut buf);
        let found = search(&buf, needle.as_bytes(), &prefix, whole_words, limit);
        hits.extend(found.into_iter().map(|hit| (hit, r)));
    }
    if readings.len() == 1 {
        return hits.into_iter().map(|(hit, _)| hit).collect();
    }
    // Each reading's hits are in order and apart in its characters, though two can share a glyph
    // ("f" twice in an "ffi" glyph); they are all kept. Across readings, the earliest start wins
    // (the longer on a tie): a hit is left out where it overlaps one kept from another reading.
    // The sort is stable, so the earlier reading wins an exact tie.
    hits.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));
    // The furthest end of the hits kept from each reading. Hits come in order of start, so one
    // overlaps an earlier kept hit exactly when it starts before that hit's end.
    let mut ends = [0usize; 3];
    let mut kept: Vec<Range<usize>> = Vec::new();
    for (hit, r) in hits {
        if ends.iter().enumerate().all(|(other, &end)| other == r || hit.start >= end) {
            if let Some(end) = ends.get_mut(r) {
                *end = (*end).max(hit.end);
            }
            kept.push(hit);
            if kept.len() == limit {
                break;
            }
        }
    }
    kept
}

/// [`super::find_in_text`]: the same search over a string (find and replace matches a paragraph's
/// text with it), as the byte ranges of the characters each hit covers. Hyphenated line ends do
/// not arise in a string, so there is the one reading.
pub(super) fn find_in_text(text: &str, query: &str, sensitive: bool, whole_words: bool, limit: usize) -> Vec<Range<usize>> {
    if limit == 0 {
        return Vec::new();
    }
    let needle = normalize_query(query, sensitive);
    if needle.is_empty() {
        return Vec::new();
    }
    let mut buf = ReadingBuf::default();
    for (at, c) in text.char_indices() {
        let end = at.saturating_add(c.len_utf8());
        fold(c, sensitive, |c| buf.push_char(c, at, end));
    }
    search(&buf, needle.as_bytes(), &prefix_table(needle.as_bytes()), whole_words, limit)
}

/// KMP reuses a matched prefix instead of comparing a long query again at every position, so a
/// search stays linear however many candidates whole-word search turns down.
fn prefix_table(needle: &[u8]) -> Vec<usize> {
    let mut prefix = vec![0; needle.len()];
    let mut matched = 0;
    for (i, &b) in needle.iter().enumerate().skip(1) {
        matched = advance(needle, &prefix, matched, b);
        if let Some(slot) = prefix.get_mut(i) {
            *slot = matched;
        }
    }
    prefix
}

/// Extend a prefix, falling back through strictly shorter proper prefixes on a mismatch.
fn advance(needle: &[u8], prefix: &[usize], mut matched: usize, b: u8) -> usize {
    while matched > 0 && needle.get(matched) != Some(&b) {
        matched = prefix.get(matched - 1).copied().unwrap_or_default();
    }
    if needle.get(matched) == Some(&b) { matched.saturating_add(1) } else { 0 }
}

/// Whether glyph `i` ends its line with a hyphen that follows a letter of its word, and the next
/// line starts with a letter. The invisible characters find skips are passed over on both sides.
/// Folding changes neither a hyphen nor a letter, so this reads the glyphs as written.
fn divides(page: &PageText, i: usize) -> bool {
    let text = |k: usize| page.glyphs.get(k).map(|g| page.glyph_text(g));
    let Some(own) = text(i) else { return false };
    let mut back = own.chars().rev().filter(|&c| !is_invisible(c));
    if !back.next().is_some_and(is_hyphen) {
        return false;
    }
    let before = match back.next() {
        Some(c) => Some(c),
        // A hyphen glyph of its own: the letter is the end of the glyph before, on its line with no word gap.
        None if !page.space_before.get(i).copied().unwrap_or(false) && !breaks_before(page, i) => {
            i.checked_sub(1).and_then(text).and_then(|t| t.chars().rev().find(|&c| !is_invisible(c)))
        }
        None => None,
    };
    let Some(next) = i.checked_add(1) else { return false };
    before.is_some_and(char::is_alphabetic)
        && breaks_before(page, next)
        && text(next).and_then(|t| t.chars().find(|&c| !is_invisible(c))).is_some_and(char::is_alphabetic)
}

/// Fill `buf` with the page's text in one `reading`, each character owned by the glyph it came from.
fn fill_reading(page: &PageText, divided: &[bool], reading: Hyphen, sensitive: bool, buf: &mut ReadingBuf) {
    buf.clear();
    buf.haystack.reserve(page.text.len());
    for (i, g) in page.glyphs.iter().enumerate() {
        let text = page.glyph_text(g);
        let line_break = breaks_before(page, i);
        // A soft hyphen marks where a word may be divided at a line end (ISO 32000-2 §14.8.2.3), so
        // a line that ends in one runs on to the next with no word break between them.
        // Other invisible characters after the soft hyphen don't hide it.
        let soft_break = line_break && last_kept(page, i) == Some('\u{AD}');
        // So does a line of Chinese or Japanese that runs on to the next. The characters on both
        // sides of the break are the visible ones: invisible characters are skipped below, and a
        // variation selector after the last one only picks its glyph.
        let joined = line_break && buf.last_base.is_some_and(unspaced) && first_visible(page, i).is_some_and(unspaced) && wraps(page, i);
        // And, in the readings that join it, a line that ends in a visible hyphen between letters.
        let after_divide = reading != Hyphen::Written && i.checked_sub(1).and_then(|p| divided.get(p)).copied().unwrap_or(false);
        let gap = page.space_before.get(i).copied().unwrap_or(false) || (line_break && !(joined || soft_break || after_divide));
        if i > 0 && gap {
            buf.push_space(i);
        }
        // The divided glyph's hyphen is its last visible character, left out of the joined reading.
        let dropped = if reading == Hyphen::Joined && divided.get(i).copied().unwrap_or(false) {
            text.char_indices().rev().find(|&(_, c)| !is_invisible(c)).map(|(at, _)| at)
        } else {
            None
        };
        let end = i.saturating_add(1);
        for (at, c) in text.char_indices() {
            if Some(at) != dropped {
                fold(c, sensitive, |c| buf.push_char(c, i, end));
            }
        }
    }
}

/// Non-overlapping hits of `needle` (with its KMP `prefix` table) in `buf`, mapped back through
/// its spans.
fn search(buf: &ReadingBuf, needle: &[u8], prefix: &[usize], whole_words: bool, limit: usize) -> Vec<Range<usize>> {
    let haystack = buf.haystack.as_str();
    // A neighbour bounds a word only in a script that puts spaces between words. Han, kana, Thai
    // and the like run their words together, so a character of theirs next to the match is no
    // reason to reject it: Acrobat finds 台北 inside 台北市 with Whole words only on. Digits still
    // bound, in any script: ๑ is not a whole word inside the number ๑๒.
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() && (c.is_numeric() || !unspaced_script(c)));
    // A skipped zero width space before the first character or after the last is a boundary.
    let after_break = |byte: usize| buf.zws_bytes.binary_search(&byte).is_ok();
    let mut matched = 0;
    let mut hits = Vec::new();
    for (i, &b) in haystack.as_bytes().iter().enumerate() {
        matched = advance(needle, prefix, matched, b);
        if matched != needle.len() {
            continue;
        }
        let end = i.saturating_add(1);
        let start = end.saturating_sub(needle.len());
        let bounded = !whole_words
            || ((after_break(start) || !word(haystack.get(..start).and_then(|s| s.chars().next_back())))
                && (after_break(end) || !word(haystack.get(end..).and_then(|s| s.chars().next()))));
        if bounded {
            if let Some(range) = map_byte_range(&buf.spans, start, end) {
                hits.push(range);
                if hits.len() == limit {
                    break;
                }
            }
            // Only accepted hits consume their full span: literal search is non-overlapping.
            matched = 0;
        } else {
            // A word-boundary rejection must still allow an overlapping later candidate.
            matched = prefix.last().copied().unwrap_or_default();
        }
    }
    hits
}

/// The owners of haystack bytes `start..end`.
fn map_byte_range(spans: &[Span], start: usize, end: usize) -> Option<Range<usize>> {
    let first = spans.partition_point(|s| s.byte <= start).checked_sub(1)?;
    let last = spans.partition_point(|s| s.byte < end).checked_sub(1)?;
    Some(spans.get(first)?.start..spans.get(last)?.end)
}

/// A character that draws nothing inside a word and only tells layout where a line may break or
/// letters may join: SOFT HYPHEN, ZERO WIDTH SPACE, ZERO WIDTH NON-JOINER and JOINER, WORD JOINER
/// and ZERO WIDTH NO-BREAK SPACE. All six are Unicode default-ignorable format characters, so
/// find skips them in the page text and in the query alike: "Mitarbeiterinnen" matches a word
/// stored with soft hyphens. A visible word gap is its own space in the page text, so skipping a
/// zero width space next to one still keeps the two words apart.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{00AD}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{2060}' | '\u{FEFF}')
}

/// A variation selector (VS1-VS16 and VS17-VS256): it picks a variant glyph of the character
/// before it and is no character of its own.
fn is_variation_selector(c: char) -> bool {
    matches!(c as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

/// The last character before glyph `i` on the line that glyph `i - 1` ends, other than the
/// invisible characters find skips; a soft hyphen counts, since it marks a divided word. Looks
/// back no further than that line's start, so each line is read once.
fn last_kept(page: &PageText, i: usize) -> Option<char> {
    let end = i.checked_sub(1)?;
    let line = page.line_of.get(end)?;
    (0..=end)
        .rev()
        .take_while(|&k| page.line_of.get(k) == Some(line))
        .filter_map(|k| page.glyphs.get(k))
        .flat_map(|g| page.glyph_text(g).chars().rev())
        .find(|&c| c == '\u{AD}' || !is_invisible(c))
}

/// Whether `c` is set solid, with no spaces between words, in text that a line break may divide
/// anywhere: East Asian Width Wide, Fullwidth or Halfwidth (Unicode Standard Annex #11) Han,
/// kana, bopomofo, CJK symbols and punctuation and fullwidth forms other than Latin letters and
/// digits. Hangul is left out: Korean separates its words with spaces, so a line end there is a
/// word break. A line break between two such characters is the CSS segment-break rule's case for removing the break, not turning
/// it into a space (CSS Text Module, segment break transformation).
fn unspaced(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FFF // CJK radicals, Kangxi radicals, ideographic description characters
        | 0x3001..=0x303E // CJK symbols and punctuation (U+3000 is a space; U+303F is narrow)
        | 0x3041..=0x30FF // Hiragana, Katakana
        | 0x3105..=0x312F // Bopomofo
        | 0x3190..=0x31FF // Kanbun, Bopomofo extended, CJK strokes, Katakana phonetic extensions
        | 0x3200..=0x4DBF // Enclosed CJK letters, CJK compatibility, Han extension A
        | 0x4E00..=0x9FFF // Han
        | 0xF900..=0xFAFF // CJK compatibility ideographs
        | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F // vertical, compatibility and small forms
        // Fullwidth forms, less the fullwidth digits and Latin letters (U+FF10-U+FF19, U+FF21-U+FF3A,
        // U+FF41-U+FF5A): those are Latin text set wide, whose words still end at a line end.
        | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF60 | 0xFFE0..=0xFFE6
        | 0xFF61..=0xFF9F // halfwidth CJK punctuation and Katakana (not halfwidth Hangul)
        | 0x16FE0..=0x16FFF | 0x1AFF0..=0x1B2FF // ideographic symbols, kana supplements and extensions
        | 0x20000..=0x3FFFD // Han extensions B and later, compatibility supplement
    ) && !matches!(c as u32, 0x3200..=0x321E | 0x3260..=0x327E) // parenthesised and circled Hangul
}

/// Whether glyph `i` starts the line that the text of glyph `i - 1` runs on to: both run the same
/// way, it sits past that glyph across the lines, by more than half the glyph's line height and
/// at most three, and starts no further along the line than half a line height past it, as a
/// wrapped line does (a line of one character starts level with the one before). Text set side by
/// side on one line (table cells, labels), a cell set lower and further along the row, a column
/// that starts back at the top, a block further down the page and a flow in another direction
/// keep their word break.
fn wraps(page: &PageText, i: usize) -> bool {
    // Measured on the glyphs that own the visible characters either side of the break: an
    // invisible glyph or a variation selector of its own (drawn with no height) says nothing about
    // the lines. Each search stays within one line.
    let Some(end) = i.checked_sub(1) else { return false };
    let visible = |k: &usize| page.glyphs.get(*k).is_some_and(|g| page.glyph_text(g).chars().any(|c| !is_invisible(c) && !is_variation_selector(c)));
    let same_line = |k: &usize, of: usize| page.line_of.get(*k).is_some() && page.line_of.get(*k) == page.line_of.get(of);
    let before = (0..=end).rev().take_while(|k| same_line(k, end)).find(visible).unwrap_or(end);
    let after = (i..page.glyphs.len()).take_while(|k| same_line(k, i)).find(visible).unwrap_or(i);
    let Some((before, after)) = page.glyphs.get(before).zip(page.glyphs.get(after)) else { return false };
    // Unit directions: the same flow has a dot product of 1.
    let same_flow = before.direction[0] * after.direction[0] + before.direction[1] * after.direction[1] > 0.99;
    let centre = |q: &[[f32; 2]; 4]| [q.iter().map(|p| p[0]).sum::<f32>() / 4.0, q.iter().map(|p| p[1]).sum::<f32>() / 4.0];
    let (a, b) = (centre(&before.quad), centre(&after.quad));
    // Towards the next line: the writing direction turned a quarter clockwise in y-down view space.
    let [dx, dy] = before.direction;
    let across = (b[0] - a[0]) * -dy + (b[1] - a[1]) * dx;
    let along = (b[0] - a[0]) * dx + (b[1] - a[1]) * dy;
    let [near, far] = [before.quad[0], before.quad[3]];
    let height = (near[0] - far[0]).hypot(near[1] - far[1]);
    // NaN compares false: no join.
    same_flow && across > height * 0.5 && across <= height * 3.0 && along < height * 0.5
}

/// The first visible character on the line that glyph `i` starts, skipping the invisible characters
/// that find drops, so a line that opens with a zero width character still joins on its first letter.
fn first_visible(page: &PageText, i: usize) -> Option<char> {
    let line = page.line_of.get(i)?;
    page.glyphs
        .iter()
        .zip(&page.line_of)
        .skip(i)
        .take_while(|(_, l)| *l == line)
        .flat_map(|(g, _)| page.glyph_text(g).chars())
        .find(|&c| !is_invisible(c))
}

/// Whether `c` is a letter of a script written without spaces between words (CJK ideographs,
/// kana, bopomofo, Thai, Lao, Myanmar, Khmer, Tibetan), so that a whole-word search cannot take a
/// neighbouring letter as a word boundary.
fn unspaced_script(c: char) -> bool {
    matches!(
        u32::from(c),
        0x0E00..=0x0EFF      // Thai, Lao
        | 0x0F00..=0x0FFF    // Tibetan
        | 0x1000..=0x109F    // Myanmar
        | 0x1780..=0x17FF    // Khmer
        | 0x2E80..=0x2FDF    // CJK and Kangxi radicals
        | 0x3005..=0x3007    // 々 〆 〇
        | 0x3031..=0x3035    // vertical kana repeat marks
        | 0x303B..=0x303C    // 〻 〼
        | 0x3040..=0x30FF    // hiragana, katakana
        | 0x3100..=0x312F    // bopomofo
        | 0x31A0..=0x31BF    // bopomofo extended
        | 0x31F0..=0x31FF    // katakana phonetic extensions
        | 0x3400..=0x4DBF    // CJK extension A
        | 0x4E00..=0x9FFF    // CJK unified ideographs
        | 0xA9E0..=0xA9FF    // Myanmar extended-B
        | 0xAA60..=0xAA7F    // Myanmar extended-A
        | 0xF900..=0xFAFF    // CJK compatibility ideographs
        | 0xFF66..=0xFF9F    // halfwidth katakana
        | 0x1AFF0..=0x1B16F  // kana extended-B, kana supplement, kana extended-A, small kana
        // The supplementary and tertiary ideographic planes, all CJK ideographs (extensions B
        // to J, compatibility supplement).
        | 0x20000..=0x3FFFF
    )
}
