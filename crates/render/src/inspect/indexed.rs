//! A document's links and annotations as lists that keep their own per-page index and summary
//! (F-17), so the viewer finds a page's links, and whether any Fill & Sign mark is left, without
//! walking the whole list every frame.
//!
//! Both deref to a plain slice for reading. The only ways to change them ([`Links::push`],
//! [`Links::edit`], [`Annotations::edit`], `From<Vec<_>>`) bring the index up to date, so it cannot
//! be bypassed or left stale. Where the index can't serve a page (links not in page order, or a
//! page number too large to index), [`Links::on_page`] filters the whole list instead, so a link is
//! never missed.

use std::cell::Cell;
use std::ops::Deref;

use super::model::{Annotation, Link};

/// The highest page number the links index covers. Pages come from the document's page tree, so a
/// real document stays far below; a link on a page past it turns the index off and the list is
/// filtered instead, rather than allocating an index entry for every page up to it (AGENTS.md §4).
const MAX_INDEXED_PAGE: usize = 1 << 22;

thread_local! {
    /// Whole-list reads of a [`Links`] on this thread (derefs, and filtered page lookups).
    static LINK_LIST_READS: Cell<u64> = const { Cell::new(0) };
}

/// How many times this thread read a [`Links`] whole, through its slice or a page lookup the index
/// could not serve. A page lookup through the index doesn't count. Lets tests show that a frame
/// finds a page's links without walking every link of the document.
pub fn link_list_reads() -> u64 {
    LINK_LIST_READS.with(Cell::get)
}

fn count_list_read() {
    LINK_LIST_READS.with(|c| c.set(c.get().saturating_add(1)));
}

/// A document's link annotations, in the order the inspector lists them (by page, then by their
/// position in the page's `/Annots`), with an index from page to its links.
#[derive(Clone)]
pub struct Links {
    items: Vec<Link>,
    /// `ends[p]`: how many links are on pages up to and including `p`, so page `p`'s links are
    /// `items[ends[p - 1]..ends[p]]` (from 0 for page 0). Pages past its end have none.
    /// Meaningful only while `indexed`.
    ends: Vec<usize>,
    /// The links are in page order and every page is at most [`MAX_INDEXED_PAGE`].
    indexed: bool,
}

impl Links {
    /// No links.
    pub fn new() -> Self {
        Self { items: Vec::new(), ends: Vec::new(), indexed: true }
    }

    /// Adds `link` after the others, updating the index.
    pub fn push(&mut self, link: Link) {
        let page = link.page;
        let in_order = self.items.last().is_none_or(|last| last.page <= page);
        self.items.push(link);
        if !self.indexed {
            return;
        }
        if !in_order || page > MAX_INDEXED_PAGE {
            self.drop_index();
            return;
        }
        let before = self.items.len().saturating_sub(1);
        while self.ends.len() <= page {
            self.ends.push(before);
        }
        match self.ends.get_mut(page) {
            Some(end) => *end = self.items.len(),
            None => self.drop_index(),
        }
    }

    /// Changes the list through `f`, then indexes it again.
    pub fn edit<R>(&mut self, f: impl FnOnce(&mut Vec<Link>) -> R) -> R {
        let out = f(&mut self.items);
        self.reindex();
        out
    }

    /// The links, as a vector.
    pub fn into_vec(self) -> Vec<Link> {
        self.items
    }

    /// The links on 0-based `page`, in list order: a slice of the list when it is indexed, the
    /// whole list filtered otherwise.
    pub fn on_page(&self, page: usize) -> LinksOnPage<'_> {
        if !self.indexed {
            count_list_read();
            return LinksOnPage { inner: self.items.iter(), only: Some(page) };
        }
        let start = match page.checked_sub(1) {
            Some(prev) => self.ends.get(prev).copied(),
            None => Some(0),
        };
        let range = start.zip(self.ends.get(page).copied());
        let slice = range.and_then(|(start, end)| self.items.get(start..end)).unwrap_or(&[]);
        LinksOnPage { inner: slice.iter(), only: None }
    }

    /// Whether page lookups go through the index (tests).
    pub fn is_indexed(&self) -> bool {
        self.indexed
    }

    fn drop_index(&mut self) {
        self.indexed = false;
        self.ends = Vec::new();
    }

    fn reindex(&mut self) {
        let items = std::mem::take(&mut self.items);
        *self = Self::new();
        self.items.reserve_exact(items.len());
        for link in items {
            self.push(link);
        }
    }
}

impl Default for Links {
    fn default() -> Self {
        Self::new()
    }
}

impl From<Vec<Link>> for Links {
    fn from(items: Vec<Link>) -> Self {
        let mut links = Self { items, ..Self::new() };
        links.reindex();
        links
    }
}

impl Deref for Links {
    type Target = [Link];
    fn deref(&self) -> &[Link] {
        count_list_read();
        &self.items
    }
}

impl<'a> IntoIterator for &'a Links {
    type Item = &'a Link;
    type IntoIter = std::slice::Iter<'a, Link>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl std::fmt::Debug for Links {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.items.fmt(f)
    }
}

/// The links on one page ([`Links::on_page`]).
#[derive(Clone)]
pub struct LinksOnPage<'a> {
    inner: std::slice::Iter<'a, Link>,
    /// The page to keep, when `inner` is the whole list rather than the page's slice.
    only: Option<usize>,
}

impl<'a> Iterator for LinksOnPage<'a> {
    type Item = &'a Link;
    fn next(&mut self) -> Option<&'a Link> {
        let only = self.only;
        self.inner.find(|l| only.is_none_or(|p| l.page == p))
    }
}

impl DoubleEndedIterator for LinksOnPage<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let only = self.only;
        self.inner.rfind(|l| only.is_none_or(|p| l.page == p))
    }
}

/// A document's annotations, with whether any is a Fill & Sign mark kept alongside.
#[derive(Clone, Default)]
pub struct Annotations {
    items: Vec<Annotation>,
    fill_sign: bool,
}

impl Annotations {
    /// Adds `annotation` after the others.
    pub fn push(&mut self, annotation: Annotation) {
        self.fill_sign |= annotation.fill_sign;
        self.items.push(annotation);
    }

    /// Changes the list through `f`, then reads its summary again.
    pub fn edit<R>(&mut self, f: impl FnOnce(&mut Vec<Annotation>) -> R) -> R {
        let out = f(&mut self.items);
        self.fill_sign = self.items.iter().any(|a| a.fill_sign);
        out
    }

    /// Whether any annotation is a Fill & Sign mark, without reading the list.
    pub fn has_fill_sign(&self) -> bool {
        self.fill_sign
    }

    /// The annotations, as a vector.
    pub fn into_vec(self) -> Vec<Annotation> {
        self.items
    }
}

impl From<Vec<Annotation>> for Annotations {
    fn from(items: Vec<Annotation>) -> Self {
        let fill_sign = items.iter().any(|a| a.fill_sign);
        Self { items, fill_sign }
    }
}

impl Deref for Annotations {
    type Target = [Annotation];
    fn deref(&self) -> &[Annotation] {
        &self.items
    }
}

impl<'a> IntoIterator for &'a Annotations {
    type Item = &'a Annotation;
    type IntoIter = std::slice::Iter<'a, Annotation>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl std::fmt::Debug for Annotations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.items.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LinkTarget, inspect};
    use std::sync::Arc;

    fn link(page: usize, index: usize) -> Link {
        Link { page, index, rect: [0.0; 4], quads: Vec::new(), target: LinkTarget::Other(String::new()), dest_name: None }
    }

    /// The links on `page` as a scan of the whole list finds them: what the index must match.
    fn scanned(links: &Links, page: usize) -> Vec<(usize, usize)> {
        links.iter().filter(|l| l.page == page).map(|l| (l.page, l.index)).collect()
    }

    fn indexed(links: &Links, page: usize) -> Vec<(usize, usize)> {
        links.on_page(page).map(|l| (l.page, l.index)).collect()
    }

    /// A `pages`-page PDF whose page `p` lists `(p * 7 + 3) % 6` links among square comments, with
    /// pages 10 and 11 sharing one indirect `/Annots` array (the links are page 10's, ISO 32000-2
    /// §12.5.2), and every fifth page listing nothing.
    fn many_links_pdf(pages: usize) -> (Vec<u8>, usize) {
        let mut objs: Vec<String> = vec![String::new(), String::new()];
        let mut kids = Vec::new();
        let mut expected = 0;
        let mut shared = None;
        for p in 0..pages {
            let mut annots = Vec::new();
            if p % 5 != 4 {
                for i in 0..(p * 7 + 3) % 6 {
                    let x = 10 + i * 20;
                    objs.push(format!(
                        "<< /Type /Annot /Subtype /Link /Rect [{x} 10 {} 20] /A << /S /URI /URI (https://e.org/{p}/{i}) >> >>",
                        x + 10
                    ));
                    annots.push(format!("{} 0 R", objs.len()));
                    objs.push(format!("<< /Type /Annot /Subtype /Square /Rect [{x} 30 {} 40] >>", x + 10));
                    annots.push(format!("{} 0 R", objs.len()));
                }
            }
            let annots = match p {
                10 => {
                    expected += annots.len() / 2;
                    objs.push(format!("[{}]", annots.join(" ")));
                    shared = Some(objs.len());
                    format!("/Annots {} 0 R", objs.len())
                }
                11 => shared.map(|a| format!("/Annots {a} 0 R")).unwrap_or_default(),
                _ => {
                    expected += annots.len() / 2;
                    format!("/Annots [{}]", annots.join(" "))
                }
            };
            objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] {annots} >>"));
            kids.push(format!("{} 0 R", objs.len()));
        }
        objs[0] = "<< /Type /Catalog /Pages 2 0 R >>".into();
        objs[1] = format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" "));
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        (out, expected)
    }

    /// F-17: on a document with many links, a page's links through the index are exactly the ones a
    /// scan of every link finds, in the same order, on every page and past the last.
    #[test]
    fn links_through_the_index_equal_a_scan_on_a_document_with_many_links() {
        let (pdf, expected) = many_links_pdf(120);
        let info = inspect(Arc::new(pdf), None).expect("inspects");
        assert_eq!(info.links.len(), expected);
        assert!(info.links.is_indexed(), "the inspector lists links in page order");
        assert!(info.links.on_page(11).next().is_none(), "the shared array's links are page 10's");
        for page in 0..=125 {
            assert_eq!(indexed(&info.links, page), scanned(&info.links, page), "page {page}");
        }
        assert_eq!(info.links.on_page(1).rev().map(|l| l.index).collect::<Vec<_>>(), [6, 4, 2, 0], "backwards too");
    }

    /// Links out of page order, or on a page too far to index, are still all found: page lookups
    /// filter the whole list instead of using an index that can't serve them.
    #[test]
    fn links_the_index_cannot_serve_are_found_by_a_scan() {
        let order = [(2, 0), (0, 0), (2, 1), (5, 3), (0, 1)];
        let unordered = Links::from(order.iter().map(|&(p, i)| link(p, i)).collect::<Vec<_>>());
        assert!(!unordered.is_indexed());
        let far = Links::from(vec![link(0, 0), link(MAX_INDEXED_PAGE + 1, 0)]);
        assert!(!far.is_indexed());
        for links in [&unordered, &far] {
            for page in [0, 1, 2, 5, 6, MAX_INDEXED_PAGE + 1] {
                assert_eq!(indexed(links, page), scanned(links, page), "page {page}");
            }
        }
        let before = link_list_reads();
        let _ = unordered.on_page(2).count();
        assert_eq!(link_list_reads(), before + 1, "a filtered lookup counts as a whole-list read");
    }

    /// Every change goes through the index: pushing, editing and converting keep it in step.
    #[test]
    fn the_index_follows_every_change() {
        let mut links = Links::new();
        for (p, i) in [(0, 0), (0, 1), (3, 0), (3, 4), (7, 2)] {
            links.push(link(p, i));
        }
        assert!(links.is_indexed());
        let before = link_list_reads();
        assert_eq!(indexed(&links, 3), [(3, 0), (3, 4)]);
        assert!(links.on_page(1).next().is_none() && links.on_page(8).next().is_none());
        assert_eq!(link_list_reads(), before, "an indexed lookup reads only its page");
        links.edit(|v| v.retain(|l| l.page != 3));
        assert!(links.on_page(3).next().is_none(), "removed links leave the index");
        links.edit(|v| v.push(link(1, 9)));
        assert!(!links.is_indexed(), "out of order: lookups filter");
        assert_eq!(indexed(&links, 1), [(1, 9)]);
        links.edit(|v| v.sort_by_key(|l| l.page));
        assert!(links.is_indexed());
        assert_eq!(indexed(&links, 1), [(1, 9)]);
        assert!(Links::default().is_indexed() && Links::default().on_page(0).next().is_none());
    }

    #[test]
    fn annotations_keep_whether_a_fill_and_sign_mark_is_left() {
        let mark = |fill_sign| Annotation {
            page: 0,
            subtype: "Ink".into(),
            author: None,
            contents: None,
            modified: None,
            name: None,
            in_reply_to: None,
            parent: None,
            grouped: false,
            rect: [0.0; 4],
            color: None,
            index: 0,
            state: None,
            quads: Vec::new(),
            locked: false,
            intent: None,
            fill_sign,
            no_rotate: false,
            points: Vec::new(),
            text_box: None,
            popup: None,
        };
        let mut list = Annotations::from(vec![mark(false), mark(true)]);
        assert!(list.has_fill_sign());
        list.edit(|v| v.retain(|a| !a.fill_sign));
        assert!(!list.has_fill_sign());
        list.push(mark(true));
        assert!(list.has_fill_sign());
        assert!(!Annotations::default().has_fill_sign());
    }
}
