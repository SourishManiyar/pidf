//! Differential test of text extraction and search (F-04b): what every page of the committed text
//! fixtures extracts (each glyph's text, boxes, direction, line and word gap, in reading order) and
//! what search finds on it (glyph ranges and their highlight rectangles, for a set of queries in
//! each find mode, and through `find_in_text` and `find_with`), folded into one digest per page.
//! The same is done for synthetic pages of right-to-left, Chinese and Japanese, Thai, combining
//! diacritics, ligatures, case folding and line-end hyphens. `text_digests_golden.rs` holds the
//! digests the code before the page-text arena gave (generated at bef33c7f5, the commit before
//! it); the arena must give the very same.
//!
//! `PIDF_WRITE_TEXT_DIGESTS=1 cargo test -p pidf-render --test it text_digests` writes the
//! golden file again from the current code.

use pidf_render::{PageRenderer, PageText, RenderConfig, RenderRequest, RequestKind};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[path = "text_digests_golden.rs"]
mod golden;

/// The text of glyph `i` of `page`.
fn glyph_str(page: &PageText, i: usize) -> &str {
    page.glyphs.get(i).map_or("", |g| page.glyph_text(g))
}

/// A page laid out from glyphs `(text, rect)`, one horizontal glyph each.
fn laid_out_page(glyphs: Vec<(String, [f32; 4])>) -> PageText {
    let mut page = PageText::default();
    for (text, [x0, y0, x1, y1]) in glyphs {
        page.push_glyph(&text, [x0, y0, x1, y1], [[x0, y1], [x1, y1], [x1, y0], [x0, y0]], [1.0, 0.0], 0, false);
    }
    pidf_render::text::layout(&page)
}

struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes.iter().chain((bytes.len() as u64).to_le_bytes().iter()) {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn num(&mut self, n: u64) {
        self.bytes(&n.to_le_bytes());
    }
    fn floats(&mut self, values: impl IntoIterator<Item = f32>) {
        for v in values {
            self.bytes(&v.to_bits().to_le_bytes());
        }
    }
    fn ranges(&mut self, page: &PageText, ranges: &[std::ops::Range<usize>]) {
        self.num(ranges.len() as u64);
        for r in ranges {
            self.num(r.start as u64);
            self.num(r.end as u64);
            for rect in page.line_rects(r.clone()) {
                self.floats(rect);
            }
        }
    }
}

const FIXED_QUERIES: &[&str] = &[
    "fi",
    "ff",
    "ffi",
    "fl",
    "the",
    "The",
    "THE",
    "-",
    "tion",
    "e",
    "of the",
    "a",
    "ing",
    "office",
    "example",
    "İstanbul",
    "istanbul",
    "σ",
    "Σ",
    "café",
    "naïve",
    "שלום",
    "مرحبا",
    "検知機構",
    "検知 機構",
    "สวัสดี",
    "ครับ",
    "cooperate",
    "co-operate",
    "123",
    "١٢٣",
    "  spaced  ",
    "\u{200B}",
];

/// The digest of what `page` extracts and what search finds on it.
fn digest(page: &PageText) -> u64 {
    let mut h = Fnv::new();
    h.num(page.glyphs.len() as u64);
    h.num(u64::from(page.truncated));
    for (i, g) in page.glyphs.iter().enumerate() {
        h.str(glyph_str(page, i));
        h.floats(g.rect);
        h.floats(g.quad.iter().flatten().copied());
        h.floats(g.direction);
        h.num(u64::from(page.line_of.get(i).copied().unwrap_or(u32::MAX)));
        h.num(u64::from(page.space_before.get(i).copied().unwrap_or(false)));
    }
    let plain = page.plain_text();
    h.str(&plain);
    let tokens: Vec<&str> = plain.split_whitespace().collect();
    let mut queries: Vec<String> = FIXED_QUERIES.iter().map(|q| (*q).to_owned()).collect();
    for (k, t) in tokens.iter().enumerate().step_by(17).take(12) {
        queries.push((*t).to_owned());
        queries.push(t.to_uppercase());
        if let Some(next) = tokens.get(k + 1) {
            queries.push(format!("{t} {next}"));
        }
        let chars: Vec<char> = t.chars().collect();
        if chars.len() > 3 {
            queries.push(chars.get(1..chars.len() - 1).unwrap_or_default().iter().collect());
        }
    }
    for q in &queries {
        for (sensitive, whole) in [(false, false), (true, false), (false, true), (true, true)] {
            h.str(q);
            h.ranges(page, &page.find_opts(q, sensitive, whole));
            h.ranges(page, &page.find_opts_limited(q, sensitive, whole, 3));
            for r in pidf_render::text::find_in_text(&plain, q, sensitive, whole, usize::MAX) {
                h.num(r.start as u64);
                h.num(r.end as u64);
            }
        }
    }
    let found = page.find_with(|chars| {
        let mut out = Vec::new();
        for (i, c) in chars.iter().enumerate() {
            if *c == 'e' || *c == ' ' {
                out.push(i..i + 1);
            }
            if i % 13 == 0 {
                out.push(i..(i + 5).min(chars.len()));
            }
        }
        out
    });
    h.ranges(page, &found);
    for i in (0..page.glyphs.len()).step_by(31) {
        let w = page.word_at(i);
        let l = page.line_at(i);
        h.num(w.map_or(u64::MAX, |(a, b)| (a as u64) << 32 | b as u64));
        h.num(l.map_or(u64::MAX, |(a, b)| (a as u64) << 32 | b as u64));
    }
    h.0
}

/// Every PDF under the crate's test data, in path order.
fn fixtures() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "pdf") {
                out.push(p);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    let mut out = Vec::new();
    walk(&root, &mut out);
    out.sort();
    out
}

/// Synthetic pages: (name, lines of text, each laid out left to right one glyph per character).
fn synthetic() -> Vec<(&'static str, PageText)> {
    let cases: &[(&str, &[&str])] = &[
        ("ligatures", &["The \u{FB01}rst o\u{FB03}ce", "\u{FB02}ow and \u{FB00}ord \u{FB06}ar"]),
        ("hyphens", &["an exam-", "ple of hyphen-", "ation and co-", "operate", "co\u{AD}", "operate again"]),
        ("case", &["İstanbul ISTANBUL ıi", "ΣΊΣΥΦΟΣ σίσυφος ς"]),
        ("diacritics", &["café cafe\u{301} naïve nai\u{308}ve", "Ångström A\u{30A}ngstro\u{308}m"]),
        ("hebrew", &["שלום עולם", "שָׁלוֹם 123"]),
        ("arabic", &["مرحبا بالعالم", "١٢٣ abc ١٢٣"]),
        ("cjk", &["装置の検知", "機構です。検知 機構"]),
        ("thai", &["สวัสดี\u{200B}ครับ", "ภาษาไทย\u{200B}ครับ"]),
        ("mixed", &["The office of the 検知 שלום café", "  spaced  out  \u{200B}zero"]),
    ];
    cases
        .iter()
        .map(|(name, lines)| {
            let mut glyphs = Vec::new();
            for (row, line) in lines.iter().enumerate() {
                let top = 100.0 + 14.0 * row as f32;
                for (k, c) in line.chars().enumerate() {
                    let x = 50.0 + 6.0 * k as f32;
                    glyphs.push((c.to_string(), [x, top, x + 6.0, top + 10.0]));
                }
            }
            (*name, laid_out_page(glyphs))
        })
        .collect()
}

/// `(key, digest)` for every fixture page and synthetic page.
fn digests() -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in fixtures() {
        let name = path.strip_prefix(root).unwrap_or(&path).display().to_string();
        let bytes = Arc::new(std::fs::read(&path).expect("reads"));
        let mut renderer = PageRenderer::new(bytes, RenderConfig::default());
        for page in 0..renderer.page_count() {
            let r = renderer.render(RenderRequest { page, kind: RequestKind::Text, ..Default::default() });
            let d = match (&r.text, &r.error) {
                (Some(t), _) => digest(t),
                (None, e) => {
                    let mut h = Fnv::new();
                    h.str(e.as_deref().unwrap_or("no text"));
                    h.0
                }
            };
            out.push((format!("{name}#{page}"), d));
        }
    }
    for (name, page) in synthetic() {
        out.push((format!("synthetic/{name}"), digest(&page)));
    }
    out
}

#[test]
fn text_extraction_and_search_give_the_recorded_digests() {
    let got = digests();
    assert!(got.len() > 100, "{} pages", got.len());
    if std::env::var_os("PIDF_WRITE_TEXT_DIGESTS").is_some() {
        let mut s = String::from(
            "//! Generated by `text_digests.rs` (`PIDF_WRITE_TEXT_DIGESTS=1`); do not edit.\n\npub(super) const DIGESTS: &[(&str, u64)] = &[\n",
        );
        for (k, d) in &got {
            let _ = writeln!(s, "    ({k:?}, 0x{d:016x}),");
        }
        s.push_str("];\n");
        std::fs::write(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it/text_digests_golden.rs"), s).expect("writes");
        return;
    }
    let differing: Vec<&str> =
        got.iter().zip(golden::DIGESTS).filter(|((k, d), (gk, gd))| k != gk || d != gd).map(|((k, _), _)| k.as_str()).collect();
    assert_eq!(got.len(), golden::DIGESTS.len(), "the fixtures changed");
    assert!(differing.is_empty(), "{} of {} pages differ: {differing:?}", differing.len(), got.len());
}
