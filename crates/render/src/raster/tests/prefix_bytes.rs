//! A working file kept as the first part of a buffer that its display copy's update follows
//! (`pidf_cos::write_incremental_with_display`): the renderer reads only that part, as if it were
//! a file of its own, and a pool's parse is reused only for the very same part.

use super::super::{PageRenderer, RenderConfig, RenderPool, RenderRequest};
use pidf_cos::{Bytes, Document, ObjRef, Object};
use std::sync::Arc;

/// One page; the display copy gives the page tree a second one.
fn working_and_display() -> (Arc<Vec<u8>>, usize) {
    let file = pidf_testkit::Pdf::new()
        .obj("<< /Type /Catalog /Pages 2 0 R >>")
        .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>")
        .build();
    let mut working = Document::open(Arc::new(file)).expect("opens");
    working.update_dict(ObjRef::new(3, 0), |d| d.set(b"Rotate".to_vec(), Object::Int(90))).expect("edits");
    let mut display = working.clone();
    let mut page = pidf_cos::Dict::new();
    page.set(b"Type".to_vec(), Object::name("Page"));
    page.set(b"Parent".to_vec(), Object::Ref(ObjRef::new(2, 0)));
    page.set(b"MediaBox".to_vec(), Object::Array(vec![Object::Int(0), Object::Int(0), Object::Int(50), Object::Int(50)]));
    let second = display.add(page);
    display
        .update_dict(ObjRef::new(2, 0), |d| {
            d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(ObjRef::new(3, 0)), Object::Ref(second)]));
            d.set(b"Count".to_vec(), Object::Int(2));
        })
        .expect("edits");
    let both = pidf_cos::write_incremental_with_display(&working, &display).expect("writes").expect("one file");
    (Arc::new(both.file), both.working_len)
}

#[test]
fn a_working_file_inside_a_larger_buffer_reads_as_itself() {
    let (buf, working_len) = working_and_display();
    let working = Bytes::prefix(buf.clone(), working_len).expect("in range");
    assert_eq!(PageRenderer::new(working.clone(), RenderConfig::default()).page_count(), 1, "only the working file's page");
    assert_eq!(PageRenderer::new(buf.clone(), RenderConfig::default()).page_count(), 2, "the display copy adds one");
    crate::check_pages(working.clone(), None, 1).expect("the working file has one page");
    crate::check_pages(buf.clone(), None, 2).expect("the display copy has two");
    let info = crate::inspect(working.clone(), None).expect("inspects");
    assert_eq!((info.pages.len(), info.file_size), (1, working_len));
    assert_eq!(info.pages.first().map(|p| p.rotation), Some(90), "the working file's own edit");
    // A pool over the prefix draws its page, which is the working file's, rotated.
    let pool = RenderPool::new_inline(working, RenderConfig::default());
    pool.set_queue(vec![RenderRequest { page: 0, scale: 1.0, ..Default::default() }]);
    let page = loop {
        if let Some(p) = pool.try_recv() {
            break p;
        }
    };
    assert!(page.error.is_none(), "{:?}", page.error);
}

#[test]
fn a_parse_is_reused_only_for_the_very_same_bytes() {
    let (buf, working_len) = working_and_display();
    let working = Bytes::prefix(buf.clone(), working_len).expect("in range");
    let (_, parsed) = crate::inspect_for_rendering(working.clone(), None, None).expect("inspects");
    let parses = crate::parses_on_this_thread();
    let _same = PageRenderer::with_parsed(working.clone(), RenderConfig::default(), Some(&parsed));
    assert_eq!(crate::parses_on_this_thread(), parses, "the same part of the same buffer: no parse");
    let whole = PageRenderer::with_parsed(buf.clone(), RenderConfig::default(), Some(&parsed));
    assert_eq!(crate::parses_on_this_thread(), parses + 1, "the whole buffer is other bytes: parsed");
    assert_eq!(whole.page_count(), 2);
    let copy = PageRenderer::with_parsed(Arc::new(working.to_vec()), RenderConfig::default(), Some(&parsed));
    assert_eq!(crate::parses_on_this_thread(), parses + 2, "equal bytes elsewhere: parsed");
    assert_eq!(copy.page_count(), 1);
}
