//! A pass over a document through one renderer parses each font and decodes each image it
//! shares between pages once, not once per page (perf audit B1; vendored hayro patch 34 and
//! hayro-interpret patch 107), and the result is the same as through a fresh cache per page.

use super::*;
use hayro::hayro_interpret::{font_loads_on_this_thread, image_decodes_on_this_thread};

/// An embedded TrueType font every page of the test documents uses (OFL, in the repository).
const FONT: &[u8] = include_bytes!("../../../../../assets/fonts/Inter-Regular.ttf");
/// The side of the image every page draws, in samples.
const IMAGE_SIDE: usize = 64;

/// A PDF of `objects` (object `n` is `objects[n - 1]`, its body without `obj`/`endobj`), with
/// object 1 its catalog.
fn assemble(objects: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend(body);
        out.extend(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).into_bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").into_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).into_bytes());
    out
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut body = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    body.extend(data);
    body.extend(b"\nendstream");
    body
}

/// A document of `pages` pages. Each page shows its number in an embedded TrueType font and
/// draws one image; with `own_fonts`, every page has a font dictionary of its own (the same
/// program under another name, as merged documents have), otherwise all share one font. The
/// image is always shared.
pub(super) fn document(pages: usize, own_fonts: bool) -> Vec<u8> {
    let widths = vec!["600"; 95].join(" ");
    let font = |name: &str| {
        format!(
            "<< /Type /Font /Subtype /TrueType /BaseFont /{name} /FirstChar 32 /LastChar 126 /Widths [{widths}] \
             /Encoding /WinAnsiEncoding /FontDescriptor 3 0 R >>"
        )
        .into_bytes()
    };
    let image: Vec<u8> = (0..IMAGE_SIDE * IMAGE_SIDE).flat_map(|i| [(i % 251) as u8, (i / 7 % 253) as u8, 90]).collect();
    // 1 catalog, 2 page tree, 3 descriptor, 4 font program, 5 image, 6 shared font, then per page
    // its content, its page and, with `own_fonts`, its font.
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        Vec::new(),
        b"<< /Type /FontDescriptor /FontName /Inter /Flags 32 /FontBBox [-800 -300 1800 1000] /ItalicAngle 0 /Ascent 970 \
           /Descent -242 /CapHeight 727 /StemV 80 /FontFile2 4 0 R >>"
            .to_vec(),
        stream(&format!("/Length1 {}", FONT.len()), FONT),
        stream(
            &format!("/Type /XObject /Subtype /Image /Width {IMAGE_SIDE} /Height {IMAGE_SIDE} /ColorSpace /DeviceRGB /BitsPerComponent 8"),
            &image,
        ),
        font("Inter"),
    ];
    let mut kids = Vec::new();
    for page in 0..pages {
        let content = format!("q 200 0 0 200 50 300 cm /Im Do Q BT /F1 24 Tf 50 200 Td (Page {}) Tj ET", page + 1);
        objects.push(stream("", content.as_bytes()));
        let content_ref = objects.len();
        let font_ref = if own_fonts {
            objects.push(font(&format!("Inter{page}")));
            objects.len()
        } else {
            6
        };
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 520] /Contents {content_ref} 0 R \
                 /Resources << /Font << /F1 {font_ref} 0 R >> /XObject << /Im 5 0 R >> >> >>"
            )
            .into_bytes(),
        );
        kids.push(format!("{} 0 R", objects.len()));
    }
    objects[1] = format!("<< /Type /Pages /Kids [{}] /Count {pages} >>", kids.join(" ")).into_bytes();
    assemble(&objects)
}

pub(super) fn page_request(page: usize, kind: RequestKind) -> RenderRequest {
    RenderRequest { page, kind, scale: 1.0, ..Default::default() }
}

/// What one fresh renderer reads of `page`: its text and its pixels.
fn through_a_fresh_cache(bytes: &Arc<Vec<u8>>, page: usize) -> (String, Pixels) {
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    let text = renderer.filtered_text(page, Default::default()).expect("the page has text").plain_text();
    let pixels = renderer.render(page_request(page, RequestKind::Pixels));
    assert!(pixels.error.is_none(), "{:?}", pixels.error);
    (text, pixels.rgba)
}

#[test]
fn a_pass_over_a_document_parses_its_shared_font_and_decodes_its_shared_image_once() {
    const PAGES: usize = 6;
    let bytes = Arc::new(document(PAGES, false));
    let fresh: Vec<_> = (0..PAGES).map(|page| through_a_fresh_cache(&bytes, page)).collect();

    // Word count, find URLs and the like: text of every page.
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    assert_eq!(renderer.page_count(), PAGES);
    let fonts = font_loads_on_this_thread();
    for (page, (text, _)) in fresh.iter().enumerate() {
        assert_eq!(&renderer.filtered_text(page, Default::default()).expect("the page has text").plain_text(), text);
        assert!(text.contains(&format!("Page {}", page + 1)), "{text:?}");
    }
    assert_eq!(font_loads_on_this_thread() - fonts, 1, "the text pass parses the shared font once, not once per page");

    // Export, print and the like: every page rendered, then read as text.
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    let (fonts, images) = (font_loads_on_this_thread(), image_decodes_on_this_thread());
    for (page, (_, pixels)) in fresh.iter().enumerate() {
        let rendered = renderer.render(page_request(page, RequestKind::Pixels));
        assert!(rendered.error.is_none(), "{:?}", rendered.error);
        assert!(rendered.rgba == *pixels, "page {} renders as it does through a fresh cache", page + 1);
    }
    assert_eq!(font_loads_on_this_thread() - fonts, 1, "the render pass parses the shared font once");
    assert_eq!(image_decodes_on_this_thread() - images, 1, "the render pass decodes the shared image once");
    // The pool's text requests read through the cache its renders use.
    for (page, (text, _)) in fresh.iter().enumerate() {
        let read = renderer.render(page_request(page, RequestKind::Text));
        assert_eq!(read.text.as_ref().map(|t| t.plain_text()).as_ref(), Some(text));
        let glyphs = renderer.render(page_request(page, RequestKind::Glyphs));
        assert!(glyphs.glyphs.is_some_and(|g| !g.glyphs.is_empty()), "{:?}", glyphs.error);
    }
    assert_eq!(font_loads_on_this_thread() - fonts, 1, "text and glyph requests use the font the renders parsed");
}

#[test]
fn a_cache_kept_for_a_document_starts_afresh_once_it_holds_too_many_fonts() {
    // Every page has a font of its own: kept for the whole pass, they would all stay parsed.
    let pages = MAX_CACHED_FONTS + 8;
    let bytes = Arc::new(document(pages, true));
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    let mut most = 0;
    for page in 0..pages {
        let text = renderer.filtered_text(page, Default::default()).expect("the page has text").plain_text();
        assert!(text.contains(&format!("Page {}", page + 1)), "{text:?}");
        most = most.max(renderer.cached_fonts());
    }
    // Checked between pages: at most the cap and the one page read after it.
    assert!(most <= MAX_CACHED_FONTS + 1, "the cache held {most} fonts");
    // A fresh cache reads the next page as a fresh renderer does.
    let last = pages - 1;
    let rendered = renderer.render(page_request(last, RequestKind::Pixels));
    assert!(rendered.rgba == through_a_fresh_cache(&bytes, last).1);
}

/// How many caches this thread keeps for page renderers.
fn caches_on_this_thread() -> usize {
    DOC_CACHES.with(|caches| caches.borrow().len())
}

#[test]
fn a_renderer_stays_send_and_leaves_no_cache_behind() {
    // Export hands a renderer to its worker threads; the cache, which can't move, stays behind.
    fn send<T: Send>(_: &T) {}
    let bytes = Arc::new(document(2, false));
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    send(&renderer);
    let before = caches_on_this_thread();
    assert!(renderer.filtered_text(0, Default::default()).is_ok());
    assert_eq!(caches_on_this_thread(), before + 1);
    // Used on another thread, it reads through a cache of that thread's, dropped with it.
    let mut renderer = std::thread::scope(|s| {
        s.spawn(move || {
            let mut renderer = renderer;
            let fonts = font_loads_on_this_thread();
            assert!(renderer.filtered_text(1, Default::default()).is_ok());
            assert_eq!(caches_on_this_thread(), 1);
            assert_eq!(font_loads_on_this_thread() - fonts, 1, "a cache of this thread's");
            renderer
        })
        .join()
        .expect("the worker reads the page")
    });
    // Back here, its cache of this thread's is still there; dropping the renderer drops it.
    let fonts = font_loads_on_this_thread();
    assert!(renderer.filtered_text(1, Default::default()).is_ok());
    assert_eq!(font_loads_on_this_thread() - fonts, 0, "the font this thread parsed for it");
    drop(renderer);
    assert_eq!(caches_on_this_thread(), before);
    // A renderer dropped on another thread leaves its cache here holding the only reference to
    // its document: it goes when this thread next reads a page.
    let mut renderer = PageRenderer::new(bytes.clone(), RenderConfig::default());
    assert!(renderer.filtered_text(0, Default::default()).is_ok());
    std::thread::spawn(move || drop(renderer)).join().expect("dropped elsewhere");
    assert_eq!(caches_on_this_thread(), before + 1);
    let mut other = PageRenderer::new(bytes, RenderConfig::default());
    assert!(other.filtered_text(0, Default::default()).is_ok());
    assert_eq!(caches_on_this_thread(), before + 1, "only the cache of the renderer still alive");
}

/// A one-page scan: an image of 1200 × 1200 samples (about 4 MB decoded), compressed, over the
/// whole 400 × 400 pt page.
pub(super) fn scan() -> Vec<u8> {
    const SIDE: usize = 1200;
    let samples: Vec<u8> = (0..SIDE * SIDE)
        .flat_map(|i| {
            let (x, y) = (i % SIDE, i / SIDE);
            [(x * 7 + y) as u8, (y * 3) as u8 ^ x as u8, ((x ^ y) * 13) as u8]
        })
        .collect();
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut z, &samples).expect("compressed in memory");
    let image = z.finish().expect("compressed in memory");
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Resources << /XObject << /Im 5 0 R >> >> >>".to_vec(),
        stream("", b"q 400 0 0 400 0 0 cm /Im Do Q"),
        stream(
            &format!("/Type /XObject /Subtype /Image /Width {SIDE} /Height {SIDE} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode"),
            &image,
        ),
    ])
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn two_workers_rendering_tiles_of_one_scan_decode_it_once() {
    use std::sync::Barrier;
    let bytes = Arc::new(scan());
    let pool = RenderPool::new(bytes.clone(), 2, RenderConfig::default());
    // Each worker takes one tile and waits at the render boundary; they go on together, so
    // both are drawing the scan at once (perf audit B2: zoomed into a scan, the tiles of a page
    // go to different workers).
    let (entered, release) = (Arc::new(Barrier::new(3)), Arc::new(Barrier::new(3)));
    let gate = || RenderGate {
        page: 0,
        shared_generation: true,
        claimed: Arc::default(),
        entered: entered.clone(),
        release: release.clone(),
        finished: Arc::new(Barrier::new(2)),
    };
    *lock(&pool.shared.render_gates) = vec![gate(), gate()];
    let tile = |x| RenderRequest { page: 0, tile: Some(Tile { x, y: 0, w: 200, h: 200 }), scale: 1.0, ..Default::default() };
    pool.set_queue(vec![tile(0), tile(200)]);
    entered.wait();
    release.wait();
    let mut tiles = [receive_before_deadline(&pool), receive_before_deadline(&pool)];
    tiles.sort_by_key(|page| page.request.tile.map(|t| t.x));
    assert_eq!(pool.shared.image_decodes.load(Ordering::Relaxed), 1, "the two workers decode the scan once between them");
    // As one renderer draws them.
    let mut renderer = PageRenderer::new(bytes, RenderConfig::default());
    for page in &tiles {
        assert!(page.error.is_none(), "{:?}", page.error);
        assert!(page.rgba == renderer.render(page.request).rgba, "the tile at {:?} draws as one renderer draws it", page.request.tile);
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_pool_worker_starts_a_fresh_cache_once_it_holds_too_many_fonts_and_keeps_its_images() {
    // Every page has a font of its own, and all draw one image.
    let pages = MAX_CACHED_FONTS + 8;
    let bytes = Arc::new(document(pages, true));
    let pool = RenderPool::new(bytes.clone(), 1, RenderConfig::default());
    let mut renderer = PageRenderer::new(bytes, RenderConfig::default());
    for page in 0..pages {
        pool.set_queue(vec![page_request(page, RequestKind::Text), page_request(page, RequestKind::Pixels)]);
        for _ in 0..2 {
            let read = receive_before_deadline(&pool);
            assert!(read.error.is_none(), "{:?}", read.error);
            match read.request.kind {
                RequestKind::Text => assert!(read.text.is_some_and(|t| t.plain_text().contains(&format!("Page {}", page + 1)))),
                _ => assert!(read.rgba == renderer.render(read.request).rgba, "page {} draws as one renderer draws it", page + 1),
            }
        }
    }
    assert_eq!(pool.shared.image_decodes.load(Ordering::Relaxed), 1, "a fresh cache keeps the decoded images it shares");
}
