//! Perf stage 3b: what an edit's refresh and a save parse, write and draw (perf audit A1, A2).

use super::*;

/// A page of the document, rendered by its pool at scale 1, waited for.
fn drawn(s: &Session, id: DocId, page: usize) -> pidf_render::RenderedPage {
    let doc = s.get(id).unwrap();
    doc.renderer.set_queue(vec![pidf_render::RenderRequest { page, scale: 1.0, ..Default::default() }]);
    let start = std::time::Instant::now();
    loop {
        if let Some(p) = doc.renderer.try_recv() {
            assert!(p.error.is_none(), "{:?}", p.error);
            return p;
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(20), "no render");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The page as a fresh renderer of the document's display bytes draws it.
fn fresh(s: &Session, id: DocId, page: usize) -> pidf_render::RenderedPage {
    let doc = s.get(id).unwrap();
    let mut renderer = pidf_render::PageRenderer::new(doc.display.clone(), display_config(&doc.config));
    renderer.render(pidf_render::RenderRequest { page, scale: 1.0, ..Default::default() })
}

fn square(page: usize, at: f64) -> Edit {
    let shape = Shape::Rectangle { rect: [at, 20.0, at + 30.0, 50.0] };
    let mut style = Style::default_for(&shape);
    style.fill = Some([0.0, 0.0, 1.0]);
    Edit::AddAnnotation(NewAnnotation { page, style, shape, contents: String::new(), author: "Test".into() })
}

/// Step 1: while an edit is refreshed, the document's pool is a placeholder over no bytes. It
/// used to parse them (an empty buffer, which can never parse) on every edit.
#[test]
fn an_edit_refresh_parses_nothing_for_the_placeholder_pool() {
    let (mut s, id) = session_with(2);
    let parses = pidf_render::parses_on_this_thread();
    s.apply(id, square(0, 20.0)).unwrap();
    assert_eq!(pidf_render::parses_on_this_thread(), parses, "a comment edit's refresh parses nothing on the calling thread");
    s.undo(id).unwrap();
    assert_eq!(pidf_render::parses_on_this_thread(), parses, "nor does undoing it");
    // The placeholder still answers, as a document that can't be parsed does.
    let mut empty = pidf_render::RenderPool::new_inline(Arc::new(Vec::new()), pidf_render::RenderConfig::default());
    empty.set_stuck_after(std::time::Duration::from_secs(5));
    empty.set_queue(vec![pidf_render::RenderRequest::default()]);
    let answer = empty.try_recv().expect("an answer");
    assert!(answer.error.is_some_and(|e| e.contains("could not be parsed")));
    assert_eq!(empty.stats().parser_builds, 0);
}

/// Step 1: after an edit, a page it didn't touch draws exactly as before, and the edited page
/// shows the edit: what a fresh renderer of the new display bytes draws.
#[test]
fn after_an_edit_untouched_pages_draw_the_same_and_the_edited_page_shows_it() {
    let (mut s, id) = session_with(2);
    let before = drawn(&s, id, 1);
    let edited_before = drawn(&s, id, 0);
    s.apply(id, square(0, 20.0)).unwrap();
    let after = drawn(&s, id, 1);
    assert_eq!((after.width, after.height), (before.width, before.height));
    assert!(after.rgba == before.rgba, "the untouched page draws the same");
    let edited = drawn(&s, id, 0);
    assert!(edited.rgba != edited_before.rgba, "the edited page shows the square");
    assert!(edited.rgba == fresh(&s, id, 0).rgba, "and draws what a fresh renderer of the new bytes draws");
}

/// Step 1: renders asked for between quick edits never show an earlier state: after the last
/// edit, the page is the last state's, whatever was in flight.
#[test]
fn no_stale_page_after_rapid_successive_edits() {
    let (mut s, id) = session_with(1);
    for i in 0..3 {
        // Ask for the page and edit again at once, without waiting for it.
        s.get(id).unwrap().renderer.set_queue(vec![pidf_render::RenderRequest { page: 0, scale: 1.0, ..Default::default() }]);
        s.apply(id, square(0, 20.0 + 40.0 * f64::from(i))).unwrap();
    }
    let shown = drawn(&s, id, 0);
    assert!(shown.rgba == fresh(&s, id, 0).rgba, "the page is the last edit's");
    assert_eq!(s.get(id).unwrap().info.annotations.len(), 3);
}

/// Step 2: edits that can't change `/Pages` (comments, field values, metadata) don't have the
/// renderer parse the new file to check its pages; a content edit and a page edit still do.
#[test]
fn only_edits_that_can_change_the_page_tree_have_the_renderer_check_it() {
    let mut s = Session::new();
    let id = s.open("form.pdf", None, Arc::new(form_with_field("name")), None).unwrap();
    let parses = |label: &str, s: &mut Session, edit: Edit| {
        let before = pidf_render::parses_on_this_thread();
        s.apply(id, edit).unwrap_or_else(|e| panic!("{label}: {e}"));
        pidf_render::parses_on_this_thread() - before
    };
    assert_eq!(parses("comment", &mut s, square(0, 20.0)), 0);
    assert_eq!(parses("field", &mut s, Edit::SetFieldValue { name: "name".into(), value: FieldValue::Text("typed".into()) }), 0);
    assert_eq!(parses("metadata", &mut s, Edit::SetInfo { key: "Title".into(), value: "Report".into() }), 0);
    let text = AddedText { rect: [20.0, 250.0, 180.0, 280.0], text: "Added".into(), ..Default::default() };
    assert_eq!(parses("content", &mut s, Edit::AddText { page: 0, text }), 1, "a content edit has its pages checked");
    assert!(parses("rotate", &mut s, Edit::RotatePages { pages: vec![0], degrees: 90 }) >= 1, "a page edit is inspected again");
}

/// Step 2: an edit that leaves no readable page tree is refused with an error, whichever check
/// catches it, and the document is left as it was.
#[test]
fn an_edit_that_breaks_the_page_tree_is_refused() {
    let mut s = Session::new();
    let id = s.open("form.pdf", None, Arc::new(form_with_field("name")), None).unwrap();
    let text = AddedText { rect: [20.0, 250.0, 180.0, 280.0], text: "Added".into(), ..Default::default() };
    let edits = [
        ("comment", square(0, 20.0)),
        ("field", Edit::SetFieldValue { name: "name".into(), value: FieldValue::Text("typed".into()) }),
        ("metadata", Edit::SetInfo { key: "Title".into(), value: "Report".into() }),
        ("content", Edit::AddText { page: 0, text }),
        ("rotate", Edit::RotatePages { pages: vec![0], degrees: 90 }),
    ];
    for (label, edit) in edits {
        let saved = s.save_bytes(id).unwrap();
        crate::break_page_tree_on_next_edit();
        let err = s.apply(id, edit).expect_err(label);
        assert!(matches!(err, EditError::Reopen(_)), "{label}: {err}");
        let doc = s.get(id).unwrap();
        assert!(!doc.dirty, "{label}: nothing changed");
        assert!(doc.info.annotations.iter().all(|a| a.subtype != "Square"), "{label}");
        assert_eq!(doc.info.pages.len(), 1, "{label}");
        assert_eq!(s.save_bytes(id).unwrap(), saved, "{label}: the document is as it was");
        assert!(!drawn(&s, id, 0).rgba.is_empty(), "{label}: the page still draws");
    }
}

#[test]
fn cos_documents_can_be_written_on_another_thread() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<pidf_cos::Document>();
}

/// The working file and the display copy as one written after the other, from the editor's
/// document as it is now.
fn written_in_turn(s: &mut Session, id: DocId) -> (Vec<u8>, Vec<u8>) {
    let doc = s.doc_mut(id).unwrap();
    let editor = doc.editor.as_mut().unwrap();
    let working = Arc::new(pidf_cos::write_incremental(&editor.cos, &pidf_cos::SaveOptions::default()).unwrap());
    let display = display_bytes(Some(editor), &working, &mut [], &doc.captions);
    (working.to_vec(), display.to_vec())
}

/// Step 3 (the part done): a comment edit's refresh writes the working file on a thread of its
/// own while the display copy is written, and both come out as they would one after the other.
#[test]
fn an_edit_writes_the_working_file_beside_the_display_copy() {
    // A square without an appearance of its own: PiDF draws it into a display copy.
    let bytes = pdf_with_annots(&[b"<< /Type /Annot /Subtype /Square /Rect [20 20 80 80] /C [1 0 0] /Border [0 0 4] >>"]);
    let mut s = Session::new();
    let id = s.open("square.pdf", None, Arc::new(bytes), None).unwrap();
    let off_thread = crate::refresh_writes_off_thread();
    s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited".into() }).unwrap();
    assert!(crate::refresh_writes_off_thread() > off_thread, "the working file was written on another thread");
    let (working, display) = written_in_turn(&mut s, id);
    let doc = s.get(id).unwrap();
    assert_eq!(doc.bytes.as_slice(), working.as_slice(), "the same working file");
    assert_eq!(doc.display.as_slice(), display.as_slice(), "the same display copy");
    assert!(!Arc::ptr_eq(&doc.bytes, &doc.display) && doc.display.len() > doc.bytes.len(), "the square is drawn into a copy");
    assert!(drawn(&s, id, 0).rgba == fresh(&s, id, 0).rgba);
    let text = AddedText { rect: [20.0, 250.0, 180.0, 280.0], text: "Added".into(), ..Default::default() };
    s.apply(id, Edit::AddText { page: 0, text }).unwrap();
    let (working, display) = written_in_turn(&mut s, id);
    let doc = s.get(id).unwrap();
    assert_eq!((doc.bytes.as_slice(), doc.display.as_slice()), (working.as_slice(), display.as_slice()), "and after a content edit");
    assert!(drawn(&s, id, 0).rgba == fresh(&s, id, 0).rgba);
}

/// Step 3: a write that fails on the other thread (a panic there) is the edit's error, as it is
/// on this one, and the edit is rolled back: the document is as it was, and still drawn.
#[test]
fn a_failed_write_on_the_writer_thread_rolls_the_edit_back() {
    let (mut s, id) = session_with(1);
    s.apply(id, square(0, 20.0)).unwrap();
    let (bytes, display) = (s.get(id).unwrap().bytes.clone(), s.get(id).unwrap().display.clone());
    crate::panic_in_next_refresh_write();
    let err = s.apply(id, square(0, 80.0)).expect_err("the write failed");
    assert!(matches!(&err, EditError::Write(m) if m.contains("injected panic")), "{err}");
    let doc = s.get(id).unwrap();
    assert_eq!(doc.info.annotations.len(), 1, "the edit is rolled back");
    assert_eq!((doc.bytes.as_slice(), doc.display.as_slice()), (bytes.as_slice(), display.as_slice()));
    assert!(drawn(&s, id, 0).rgba == fresh(&s, id, 0).rgba);
    s.undo(id).unwrap();
    assert!(s.get(id).unwrap().info.annotations.is_empty(), "the edit before it is still the one to undo");
}
