//! The structure inspector against the reader it replaces (AGENTS.md §5, Fidelity).
//!
//! Until the inspector read `pidf-cos` objects directly, a file that `pidf-cos` had to repair
//! (or whose lazy read failed, or whose page tree disagreed with the renderer's) was inspected
//! through lopdf's eager, tolerant loader instead. That loader is kept here, as a test oracle,
//! and this test compares what it showed with what [`inspect`] and [`named_destinations`] show
//! now, for every fixture that exercises repair or damage: pages and their labels, bookmarks,
//! links, comments, form fields, attachments, fonts, named destinations, document information
//! and the rest of [`DocInfo`].
//!
//! A difference is a bug, unless [`EXPECTED`] lists the file with the reason lopdf was the one
//! that was wrong; even then, only where lopdf showed nothing at all, so no listed file loses
//! anything. A listed file that no longer differs fails too, so the list stays true.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::compatibility::LopdfStructure;
use super::navigation::named_destinations_in;
use super::tests::{ATTACHMENTS, CUSTOM_INFO, DESTS, LAYERS, ORPHAN_FIELDS, TRANSITIONS};
use super::{DocInfo, Inspector, NamedDestinations, PageInfo, inspect, named_destinations};

/// Files where the compatibility reader showed less than inspection does now, and why it was
/// wrong: (fixture, why). In every category where the two differ, it showed nothing.
const EXPECTED: &[(&str, &str)] = &[
    (
        "rich: no header",
        "lopdf refuses a file without a %PDF- header; pidf-cos, like the renderer and other viewers, reads a body that looks like PDF",
    ),
    (
        "rich: cut off after the last object",
        "with no cross-reference data and no trailer, lopdf finds no trailer and loads nothing; pidf-cos rebuilds the index from the \
         object headers and finds the catalog by scanning",
    ),
    (
        "rich: the trailer has no /Root",
        "lopdf keeps the trailer and finds no catalog, so only the document information shows; pidf-cos finds the catalog by \
         scanning and keeps the trailer's /Info",
    ),
    (
        "rich: object streams, startxref points nowhere",
        "lopdf's rebuild doesn't read objects inside object streams, so it loads nothing; pidf-cos's rebuild does",
    ),
];

/// One document to compare, and the password it opens with.
pub(super) struct Fixture {
    pub(super) name: String,
    pub(super) bytes: Vec<u8>,
    pub(super) password: Option<&'static str>,
}

fn fixture(name: impl Into<String>, bytes: Vec<u8>) -> Fixture {
    Fixture { name: name.into(), bytes, password: None }
}

/// What a user sees of a document's structure, by category, as text to compare.
fn shown(info: &DocInfo, named: Option<&NamedDestinations>) -> Vec<(&'static str, String)> {
    let labels: Vec<&str> = info.pages.iter().map(|p| p.label.as_str()).collect();
    let about = [&info.title, &info.author, &info.subject, &info.keywords, &info.creator, &info.producer];
    let other = (
        (info.encrypted, info.tagged, info.has_javascript, info.xfa),
        (&info.layers, &info.layer_groups, &info.layer_order),
        (&info.transitions, &info.open_dest, &info.uri_base),
    );
    vec![
        ("pages", format!("{} {labels:?}", info.pages.len())),
        ("outline", format!("{:?} more: {}", info.outline, info.outline_more)),
        ("links", format!("{:?}", info.links)),
        ("annotations", format!("{:?}", info.annotations)),
        ("fields", format!("{:?}", info.fields)),
        ("attachments", format!("{:?} {:?}", info.attachments, info.portfolio)),
        ("fonts", format!("{:?}", info.fonts)),
        ("named destinations", format!("{named:?}")),
        ("document information", format!("{about:?} {:?}", info.custom)),
        ("other", format!("{other:?}")),
    ]
}

/// What the compatibility reader showed: the renderer's `pages`, filled by the inspector over
/// lopdf's eagerly loaded (and, where it had to, repaired) document. When lopdf could not load
/// the file either, the renderer's pages alone, numbered from 1, and no named destinations.
fn compatibility(bytes: &[u8], password: Option<&str>, pages: Vec<PageInfo>) -> (DocInfo, Option<NamedDestinations>) {
    let mut info = DocInfo { pages, ..Default::default() };
    let Some(doc) = LopdfStructure::load(bytes, password) else { return (info, None) };
    Inspector::new(&doc).fill(&mut info);
    let named = named_destinations_in(&doc);
    (info, Some(named))
}

/// Whether `bytes` took the compatibility reader before the port: `pidf-cos` repaired something
/// while opening them (other than rebuilding a last update that has no `/Prev`, which the lazy
/// reader read itself), an object can't be read, or the page tree `pidf-cos` reads has another
/// number of pages than the renderer's `pages`.
fn exercises_repair(bytes: &[u8], password: Option<&str>, pages: usize) -> bool {
    let Ok(doc) = pidf_cos::Document::open_with_stream_limit(Arc::new(bytes.to_vec()), password, 256 << 20) else { return true };
    (!doc.repair_log().is_empty() && !doc.rebuilt_unlinked_update())
        || doc.scan_objects_checked().any(|(_, read)| read.is_err())
        || page_tree_pages(&doc) != pages
}

/// The pages `doc`'s page tree lists, walked as the inspector walks it (each node once).
fn page_tree_pages(doc: &pidf_cos::Document) -> usize {
    let mut pending: Vec<pidf_cos::Object> =
        doc.root().map(|root| doc.get(root)).and_then(|c| c.as_dict()?.get(b"Pages").cloned()).into_iter().collect();
    let (mut seen, mut pages) = (BTreeSet::new(), 0);
    while let Some(node) = pending.pop() {
        if let pidf_cos::Object::Ref(r) = node
            && !seen.insert((r.num, r.generation))
        {
            continue;
        }
        let node = doc.resolve(&node);
        let Some(dict) = node.as_dict() else { continue };
        match dict.name(b"Type") {
            Some(b"Page") => pages += 1,
            Some(b"Pages") => pending.extend(dict.get(b"Kids").map(|k| doc.resolve(k)).and_then(|k| k.as_array().cloned()).unwrap_or_default()),
            _ => {}
        }
    }
    pages
}

#[test]
fn inspection_shows_what_the_compatibility_reader_showed() {
    let fixtures = fixtures();
    let (mut found, mut lost) = (BTreeSet::new(), Vec::new());
    let mut report = String::new();
    let mut unrepaired = Vec::new();
    for f in &fixtures {
        let bytes = Arc::new(f.bytes.clone());
        let now = inspect(bytes.clone(), f.password).unwrap_or_else(|e| panic!("{}: the renderer can't open it: {e}", f.name));
        if !exercises_repair(&f.bytes, f.password, now.pages.len()) {
            unrepaired.push(f.name.as_str());
        }
        let pages: Vec<PageInfo> = now.pages.iter().enumerate().map(|(i, p)| PageInfo { label: (i + 1).to_string(), ..p.clone() }).collect();
        let nothing = shown(&DocInfo { pages: pages.clone(), ..Default::default() }, None);
        let nothing_named = shown(&DocInfo::default(), Some(&NamedDestinations::default()));
        let (then, then_named) = compatibility(&f.bytes, f.password, pages);
        let now_named = named_destinations(bytes, f.password);
        let listed = EXPECTED.iter().any(|(name, _)| *name == f.name);
        let categories = shown(&then, then_named.as_ref()).into_iter().zip(shown(&now, now_named.as_ref())).zip(nothing.iter().zip(&nothing_named));
        for (((category, was), (_, is)), ((_, empty), (_, empty_named))) in categories {
            if was == is {
                continue;
            }
            found.insert(f.name.clone());
            report.push_str(&format!("{} / {category}:\n  compatibility: {was}\n  now:           {is}\n", f.name));
            if listed && was != *empty && was != *empty_named {
                lost.push(format!("{} / {category}", f.name));
            }
        }
    }
    assert!(unrepaired.is_empty(), "fixtures that need no repair: {unrepaired:?}");
    assert!(lost.is_empty(), "listed files that show something else than the compatibility reader showed: {lost:?}\n{report}");
    let expected: BTreeSet<String> = EXPECTED.iter().map(|(name, _)| (*name).to_owned()).collect();
    assert_eq!(found, expected, "files that differ from the compatibility reader:\n{report}");
}

// ── fixtures ─────────────────────────────────────────────────────────────────────────────────

/// Every fixture: synthetic damage to a document that has every kind of structure, the
/// inspector tests' hand-written files (none has a cross-reference table, so every reader
/// rebuilds one), files repaired in the past, and the repository's own PDFs that need repair.
pub(super) fn fixtures() -> Vec<Fixture> {
    let mut out = damaged_variants(&rich());
    out.push(encrypted_damaged());
    for (name, bytes) in [
        ("inspect tests: attachments", ATTACHMENTS),
        ("inspect tests: layers", LAYERS),
        ("inspect tests: transitions", TRANSITIONS),
        ("inspect tests: custom info", CUSTOM_INFO),
        ("inspect tests: orphan fields", ORPHAN_FIELDS),
        ("inspect tests: destinations", DESTS),
    ] {
        out.push(fixture(name, bytes.to_vec()));
    }
    out.push(fixture("#2365: two files, the first with only a cross-reference stream", concatenated_with_xref_stream()));
    out.push(fixture("#2365: a later stream's /Root is the Info dictionary", trailer_root_preference()));
    out.extend(repository_pdfs_needing_repair());
    out
}

/// A three-page document with every kind of structure the inspector reads, its cross-reference
/// table intact: page labels, nested bookmarks (array, named, action and URI targets, a UTF-16
/// title, colour and style), links (URI against `/URI /Base`, page, named with quads), comments
/// with a reply and a popup, a typewriter note, a highlight, form fields (merged, parent with a
/// widget kid, checkbox, signature, and a widget no `/Fields` entry reaches), both kinds of
/// attachment, Type 1, TrueType (embedded) and composite fonts on pages and in inherited and
/// indirect resources, named destinations in a name tree and in the PDF 1.1 `/Dests`, an opening
/// destination, tagging, and document information with a custom property.
fn rich() -> Vec<u8> {
    let objects: Vec<Vec<u8>> = vec![
        // 1: catalog
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R /Names 11 0 R /Dests 14 0 R /AcroForm 15 0 R /PageLabels 21 0 R \
          /OpenAction [4 0 R /FitH 300] /MarkInfo << /Marked true >> /URI << /Base (https://example.com/docs/) >> >>"
            .to_vec(),
        // 2-5: pages
        b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 /MediaBox [0 0 300 400] /Resources << /Font << /F1 22 0 R >> >> >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Annots [26 0 R 27 0 R 28 0 R 29 0 R 30 0 R 39 0 R 16 0 R 17 0 R] \
          /Resources << /Font << /F2 23 0 R /F3 24 0 R >> >> >>"
            .to_vec(),
        b"<< /Type /Page /Parent 2 0 R /Rotate 90 /Annots [31 0 R 32 0 R 18 0 R 19 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [33 0 R 20 0 R] /Resources 34 0 R >>".to_vec(),
        // 6-10: bookmarks
        b"<< /Type /Outlines /First 7 0 R /Last 10 0 R /Count 4 >>".to_vec(),
        b"<< /Title (Chapter 1) /Parent 6 0 R /Next 10 0 R /First 8 0 R /Last 9 0 R /Count 2 /Dest [3 0 R /XYZ 0 400 0] /C [1 0 0] /F 2 >>".to_vec(),
        b"<< /Title (Section 1.1) /Parent 7 0 R /Next 9 0 R /Dest (sec11) >>".to_vec(),
        b"<< /Title <FEFF0053006500630074006900F6006E00200031002E0032> /Parent 7 0 R /Prev 8 0 R /A << /S /GoTo /D /sec12 >> >>".to_vec(),
        b"<< /Title (Web) /Parent 6 0 R /Prev 7 0 R /A << /S /URI /URI (https://example.com/) >> >>".to_vec(),
        // 11-14: names and destinations
        b"<< /Dests 12 0 R /EmbeddedFiles 13 0 R >>".to_vec(),
        b"<< /Kids [35 0 R] >>".to_vec(),
        b"<< /Names [(report.txt) 36 0 R] >>".to_vec(),
        b"<< /sec12 [4 0 R /Fit] /old [5 0 R /FitH 100] >>".to_vec(),
        // 15-20: the form and its widgets
        b"<< /Fields [16 0 R 37 0 R 18 0 R 20 0 R] /DA (/Helv 0 Tf 0 g) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /V (Ada) /TU (Your name) /Rect [10 10 110 30] /P 3 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Tx /T (orphan) /V (unlisted) /Rect [10 40 110 60] /P 3 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Btn /T (agree) /V /Yes /AS /Yes /Rect [10 10 30 30] /P 4 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /Parent 37 0 R /Rect [40 10 140 30] /P 4 0 R >>".to_vec(),
        b"<< /Type /Annot /Subtype /Widget /FT /Sig /T (sig) /Rect [0 0 0 0] /P 5 0 R >>".to_vec(),
        // 21: page labels
        b"<< /Nums [0 << /S /r >> 1 << /S /D /P (A-) /St 5 >>] >>".to_vec(),
        // 22-25: fonts
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        b"<< /Type /Font /Subtype /TrueType /BaseFont /ABCDEF+Arial /FontDescriptor 25 0 R /Encoding /WinAnsiEncoding >>".to_vec(),
        b"<< /Type /Font /Subtype /Type0 /BaseFont /MSMincho /Encoding /Identity-H /DescendantFonts [<< /Type /Font /Subtype /CIDFontType2 \
          /BaseFont /MSMincho /CIDSystemInfo << /Registry (Adobe) /Ordering (Japan1) /Supplement 2 >> \
          /FontDescriptor << /Type /FontDescriptor /FontName /MSMincho /Flags 4 >> >>] >>"
            .to_vec(),
        b"<< /Type /FontDescriptor /FontName /ABCDEF+Arial /Flags 32 /FontFile2 38 0 R >>".to_vec(),
        // 26-33: annotations
        b"<< /Type /Annot /Subtype /Link /Rect [10 300 100 320] /A << /S /URI /URI (guide.html) >> >>".to_vec(),
        b"<< /Type /Annot /Subtype /Link /Rect [10 270 100 290] /Dest [5 0 R /XYZ 10 150 null] >>".to_vec(),
        b"<< /Type /Annot /Subtype /Link /Rect [10 240 100 260] /Dest (sec11) /QuadPoints [10 260 100 260 10 240 100 240] >>".to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [200 300 220 320] /Contents (First note) /T (Alice) /NM (n1) /M (D:20260930104512Z) \
          /Popup 39 0 R /C [1 1 0] >>"
            .to_vec(),
        b"<< /Type /Annot /Subtype /Text /Rect [200 300 220 320] /Contents (Reply) /T (Bob) /IRT 29 0 R /NM (n2) >>".to_vec(),
        b"<< /Type /Annot /Subtype /Highlight /Rect [10 10 50 20] /QuadPoints [10 20 50 20 10 10 50 10] /Contents (hl) /T (Carol) /C [0 1 0] >>"
            .to_vec(),
        b"<< /Type /Annot /Subtype /FileAttachment /Rect [60 60 80 80] /FS << /Type /Filespec /F (data.csv) /EF << /F 40 0 R >> >> \
          /Contents (attached) >>"
            .to_vec(),
        b"<< /Type /Annot /Subtype /FreeText /IT /FreeTextTypeWriter /Rect [10 10 150 40] /Contents ( Typed ) /DA (/Helv 12 Tf 0 g) >>".to_vec(),
        // 34: indirect page resources
        b"<< /Font << /F4 22 0 R >> >>".to_vec(),
        // 35: a leaf of the destinations name tree
        b"<< /Limits [(sec11) (top)] /Names [(sec11) [3 0 R /XYZ 0 200 0] (top) [3 0 R /Fit]] >>".to_vec(),
        // 36: the document-level attachment
        b"<< /Type /Filespec /F (report.txt) /UF (report.txt) /Desc (The report) /EF << /F 41 0 R >> >>".to_vec(),
        // 37: a field whose widget is its kid
        b"<< /FT /Tx /T (city) /V (Paris) /Kids [19 0 R] >>".to_vec(),
        // 38: a (stand-in) font program
        pidf_testkit::stream_obj("", b"not really a font"),
        // 39: the first note's popup
        b"<< /Type /Annot /Subtype /Popup /Parent 29 0 R /Rect [220 250 320 320] /Open true >>".to_vec(),
        // 40-41: embedded files
        pidf_testkit::stream_obj("/Type /EmbeddedFile", b"a,b,c"),
        pidf_testkit::stream_obj("/Type /EmbeddedFile /Params << /Size 12 >>", b"hello report"),
        // 42: document information
        b"<< /Title (Rich) /Author (Tester) /Producer (hand) /Custom (value) >>".to_vec(),
    ];
    pidf_testkit::Pdf::new().objs(objects).trailer_entry("/Info 42 0 R").build()
}

/// The position of `needle` in `hay`, which must hold it.
fn at(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).position(|w| w == needle).unwrap_or_else(|| panic!("{:?} not found", String::from_utf8_lossy(needle)))
}

/// `pdf`, a file from [`rich`] or [`pidf_testkit::Pdf`], damaged in the ways readers repair.
fn damaged_variants(pdf: &[u8]) -> Vec<Fixture> {
    let table = at(pdf, b"\nxref\n") + 1;
    let trailer = at(pdf, b"trailer\n");
    let startxref = at(pdf, b"startxref\n");
    let mut out = Vec::new();
    // No cross-reference table: the hand-written files' shape.
    out.push(fixture("no cross-reference table", [&pdf[..table], &pdf[trailer..startxref], b"%%EOF\n"].concat()));
    out.push(fixture("startxref points nowhere", [&pdf[..startxref], b"startxref\n999999\n%%EOF\n"].concat()));
    out.push(fixture("startxref off by one", {
        let off: usize = String::from_utf8_lossy(&pdf[startxref + 10..]).lines().next().and_then(|l| l.parse().ok()).unwrap_or(0);
        [&pdf[..startxref], format!("startxref\n{}\n%%EOF\n", off + 1).as_bytes()].concat()
    }));
    out.push(fixture("junk before the header", [b"GARBAGE GARBAGE GARBAGE 1234567890\n".as_slice(), pdf].concat()));
    out.push(fixture("no header", pdf[at(pdf, b"1 0 obj")..].to_vec()));
    out.push(fixture("cut off after the last object", pdf[..table].to_vec()));
    out.push(fixture("wrong generations in the table", {
        let mut bad = pdf.to_vec();
        let start = at(&bad, b"\nxref\n");
        for i in start..bad.len().saturating_sub(9) {
            if &bad[i..i + 9] == b" 00000 n " {
                bad[i..i + 9].copy_from_slice(b" 00003 n ");
            }
        }
        bad
    }));
    out.push(fixture("a damaged comment object", {
        let mut bad = pdf.to_vec();
        let comment = at(&bad, b"29 0 obj\n<<") + 9;
        bad[comment..comment + 2].copy_from_slice(b"[)");
        bad
    }));
    out.push(fixture("a second file after %%EOF", [pdf, b"%PDF-1.3\n".as_slice(), &[b'x'; 512], b"\nstartxref\n12\n%%EOF\n"].concat()));
    out.push(fixture("the catalog's page tree reference is wrong", {
        let mut bad = pdf.to_vec();
        let pages = at(&bad, b"/Pages 2 0 R");
        bad[pages..pages + 12].copy_from_slice(b"/Pages 9 0 R");
        bad
    }));
    out.push(fixture("the trailer has no /Root", {
        let mut bad = pdf.to_vec();
        let root = at(&bad, b"/Root 1 0 R");
        bad[root..root + 5].copy_from_slice(b"/Xoot");
        bad
    }));
    out.push(fixture("the trailer's /Root is wrong", {
        let mut bad = pdf.to_vec();
        let root = at(&bad, b"/Root 1 0 R");
        bad[root..root + 11].copy_from_slice(b"/Root 7 0 R");
        bad
    }));
    // Objects in object streams behind a cross-reference stream, which startxref misses.
    let cos = pidf_cos::Document::open(Arc::new(pdf.to_vec())).expect("the fixture opens");
    let packed = pidf_cos::write_full(&cos, &pidf_cos::SaveOptions { object_streams: true, ..Default::default() }).expect("packs");
    let startxref = packed.windows(10).rposition(|w| w == b"startxref\n").expect("packed startxref");
    out.push(fixture("object streams, startxref points nowhere", [&packed[..startxref], b"startxref\n999999\n%%EOF\n"].concat()));
    for f in &mut out {
        f.name = format!("rich: {}", f.name);
    }
    out
}

/// [`rich`] encrypted (AES-128, empty user password) and with its startxref lost.
fn encrypted_damaged() -> Fixture {
    let mut cos = pidf_cos::Document::open(Arc::new(rich())).expect("the fixture opens");
    let params = pidf_cos::NewEncryption {
        algorithm: pidf_cos::Algorithm::Aes128,
        user_password: "",
        owner_password: "owner",
        permissions: -4,
        encrypt_metadata: true,
        seed: [7; 32],
    };
    cos.set_encryption(&params).expect("encrypts");
    let encrypted = pidf_cos::write_full(&cos, &pidf_cos::SaveOptions::default()).expect("writes");
    let startxref = encrypted.windows(10).rposition(|w| w == b"startxref\n").expect("startxref");
    fixture("rich: encrypted, startxref points nowhere", [&encrypted[..startxref], b"startxref\n999999\n%%EOF\n"].concat())
}

/// #2365: two PDFs concatenated, the second cut off before its cross-reference data, and the
/// first's only trailer a cross-reference stream (`rebuilt_file_keeps_the_info_of_its_cross_reference_stream`).
fn concatenated_with_xref_stream() -> Vec<u8> {
    let header = "%PDF-1.5\n";
    let objects = [
        "1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n",
        "2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n",
        "3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 10 10]>>endobj\n",
        "4 0 obj<</Title(Kept)/Creator(Me)>>endobj\n",
    ];
    let mut offsets = vec![header.len()];
    for o in &objects {
        offsets.push(offsets[offsets.len() - 1] + o.len());
    }
    let row = |o: usize| [1u8, (o >> 8) as u8, o as u8, 0];
    let rows: Vec<u8> = [[0u8, 0, 0, 255], row(offsets[0]), row(offsets[1]), row(offsets[2]), row(offsets[3]), row(offsets[4])].concat();
    let mut bytes = format!("{header}{}", objects.concat()).into_bytes();
    bytes.extend_from_slice(format!("5 0 obj<</Type/XRef/Root 1 0 R/Info 4 0 R/Size 6/W[1 2 1]/Length {}>>stream\n", rows.len()).as_bytes());
    bytes.extend_from_slice(&rows);
    bytes.extend_from_slice(b"\nendstream\nendobj\nstartxref\n999999\n%%EOF\n%PDF-1.3\n");
    bytes.extend_from_slice(&[b'x'; 1024]);
    bytes
}

/// #2365 review: a rebuilt file whose later cross-reference stream names the Info dictionary as
/// `/Root` (`rebuilt_file_prefers_a_trailer_whose_root_is_the_catalog`).
fn trailer_root_preference() -> Vec<u8> {
    let mut bytes = b"%PDF-1.5\n".to_vec();
    for body in [
        "<</Type/Catalog/Pages 2 0 R>>",
        "<</Type/Pages/Kids[3 0 R]/Count 1>>",
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 10 10]>>",
        "<</Title(Kept)/Creator(Me)>>",
    ] {
        let n = bytes.iter().filter(|b| **b == b'\n').count();
        bytes.extend_from_slice(format!("{n} 0 obj{body}endobj\n").as_bytes());
    }
    bytes.extend_from_slice(b"trailer\n<</Size 5/Root 1 0 R/Info 4 0 R>>\n");
    bytes.extend_from_slice(b"5 0 obj<</Type/XRef/Root 4 0 R/Size 6/W[1 2 1]/Length 4>>stream\n\x01\x00\x09\x00\nendstream\nendobj\n");
    bytes.extend_from_slice(b"startxref\n999999\n%%EOF\n%PDF-1.3\n");
    bytes.extend_from_slice(&[b'x'; 1024]);
    bytes
}

/// The PDFs under the crates' `tests/data` that `pidf-cos` has to repair.
fn repository_pdfs_needing_repair() -> Vec<Fixture> {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    let mut pending: Vec<std::path::PathBuf> =
        std::fs::read_dir(&crates).into_iter().flatten().flatten().map(|e| e.path().join("tests").join("data")).collect();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                && let Ok(bytes) = std::fs::read(&path)
                && inspect(Arc::new(bytes.clone()), None).is_ok_and(|info| exercises_repair(&bytes, None, info.pages.len()))
            {
                let name = path.strip_prefix(&crates).unwrap_or(&path).display().to_string();
                found.push(fixture(name, bytes));
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}
