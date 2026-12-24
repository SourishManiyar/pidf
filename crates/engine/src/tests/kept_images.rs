//! Perf step 5b (audit A1 step 1): an edit's new render pool keeps the decoded images of the pool
//! before it that the edit didn't touch, and decodes again every image whose stream, soft mask or
//! colour profile the edit (or an undo or redo) rewrote. Pixels always equal a fresh renderer's.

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
fn fresh(s: &Session, id: DocId, page: usize) -> Vec<u8> {
    let doc = s.get(id).unwrap();
    let mut renderer = pidf_render::PageRenderer::new(doc.display.clone(), display_config(&doc.config));
    let p = renderer.render(pidf_render::RenderRequest { page, scale: 1.0, ..Default::default() });
    assert!(p.error.is_none(), "{:?}", p.error);
    p.rgba.as_ref().to_vec()
}

/// Draws both pages with the document's pool, checks each against a fresh renderer, and returns
/// them with how many images the pool decoded to draw them.
fn draw_both(s: &Session, id: DocId) -> ([Vec<u8>; 2], usize) {
    let pages = [0, 1].map(|page| {
        let pixels = drawn(s, id, page).rgba.as_ref().to_vec();
        assert!(pixels == fresh(s, id, page), "page {} draws what a fresh renderer draws", page + 1);
        pixels
    });
    (pages, s.get(id).unwrap().renderer.image_decodes())
}

/// An s15Fixed16Number (ICC.1 §4.6).
fn s15f16(value: f64) -> [u8; 4] {
    ((value * 65536.0).round() as i32).to_be_bytes()
}

/// An ICC v2 RGB display profile with linear tone curves whose red, green and blue take the sRGB
/// colorants `primaries` names: `[0, 1, 2]` is linear sRGB, `[2, 1, 0]` draws red as blue (as in
/// pidf-render's `icc_profile_cache` tests). Both are 300 bytes.
fn rgb_profile(primaries: [usize; 3]) -> Vec<u8> {
    const SRGB: [[f64; 3]; 3] = [[0.4361, 0.2225, 0.0139], [0.3851, 0.7169, 0.0971], [0.1431, 0.0606, 0.7141]];
    let mut tags: Vec<([u8; 4], Vec<u8>)> = Vec::new();
    for (signature, primary) in [*b"rXYZ", *b"gXYZ", *b"bXYZ"].into_iter().zip(primaries) {
        let [x, y, z] = SRGB[primary];
        tags.push((signature, [b"XYZ ".as_slice(), &[0; 4], &s15f16(x), &s15f16(y), &s15f16(z)].concat()));
    }
    for signature in [*b"rTRC", *b"gTRC", *b"bTRC"] {
        tags.push((signature, [b"curv".as_slice(), &[0; 8]].concat()));
    }
    let start = 128 + 4 + 12 * tags.len();
    let (mut table, mut data) = (Vec::new(), Vec::new());
    for (signature, tag) in &tags {
        table.extend_from_slice(signature);
        table.extend_from_slice(&u32::try_from(start + data.len()).unwrap().to_be_bytes());
        table.extend_from_slice(&u32::try_from(tag.len()).unwrap().to_be_bytes());
        data.extend_from_slice(tag);
    }
    let mut profile = vec![0; 128];
    profile[0..4].copy_from_slice(&u32::try_from(start + data.len()).unwrap().to_be_bytes());
    profile[8..12].copy_from_slice(&[2, 0x10, 0, 0]);
    profile[12..16].copy_from_slice(b"mntr");
    profile[16..20].copy_from_slice(b"RGB ");
    profile[20..24].copy_from_slice(b"XYZ ");
    profile[36..40].copy_from_slice(b"acsp");
    for (i, value) in [0.9642, 1.0, 0.8249].into_iter().enumerate() {
        profile[68 + 4 * i..72 + 4 * i].copy_from_slice(&s15f16(value));
    }
    profile.extend_from_slice(&u32::try_from(tags.len()).unwrap().to_be_bytes());
    profile.extend(table);
    profile.extend(data);
    profile
}

/// The picture side, in samples.
const SIDE: usize = 16;

/// `SIDE` × `SIDE` RGB samples of one colour.
fn solid(rgb: [u8; 3]) -> Vec<u8> {
    rgb.repeat(SIDE * SIDE)
}

/// A soft mask: opaque on the left half, `right` on the right half.
fn half_mask(right: u8) -> Vec<u8> {
    (0..SIDE * SIDE).map(|i| if i % SIDE < SIDE / 2 { 255 } else { right }).collect()
}

/// Objects of the fixture that tests rewrite.
const IMAGE: u32 = 5;
const SMASK: u32 = 6;
const PROFILE: u32 = 7;

/// Two pages: page 1 draws image 5 (red, in `/ICCBased` profile 7, linear sRGB, under soft mask
/// 6, half see-through) and has a comment without an appearance (object 11), so PiDF displays a
/// copy; page 2 draws image 10 (green, DeviceRGB).
fn images_pdf() -> Vec<u8> {
    let image = |cs: &str, extra: &str, data: &[u8]| {
        let head = format!(
            "<< /Type /XObject /Subtype /Image /Width {SIDE} /Height {SIDE} /ColorSpace {cs} /BitsPerComponent 8{extra} /Length {} >>",
            data.len()
        );
        (head, data.to_vec())
    };
    let content = |n: u32| {
        let c = format!("q 160 0 0 160 20 70 cm /Im{n} Do Q");
        (format!("<< /Length {} >>", c.len()), c.into_bytes())
    };
    let profile = rgb_profile([0, 1, 2]);
    let objs: Vec<(String, Option<Vec<u8>>)> = vec![
        ("<< /Type /Catalog /Pages 2 0 R >>".into(), None),
        ("<< /Type /Pages /Kids [3 0 R 8 0 R] /Count 2 /MediaBox [0 0 200 300] >>".into(), None),
        ("<< /Type /Page /Parent 2 0 R /Contents 4 0 R /Resources << /XObject << /Im1 5 0 R >> >> /Annots [11 0 R] >>".into(), None),
        content(1).map_snd(),
        image("[/ICCBased 7 0 R]", " /SMask 6 0 R", &solid([255, 0, 0])).map_snd(),
        image("/DeviceGray", "", &half_mask(64)).map_snd(),
        (format!("<< /N 3 /Length {} >>", profile.len()), Some(profile)),
        ("<< /Type /Page /Parent 2 0 R /Contents 9 0 R /Resources << /XObject << /Im2 10 0 R >> >> >>".into(), None),
        content(2).map_snd(),
        image("/DeviceRGB", "", &solid([0, 160, 0])).map_snd(),
        ("<< /Type /Annot /Subtype /Square /Rect [30 200 90 260] /C [0 0 1] /T (Ada) /Contents (Look) >>".into(), None),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, (head, stream)) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{head}\n", i + 1).as_bytes());
        if let Some(data) = stream {
            out.extend_from_slice(b"stream\n");
            out.extend_from_slice(data);
            out.extend_from_slice(b"\nendstream\n");
        }
        out.extend_from_slice(b"endobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

trait MapSnd {
    fn map_snd(self) -> (String, Option<Vec<u8>>);
}

impl MapSnd for (String, Vec<u8>) {
    fn map_snd(self) -> (String, Option<Vec<u8>>) {
        (self.0, Some(self.1))
    }
}

fn opened() -> (Session, DocId) {
    let mut s = Session::new().with_clock(|| 1_700_000_000);
    let id = s.open("images.pdf", None, Arc::new(images_pdf()), None).expect("opens");
    (s, id)
}

/// An image's stream dictionary: `SIDE` × `SIDE`, 8 bits, in `space`, with `more` entries.
fn image_dict(space: pidf_cos::Object, more: &[(&str, pidf_cos::Object)]) -> pidf_cos::Dict {
    let mut dict = pidf_cos::Dict::new();
    dict.set("Type", pidf_cos::Object::name("XObject"));
    dict.set("Subtype", pidf_cos::Object::name("Image"));
    dict.set("Width", pidf_cos::Object::Int(SIDE as i64));
    dict.set("Height", pidf_cos::Object::Int(SIDE as i64));
    dict.set("ColorSpace", space);
    dict.set("BitsPerComponent", pidf_cos::Object::Int(8));
    for (key, value) in more {
        dict.set(*key, value.clone());
    }
    dict
}

/// Rewrite object `num` as a stream with `dict` and `data` in an edit of its own (undoable,
/// refreshed as a content edit is on undo and redo): an edit at the object level, as the image
/// tools and scripts make.
fn rewrite(s: &mut Session, id: DocId, num: u32, dict: pidf_cos::Dict, data: Vec<u8>) {
    let doc = s.doc_mut(id).unwrap();
    let editor = doc.editor.as_mut().unwrap();
    let mut next = editor.cos.clone();
    next.set(pidf_cos::ObjRef::new(num, 0), pidf_cos::Object::Stream(pidf_cos::Stream::from_raw(dict, data)));
    let previous = std::mem::replace(&mut editor.cos, next);
    let keys = editor.keys.clone();
    editor.undo.push_back((Label::of("Edit object"), previous, keys, crate::history::Scope::Content));
    editor.redo.clear();
    Session::refresh(doc).expect("refreshes");
    doc.generation += 1;
}

/// After a comment edit, a field-less content edit and their undo, the new pools decode no image
/// again: the edits left every image, its soft mask and its profile alone. Before step 5b each
/// new pool decoded both pages' images again.
#[test]
fn edits_that_leave_the_images_alone_decode_none_of_them_again() {
    let (mut s, id) = opened();
    let (before, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 2, "the two pictures are decoded once each");
    s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited".into() }).unwrap();
    let (after, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 0, "a comment edit decodes no picture again");
    assert_eq!(after[1], before[1]);
    let text = crate::AddedText { rect: [20.0, 20.0, 180.0, 40.0], text: "Added".into(), ..Default::default() };
    s.apply(id, Edit::AddText { page: 0, text }).unwrap();
    let (_, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 0, "a content edit beside the picture decodes it not again");
    // Two undos in a row, nothing drawn between them: the pool between hands on what it was given.
    s.undo(id).unwrap();
    s.undo(id).unwrap();
    let (undone, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 0, "undo decodes no picture again");
    assert_eq!(undone, before);
    s.redo(id).unwrap();
    let (_, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 0, "nor does redo");
}

/// An edit that rewrites the picture's stream, its soft mask or its ICC profile draws it from the
/// new bytes (decoded again, as a fresh renderer draws it, and not as before), and leaves the
/// other page's picture decoded; undo draws the old picture again and redo the new one.
#[test]
fn rewriting_an_image_its_soft_mask_or_its_profile_draws_it_again_and_undo_and_redo_follow() {
    use pidf_cos::{ObjRef, Object};
    let in_profile = Object::Array(vec![Object::name("ICCBased"), Object::Ref(ObjRef::new(PROFILE, 0))]);
    let mut profile = pidf_cos::Dict::new();
    profile.set("N", Object::Int(3));
    let cases: [(&str, u32, pidf_cos::Dict, Vec<u8>); 3] = [
        // The picture's own dictionary stays where it was when its mask or profile is rewritten,
        // so only the objects its decode read can tell those apart.
        ("its soft mask", SMASK, image_dict(Object::name("DeviceGray"), &[]), half_mask(255)),
        ("its profile", PROFILE, profile, rgb_profile([2, 1, 0])),
        ("the picture", IMAGE, image_dict(in_profile, &[("SMask", Object::Ref(ObjRef::new(SMASK, 0)))]), solid([255, 255, 0])),
    ];
    for (what, num, dict, data) in cases {
        let (mut s, id) = opened();
        let (before, _) = draw_both(&s, id);
        rewrite(&mut s, id, num, dict, data);
        let (after, decoded) = draw_both(&s, id);
        assert_ne!(after[0], before[0], "rewriting {what} changes the page");
        assert_eq!(after[1], before[1]);
        assert_eq!(decoded, 1, "rewriting {what} decodes the picture again, and only it");
        s.undo(id).unwrap();
        let (undone, decoded) = draw_both(&s, id);
        assert_eq!(undone, before, "undoing the rewrite of {what} draws the old picture");
        assert_eq!(decoded, 1, "undo decodes the picture again");
        s.redo(id).unwrap();
        let (redone, decoded) = draw_both(&s, id);
        assert_eq!(redone, after, "redoing the rewrite of {what} draws the new picture");
        assert_eq!(decoded, 1, "redo decodes the picture again");
    }
}

/// Where what changed can't be known, the new pool keeps no picture: after an edit that rewrites
/// the file in full (deleting a page), after protecting the document, and in an encrypted file.
#[test]
fn a_full_rewrite_or_an_encrypted_file_keeps_no_picture() {
    // A full rewrite: deleting page 2 needs one (deleted pages stay in incremental updates).
    let (mut s, id) = opened();
    let _ = draw_both(&s, id);
    s.apply(id, Edit::DeletePages { pages: vec![1] }).unwrap();
    let _ = drawn(&s, id, 0);
    assert_eq!(s.get(id).unwrap().renderer.image_decodes(), 1, "after a full rewrite the picture is decoded again");
    assert!(drawn(&s, id, 0).rgba.as_ref() == fresh(&s, id, 0).as_slice());

    // Protecting the document changes its keys, and an encrypted file keeps nothing either.
    let (mut s, id) = opened();
    let _ = draw_both(&s, id);
    s.apply(id, Edit::Protect(Protection { open_password: Some("pw".into()), ..Protection::default() })).unwrap();
    let (_, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 2, "after protecting the document both pictures are decoded again");
    let saved = s.save_bytes(id).unwrap();
    let mut s = Session::new().with_clock(|| 1_700_000_000);
    let id = s.open("protected.pdf", None, saved, Some("pw")).expect("opens with its password");
    let _ = draw_both(&s, id);
    s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited".into() }).unwrap();
    let (_, decoded) = draw_both(&s, id);
    assert_eq!(decoded, 2, "in an encrypted file every picture is decoded again");
}
