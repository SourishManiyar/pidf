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
    let working = pidf_cos::Bytes::from(pidf_cos::write_incremental(&editor.cos, &pidf_cos::SaveOptions::default()).unwrap());
    let display = display_bytes(Some(editor), &working, &mut [], &doc.captions);
    (working.to_vec(), display.to_vec())
}

/// A page of `bytes` as a fresh renderer with the document's configuration draws it.
fn rendered(s: &Session, id: DocId, bytes: Vec<u8>, page: usize) -> pidf_render::RenderedPage {
    let doc = s.get(id).unwrap();
    pidf_render::PageRenderer::new(Arc::new(bytes), display_config(&doc.config)).render(pidf_render::RenderRequest {
        page,
        scale: 1.0,
        ..Default::default()
    })
}

/// Stage 4 (A1 step 5): an edit of an unsigned document writes its working file and display copy
/// as one file. The working file is exactly what writing it alone gives, and the first part of
/// the display copy's buffer; the page draws as the display copy written alone draws it.
#[test]
fn an_edit_writes_its_working_file_and_display_copy_as_one_file() {
    // A square without an appearance of its own: PiDF draws it into a display copy.
    let bytes = pdf_with_annots(&[b"<< /Type /Annot /Subtype /Square /Rect [20 20 80 80] /C [1 0 0] /Border [0 0 4] >>"]);
    let mut s = Session::new();
    let id = s.open("square.pdf", None, Arc::new(bytes), None).unwrap();
    let check = |s: &mut Session, what: &str| {
        let (working, display) = written_in_turn(s, id);
        let doc = s.get(id).unwrap();
        assert_eq!(doc.bytes.as_slice(), working.as_slice(), "{what}: the same working file");
        let buffer = doc.display.whole().expect("the display copy is a buffer of its own");
        assert!(Arc::ptr_eq(doc.bytes.buffer(), buffer) && doc.bytes.range().start == 0, "{what}: the working file is its first part");
        assert!(doc.display.len() > doc.bytes.len(), "{what}: the square is drawn into a copy");
        assert_eq!(doc.info.file_size, doc.bytes.len(), "{what}: the file's size is the working file's");
        assert!(drawn(s, id, 0).rgba == fresh(s, id, 0).rgba, "{what}");
        assert!(fresh(s, id, 0).rgba == rendered(s, id, display, 0).rgba, "{what}: drawn as the display copy written alone");
    };
    let together = crate::refresh_written_together();
    s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited".into() }).unwrap();
    assert!(crate::refresh_written_together() > together, "written as one file");
    check(&mut s, "a comment edit");
    let text = AddedText { rect: [20.0, 250.0, 180.0, 280.0], text: "Added".into(), ..Default::default() };
    s.apply(id, Edit::AddText { page: 0, text }).unwrap();
    check(&mut s, "a content edit");
    s.apply(id, Edit::RotatePages { pages: vec![0], degrees: 90 }).unwrap();
    check(&mut s, "a page edit (full refresh)");
    s.undo(id).unwrap();
    check(&mut s, "undo");
    // Saved, the file is the working file's edits, never what was drawn for display.
    let saved = s.save_bytes(id).unwrap();
    let reopened = pidf_cos::Document::open(saved).unwrap();
    let annot = |d: &pidf_cos::Document| comment_list(d).first().map(|a| (a.subtype.clone(), a.contents.clone()));
    assert_eq!(annot(&reopened), Some(("Square".to_owned(), Some("Edited".to_owned()))));
    let squares = |d: &pidf_cos::Document| {
        d.object_numbers()
            .into_iter()
            .filter(|&n| d.get(pidf_cos::ObjRef::new(n, d.generation(n))).as_dict().is_some_and(|a| a.get(b"AP").is_some()))
            .count()
    };
    assert_eq!(squares(&reopened), 0, "no appearance drawn for display reaches the file");
}

/// Where the two can't be written as one file (here a damaged file, which every save rewrites
/// in full), they are written apart, the working file on a thread of its own, as before.
#[test]
fn a_file_saved_in_full_writes_the_display_copy_apart() {
    let mut bytes = pdf_with_annots(&[b"<< /Type /Annot /Subtype /Square /Rect [20 20 80 80] /C [1 0 0] /Border [0 0 4] >>"]);
    let at = bytes.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
    bytes.splice(at..at + 1, b"9".iter().copied());
    let mut s = Session::new();
    let id = s.open("damaged.pdf", None, Arc::new(bytes), None).unwrap();
    assert!(s.get(id).unwrap().editor.as_ref().unwrap().cos.reconstructed(), "the test needs a rebuilt file");
    let off_thread = crate::refresh_writes_off_thread();
    s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited".into() }).unwrap();
    assert!(crate::refresh_writes_off_thread() > off_thread, "the working file was written on another thread");
    let (working, display) = written_in_turn(&mut s, id);
    let doc = s.get(id).unwrap();
    assert_eq!((doc.bytes.as_slice(), doc.display.as_slice()), (working.as_slice(), display.as_slice()));
    assert!(!doc.bytes.same(&doc.display) && !Arc::ptr_eq(doc.bytes.buffer(), doc.display.buffer()));
    assert!(drawn(&s, id, 0).rgba == fresh(&s, id, 0).rgba);
}

/// Step 3: a write that fails (a panic in it, on whichever thread) is the edit's error, and the edit is rolled back: the document is as it was, and still drawn.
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

/// Step 4: a save job runs on another thread, writes what Save writes, and marking it saved
/// takes the document its check reopened instead of opening the file again: one pidf-cos open
/// per save where there were two (counted).
#[test]
fn a_save_job_runs_elsewhere_and_marking_saved_opens_nothing_again() {
    let (mut s, id) = session_with(2);
    s.apply(id, square(0, 20.0)).unwrap();
    let expected = s.save_bytes(id).unwrap();
    // The way Save went before: bytes, check, mark saved: two opens.
    {
        let (mut old, old_id) = session_with(2);
        old.apply(old_id, square(0, 20.0)).unwrap();
        let opens = pidf_cos::Document::opens_on_this_thread();
        let bytes = old.save_bytes(old_id).unwrap();
        old.check_save(old_id, &bytes).unwrap();
        old.mark_saved(old_id, bytes, None).unwrap();
        assert_eq!(pidf_cos::Document::opens_on_this_thread() - opens, 2);
    }
    let job = s.save_job(id, false).unwrap();
    s.begin_save(id).unwrap();
    let opens_before = pidf_cos::Document::opens_total();
    let saved = std::thread::spawn(move || job.run()).join().unwrap().unwrap();
    assert_eq!(saved.bytes.as_slice(), expected.as_slice(), "the job writes what Save writes");
    let opens = pidf_cos::Document::opens_on_this_thread();
    s.mark_saved_from(id, saved, Some("saved.pdf".into())).unwrap();
    assert_eq!(pidf_cos::Document::opens_on_this_thread(), opens, "marking saved opens nothing");
    assert!(pidf_cos::Document::opens_total() > opens_before, "the check opened the file, on the job's thread");
    let doc = s.get(id).unwrap();
    assert!(!doc.dirty && !doc.is_saving());
    assert_eq!(doc.bytes.as_slice(), expected.as_slice());
    assert_eq!(doc.path.as_deref(), Some("saved.pdf"));
    // Editing goes on from the saved file, and undo still reaches back past the save.
    s.apply(id, square(1, 20.0)).unwrap();
    s.undo(id).unwrap();
    s.undo(id).unwrap();
    assert!(s.get(id).unwrap().info.annotations.is_empty());
}

/// Step 4: while a save runs the document can't change: edits, undo, redo, Revert and reloading
/// are refused with the reason, and once the save ends (failed) they work again.
#[test]
fn a_document_being_saved_refuses_changes_with_the_reason() {
    let (mut s, id) = session_with(1);
    s.apply(id, square(0, 20.0)).unwrap();
    s.begin_save(id).unwrap();
    assert!(s.begin_save(id).is_err(), "one save at a time");
    let refused = |e: EditError| matches!(&e, EditError::ReadOnly(m) if m.contains("being saved"));
    assert!(refused(s.apply(id, square(0, 80.0)).unwrap_err()));
    assert!(refused(s.undo(id).unwrap_err()));
    assert!(refused(s.redo(id).unwrap_err()));
    assert!(refused(s.revert(id).unwrap_err()));
    assert!(s.reload(id, Arc::new(fixture(1))).is_err());
    assert_eq!(s.get(id).unwrap().info.annotations.len(), 1, "nothing changed");
    assert!(s.autosave_snapshots().is_empty(), "no snapshot of a document being saved");
    s.end_save(id);
    assert!(s.get(id).unwrap().dirty, "a save that ended without being marked leaves it unsaved");
    assert_eq!(s.autosave_snapshots().len(), 1, "and due for its snapshot");
    s.apply(id, square(0, 80.0)).unwrap();
    assert_eq!(s.get(id).unwrap().info.annotations.len(), 2);
}

/// Step 4: a save job's result is only marked saved over the state it was taken from: had the
/// document changed meanwhile, it stays unsaved, with the change.
#[test]
fn a_save_is_not_marked_over_a_document_that_changed() {
    let (mut s, id) = session_with(1);
    s.apply(id, square(0, 20.0)).unwrap();
    let saved = s.save_job(id, false).unwrap().run().unwrap();
    s.apply(id, square(0, 80.0)).unwrap();
    assert!(s.mark_saved_from(id, saved, None).is_err());
    let doc = s.get(id).unwrap();
    assert!(doc.dirty, "still unsaved");
    assert_eq!(doc.info.annotations.len(), 2, "with both squares");
}
