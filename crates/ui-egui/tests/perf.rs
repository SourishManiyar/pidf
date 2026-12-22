//! Frame-time budget on a 500-page document (parity view.large-document-performance): scrolling
//! continuously must keep the UI's own per-frame work far below a 60 fps frame. Rendering runs on
//! worker threads and is not part of the measurement.

use egui_kittest::Harness;
use pidf_ui_egui::PiDFApp;

/// The one-minute load average, where the OS reports it (macOS `vm.loadavg`, Linux
/// `/proc/loadavg`).
fn load_average() -> Option<f64> {
    if let Ok(s) = std::fs::read_to_string("/proc/loadavg") {
        return s.split_whitespace().next()?.parse().ok();
    }
    let out = std::process::Command::new("sysctl").args(["-n", "vm.loadavg"]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim_matches(|c: char| c == '{' || c == '}' || c.is_whitespace()).split_whitespace().next()?.parse().ok()
}

/// Frame budgets only mean something on a machine that isn't overcommitted: with the load
/// average above twice the core count (other builds running), skip and say so.
fn overloaded() -> bool {
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get) as f64;
    match load_average() {
        Some(l) if l > 2.0 * cores => {
            eprintln!("PERF skipped: load average {l:.0} on {cores} cores; frame budgets need a quiet machine");
            true
        }
        _ => false,
    }
}

/// The budget tests take turns: each starts render workers, and measuring one while another
/// runs would charge it for the other's work on a small CI machine.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Generous for debug builds and shared CI machines; release builds are ~10× faster.
const BUDGET: std::time::Duration = std::time::Duration::from_millis(40);

/// The average frame over `frames` steps, best of up to three rounds: another process taking the
/// CPU only ever adds time, so the fastest round is the closest to the UI's own cost, and a real
/// regression is over budget in every round. Later rounds run only when a round is over budget.
fn best_average(label: &str, frames: usize, mut step: impl FnMut(usize)) -> std::time::Duration {
    let mut best = std::time::Duration::MAX;
    for round in 1..=3 {
        let start = std::time::Instant::now();
        let mut worst = std::time::Duration::ZERO;
        for f in 0..frames {
            let t = std::time::Instant::now();
            step(f);
            worst = worst.max(t.elapsed());
        }
        let avg = start.elapsed() / frames as u32;
        eprintln!("PERF {label} round {round}: avg frame {avg:?}, worst {worst:?}");
        best = best.min(avg);
        if best < BUDGET {
            break;
        }
    }
    best
}

/// `n` text pages with a few comments each, so panels and overlays have work to do.
fn big(n: usize) -> Vec<u8> {
    let mut objs: Vec<String> = vec!["<< /Type /Catalog /Pages 2 0 R >>".into()];
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 3 * i)).collect();
    objs.push(format!("<< /Type /Pages /Kids [{}] /Count {n} /MediaBox [0 0 612 792] >>", kids.join(" ")));
    objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into());
    for i in 0..n {
        objs.push(format!(
            "<< /Type /Page /Parent 2 0 R /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> >> /Annots [{} 0 R] >>",
            5 + 3 * i,
            6 + 3 * i
        ));
        let body: String =
            (0..40).map(|l| format!("BT /F1 10 Tf 72 {} Td (Page {} line {l} with some words to lay out) Tj ET\n", 720 - l * 15, i + 1)).collect();
        objs.push(format!("<< /Length {} >>\nstream\n{body}\nendstream", body.len()));
        objs.push("<< /Type /Annot /Subtype /Square /Rect [72 72 144 144] /C [1 0 0] /T (Ada) /Contents (Check) >>".into());
    }
    pdf(objs)
}

fn pdf(objs: Vec<String>) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offs = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offs.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let x = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offs {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

/// Named roots, none with replies: the panel still looks up every root's thread.
fn named_comments(n: usize) -> Vec<u8> {
    let annots: Vec<String> = (0..n).map(|i| format!("{} 0 R", i + 4)).collect();
    let mut objs = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Annots [{}] >>", annots.join(" ")),
    ];
    for i in 0..n {
        objs.push(format!(
            "<< /Type /Annot /Subtype /Square /Rect [72 72 144 144] /C [1 0 0] /T (Ada) /NM (root-{i}) /Contents (Review note {i}) >>"
        ));
    }
    pdf(objs)
}

#[test]
fn collapsed_comments_with_ten_thousand_named_roots_stay_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = named_comments(10_000);
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("review.pdf", None, bytes).expect("opens");
        app.set_option("left", "closed").unwrap();
        app.set_option("panel", "comments").unwrap();
        app.views[0].comments.collapsed_pages = vec![0];
        app
    });
    h.run_steps(4);
    {
        let state = h.state();
        let info = &state.session.get(state.views[0].id).unwrap().info;
        assert_eq!(info.pages.len(), 1);
        assert_eq!(info.annotations.len(), 10_000);
        for a in &info.annotations {
            assert_eq!(a.name.as_deref(), Some(format!("root-{}", a.index).as_str()));
            assert!(a.in_reply_to.is_none());
            assert!(a.state.is_none());
        }
        assert_eq!(state.views[0].comments.collapsed_pages, [0]);
    }
    // Folding removes card layout cost, so this measures filtering and thread lookup work.
    let avg = best_average("collapsed named comments", 30, |_| h.step());
    assert!(avg < BUDGET, "collapsed comments: average frame {avg:?}");
}

#[test]
fn scrolling_a_500_page_document_stays_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = big(500);
    let t0 = std::time::Instant::now();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("big.pdf", None, bytes).expect("opens");
        app
    });
    h.run_steps(4);
    eprintln!("PERF open {:?}", t0.elapsed());
    // Scroll through the document: 200 frames, jumping ~2 pages per frame.
    let avg = best_average("scroll", 200, |f| {
        h.state_mut().views[0].goto = Some(((f * 5) / 2 % 500, 0.3));
        h.step();
    });
    assert!(avg < BUDGET, "average frame {avg:?}");
}

/// Measures real wheel events and their idle frames, separately from page-jump scheduling.
#[test]
fn regular_wheel_input_on_500_pages_stays_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = big(500);
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).with_step_dt(1.0 / 60.0).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("wheel-budget.pdf", None, bytes).expect("opens");
        for (key, value) in [("left", "closed"), ("panel", "none"), ("layout", "continuous"), ("zoom", "200"), ("animation_effects", "on")] {
            app.set_option(key, value).unwrap();
        }
        app
    });
    h.run_steps(8);
    h.hover_at(h.state().views[0].viewport_rect().center());
    h.run_steps(2);
    let start = h.state().views[0].current;
    let average = best_average("wheel input", 200, |frame| {
        if frame % 3 == 0 {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -1.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
                source: egui::MouseWheelSource::Unknown,
            });
        }
        h.step();
    });
    assert!(h.state().views[0].current > start, "wheel events must actually move through the document");
    assert!(average < BUDGET, "wheel input: average frame {average:?}");
}

#[test]
fn panels_with_hundreds_of_items_stay_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = big(500);
    for panel in ["comments", "pages", "fields"] {
        let b = bytes.clone();
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
            let mut app = PiDFApp::new();
            app.set_option("language", "en").unwrap();
            app.open_bytes("big.pdf", None, b).expect("opens");
            app.set_option("panel", panel).unwrap();
            app
        });
        h.run_steps(4);
        let avg = best_average(panel, 100, |f| {
            h.state_mut().views[0].goto = Some(((f * 5) % 500, 0.3));
            h.step();
        });
        assert!(avg < BUDGET, "{panel}: average frame {avg:?}");
    }
}

/// The Pages panel builds only the thumbnails near what it shows, so on a document ten times
/// longer than the one above it adds next to nothing to a frame. Blank pages keep opening it
/// cheap; the current page jumps 50 pages a frame and the panel follows it. Besides the budget,
/// the frame with the panel is held to the same document's frame without it: the page view has
/// per-page work of its own, and laying out every thumbnail took over twice that.
#[test]
fn the_pages_panel_on_5000_pages_stays_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bytes = PiDFApp::new().session.create_blank(612.0, 792.0, 5_000).expect("a blank document");
    let frame = |panel: &'static str| {
        let b = bytes.as_ref().clone();
        let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
            let mut app = PiDFApp::new();
            app.set_option("language", "en").unwrap();
            app.open_bytes("long.pdf", None, b).expect("opens");
            app.set_option("panel", panel).unwrap();
            app
        });
        h.run_steps(4);
        best_average(&format!("5000 pages, panel {panel}"), 100, |f| {
            h.state_mut().views[0].goto = Some(((f * 50) % 5_000, 0.3));
            h.step();
        })
    };
    let without = frame("none");
    let with = frame("pages");
    assert!(with < BUDGET, "pages panel on 5000 pages: average frame {with:?}");
    let allowed = without * 2 + std::time::Duration::from_millis(2);
    assert!(with < allowed, "the pages panel costs more than the page view: {with:?} with it, {without:?} without");
}

// ---------------------------------------------------------------------------------------------
// Perf audit E2: the cases above didn't cover two-up layout, live find, tiled zoom, idle
// wakeups, and edits and Save on a large file. They are the baseline the later perf steps are
// measured against. Each prints its numbers (`PERF …`, run with `--nocapture`); each asserts
// only counts and generous bounds, so it doesn't flake on a busy machine.
// ---------------------------------------------------------------------------------------------

/// A harness on `bytes`, opened as `name`, the left panel closed, in a 1400 × 900 window.
fn opened(name: &'static str, bytes: Vec<u8>, options: &'static [(&'static str, &'static str)]) -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes(name, None, bytes).expect("opens");
        app.set_option("left", "closed").unwrap();
        for (key, value) in options {
            app.set_option(key, value).unwrap();
        }
        app
    });
    h.run_steps(4);
    h
}

/// Step frames until nothing waits to be drawn, failing after `limit`; how long it took.
fn settle_within(h: &mut Harness<'static, PiDFApp>, what: &str, limit: std::time::Duration) -> std::time::Duration {
    let start = std::time::Instant::now();
    loop {
        h.step();
        if !h.state().render_pending() {
            return start.elapsed();
        }
        assert!(start.elapsed() < limit, "{what}: pages still waiting to be drawn after {limit:?}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// The active document's render-pool counters.
fn pool_stats(h: &Harness<'static, PiDFApp>) -> pidf_render::RenderStats {
    let app = h.state();
    app.session.get(app.views[0].id).expect("the document is open").renderer.stats()
}

/// Two-up continuous layout lays out pages in pairs; on 1,500 pages scrolling must stay as cheap
/// per frame as the single-column view above.
#[test]
fn two_up_layout_on_1500_pages_stays_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut h = opened("two-up.pdf", big(1_500), &[("panel", "none"), ("layout", "two-up")]);
    let avg = best_average("two-up 1500 pages", 200, |f| {
        h.state_mut().views[0].goto = Some(((f * 15) % 1_500, 0.3));
        h.step();
    });
    assert!(avg < BUDGET, "two-up on 1500 pages: average frame {avg:?}");
}

/// Typing a query into the find bar searches as it is typed: each keystroke re-matches the
/// text layers already read, and the 500 pages' text is read once, not once per keystroke.
#[test]
fn live_find_on_500_pages_reads_each_page_once_and_stays_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut h = opened("find.pdf", big(500), &[("panel", "none")]);
    let _ = settle_within(&mut h, "find: first pages", std::time::Duration::from_secs(60));
    let before = pool_stats(&h).text_interpretations;
    // "line 7 with" is on every page once ("line 17 with" doesn't contain it).
    let query = "line 7 with";
    let start = std::time::Instant::now();
    let mut worst = std::time::Duration::ZERO;
    for end in 1..=query.len() {
        let t = std::time::Instant::now();
        h.state_mut().set_option("find", &query[..end]).unwrap();
        h.step();
        worst = worst.max(t.elapsed());
    }
    let typed = start.elapsed();
    let mut frames = 0_u32;
    let searched = loop {
        let t = std::time::Instant::now();
        h.step();
        worst = worst.max(t.elapsed());
        frames += 1;
        let done = h.state().views[0].find.as_ref().map_or(0, |f| f.searched_pages.len());
        if done == 500 || start.elapsed() > std::time::Duration::from_secs(180) {
            break done;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let total = start.elapsed();
    let matches = h.state().views[0].find.as_ref().map_or(0, |f| f.matches.len());
    let read = pool_stats(&h).text_interpretations - before;
    eprintln!(
        "PERF live find 500 pages: typed {} keystrokes in {typed:?}, all pages searched after {total:?} ({frames} more frames), worst frame {worst:?}, {matches} matches, {read} page texts read",
        query.len()
    );
    assert_eq!(searched, 500, "every page searched within 180 s");
    assert_eq!(matches, 500);
    assert!(read <= 2 * 500, "each page's text is read about once, not once per keystroke: {read} reads");
}

/// One page holding a `w` × `h` RGB image, drawn over the whole page, for the zoom test.
fn image_page(w: u32, hgt: u32) -> Vec<u8> {
    LargeFile::build(1, w, hgt).bytes
}

/// Zoomed far in, a page is drawn in tiles; the tiles share one decode of its image (B2), and
/// panning over the cached tiles stays within the frame budget.
#[test]
fn tiled_zoom_decodes_the_image_once_and_pans_within_the_frame_budget() {
    if overloaded() {
        return;
    }
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut h = opened("zoom.pdf", image_page(1600, 1200), &[("panel", "none")]);
    let _ = settle_within(&mut h, "zoom: first draw", std::time::Duration::from_secs(60));
    let (decodes, tiles) = (pidf_render::image_decodes_total(), pool_stats(&h).tile_requests);
    h.state_mut().set_option("zoom", "1600").unwrap();
    let sharp = settle_within(&mut h, "zoom: tiles at 1600%", std::time::Duration::from_secs(120));
    let tiles = pool_stats(&h).tile_requests - tiles;
    let decoded = pidf_render::image_decodes_total() - decodes;
    eprintln!("PERF tiled zoom 1600%: tiles drawn after {sharp:?}, {tiles} tile requests, {decoded} image decodes");
    assert!(tiles > 1, "at 1600% the page is drawn in tiles");
    assert!(decoded <= 2, "the tiles share the image's decode: {decoded} decodes");
    let avg = best_average("pan at 1600%", 60, |f| {
        h.state_mut().views[0].goto = Some((0, (f % 20) as f32 / 20.0));
        h.step();
    });
    assert!(avg < BUDGET, "panning at 1600%: average frame {avg:?}");
}

/// Once the pages are drawn and nothing moves, the window asks to be woken rarely: an event loop
/// that sleeps for each frame's repaint delay wakes about once a second at most (F-07's fallback,
/// file and theme checks), not every frame.
#[test]
fn an_idle_window_wakes_at_most_about_once_a_second() {
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut h = opened("idle.pdf", big(20), &[("panel", "none")]);
    let _ = settle_within(&mut h, "idle: first pages", std::time::Duration::from_secs(60));
    h.run_steps(4);
    // As an event loop does: after each frame, sleep for the delay it asked for (or until the
    // window is over) and run a frame when it ends.
    let window = std::time::Duration::from_secs(4);
    let start = std::time::Instant::now();
    let mut wakeups = 0_u32;
    let mut immediate = 0_u32;
    loop {
        let delay = h.output().viewport_output.get(&egui::ViewportId::ROOT).map_or(std::time::Duration::MAX, |v| v.repaint_delay);
        let left = window.saturating_sub(start.elapsed());
        if delay >= left {
            break;
        }
        if delay.is_zero() {
            immediate += 1;
        }
        std::thread::sleep(delay.max(std::time::Duration::from_millis(1)));
        h.step();
        wakeups += 1;
    }
    let per_second = f64::from(wakeups) / window.as_secs_f64();
    eprintln!("PERF idle: {wakeups} wakeups in {window:?} ({per_second:.2}/s), {immediate} asked for at once");
    assert!(per_second <= 2.0, "an idle window wakes at most about once a second: {per_second:.2}/s");
}

// ---------------------------------------------------------------------------------------------
// Edits and Save on a generated large file (perf audit A1, A2). The file is made at test time
// and never written to the repository (AGENTS.md §2).
// ---------------------------------------------------------------------------------------------

/// A generated image-heavy PDF: `pages` pages, each a `w` × `h` RGB image (Flate, partly
/// compressible noise, so decoding it is real work) under a line of Helvetica. Page 1 also has a
/// comment and a text field `field1`, neither with an appearance, so PiDF draws a display copy.
struct LargeFile {
    bytes: Vec<u8>,
}

impl LargeFile {
    fn build(pages: usize, w: u32, h: u32) -> Self {
        use std::io::Write as _;
        let mut out = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets: Vec<usize> = Vec::new();
        let mut put = |out: &mut Vec<u8>, num: usize, head: &[u8], stream: Option<&[u8]>| {
            if offsets.len() < num {
                offsets.resize(num, 0);
            }
            offsets[num - 1] = out.len();
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(head);
            if let Some(data) = stream {
                out.extend_from_slice(b"\nstream\n");
                out.extend_from_slice(data);
                out.extend_from_slice(b"\nendstream");
            }
            out.extend_from_slice(b"\nendobj\n");
        };
        // 1 catalog, 2 pages, 3 font, 4 comment, 5 field; then per page: page, content, image.
        let page_num = |i: usize| 6 + 3 * i;
        let kids: Vec<String> = (0..pages).map(|i| format!("{} 0 R", page_num(i))).collect();
        put(
            &mut out,
            1,
            b"<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [5 0 R] /DA (/Helv 12 Tf 0 g) /DR << /Font << /Helv 3 0 R >> >> >> >>",
            None,
        );
        put(&mut out, 2, format!("<< /Type /Pages /Kids [{}] /Count {pages} /MediaBox [0 0 612 792] >>", kids.join(" ")).as_bytes(), None);
        put(&mut out, 3, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>", None);
        put(&mut out, 4, b"<< /Type /Annot /Subtype /Square /Rect [72 650 200 740] /C [1 0 0] /T (Ada) /Contents (Check this) >>", None);
        put(
            &mut out,
            5,
            format!("<< /Type /Annot /Subtype /Widget /FT /Tx /T (field1) /Rect [300 680 540 704] /P {} 0 R /DA (/Helv 12 Tf 0 g) >>", page_num(0))
                .as_bytes(),
            None,
        );
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut row = Vec::with_capacity(w as usize * 3);
        for i in 0..pages {
            let annots = if i == 0 { " /Annots [4 0 R 5 0 R]" } else { "" };
            let page = format!(
                "<< /Type /Page /Parent 2 0 R /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> /XObject << /Im1 {} 0 R >> >>{annots} >>",
                page_num(i) + 1,
                page_num(i) + 2
            );
            put(&mut out, page_num(i), page.as_bytes(), None);
            let content = format!("q 612 0 0 792 0 0 cm /Im1 Do Q BT /F1 14 Tf 72 40 Td (Generated page {}) Tj ET", i + 1);
            put(&mut out, page_num(i) + 1, format!("<< /Length {} >>", content.len()).as_bytes(), Some(content.as_bytes()));
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            for y in 0..h {
                row.clear();
                for x in 0..w {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    for c in 0..3_u32 {
                        let base = (x / 16 + y / 16 + c * 85 + i as u32 * 13) as u8;
                        row.push(base.wrapping_add((seed >> (8 * c)) as u8 & 0x1F));
                    }
                }
                z.write_all(&row).unwrap();
            }
            let data = z.finish().unwrap();
            let head = format!(
                "<< /Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>",
                data.len()
            );
            put(&mut out, page_num(i) + 2, head.as_bytes(), Some(&data));
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len() + 1).as_bytes());
        for o in &offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", offsets.len() + 1).as_bytes());
        Self { bytes: out }
    }
}

/// How many 1600 × 1200 pages make the large file: about 127 MB (the pixels barely compress).
const LARGE_PAGES: usize = 22;

/// What one step of the large-file test cost.
struct Took {
    /// On the UI thread, in the call that made the change.
    call: std::time::Duration,
    /// Until the visible pages were drawn again.
    redraw: std::time::Duration,
    /// Images decoded to draw them again.
    decodes: u64,
    /// Whole-file buffers written, and documents the renderer parsed, on any thread.
    writes: u64,
    parses: u64,
}

fn took(h: &mut Harness<'static, PiDFApp>, label: &str, change: impl FnOnce(&mut PiDFApp)) -> Took {
    let (decodes, writes, parses) = (pidf_render::image_decodes_total(), pidf_cos::writes_total(), pidf_render::parses_total());
    let start = std::time::Instant::now();
    change(h.state_mut());
    let call = start.elapsed();
    let redraw = settle_within(h, label, std::time::Duration::from_secs(180));
    let t = Took {
        call,
        redraw,
        decodes: pidf_render::image_decodes_total() - decodes,
        writes: pidf_cos::writes_total() - writes,
        parses: pidf_render::parses_total() - parses,
    };
    eprintln!(
        "PERF large file, {label}: UI thread {:?}, visible pages drawn {:?} later, {} image decodes, {} whole-file writes, {} parses",
        t.call, t.redraw, t.decodes, t.writes, t.parses
    );
    t
}

/// One comment, one field and one content edit and one Save on a generated file of about 127 MB:
/// how long each holds the UI thread, how long until the visible pages are drawn again, and what
/// that redraw decoded. Visible pages an edit didn't touch keep their rasters, so only the edited
/// page is drawn again, and its picture, which no edit here touches, isn't decoded again.
#[test]
fn edits_and_save_on_a_127_mb_file() {
    let _turn = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let t0 = std::time::Instant::now();
    let file = LargeFile::build(LARGE_PAGES, 1600, 1200);
    let size = file.bytes.len();
    eprintln!("PERF large file: {} MB generated in {:?}", size / (1024 * 1024), t0.elapsed());
    assert!((100 * 1024 * 1024..=150 * 1024 * 1024).contains(&size), "the file is 100–150 MB: {size} bytes");
    let dir = std::env::temp_dir().join(format!("pidf-perf-large-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let saved_to = dir.join("large-saved.pdf");
    let t0 = std::time::Instant::now();
    let saved_path = saved_to.to_string_lossy().into_owned();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("large.pdf", None, file.bytes).expect("opens");
        app.set_option("left", "closed").unwrap();
        app.set_option("panel", "none").unwrap();
        app.save_override = Some(saved_path);
        app
    });
    h.run_steps(2);
    let opened = t0.elapsed();
    let first = settle_within(&mut h, "large file: first draw", std::time::Duration::from_secs(180));
    eprintln!("PERF large file: opened in {opened:?}, first pages drawn {first:?} later");

    let comment = took(&mut h, "comment edit", |app| {
        assert!(app.apply_edit(pidf_engine::Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited comment".into() }));
    });
    let field = took(&mut h, "field edit", |app| {
        assert!(app.apply_edit(pidf_engine::Edit::SetFieldValue { name: "field1".into(), value: pidf_engine::FieldValue::Text("typed".into()) }));
    });
    let content = took(&mut h, "content edit", |app| {
        let text = pidf_engine::AddedText { rect: [72.0, 500.0, 300.0, 530.0], text: "Added text".into(), ..Default::default() };
        assert!(app.apply_edit(pidf_engine::Edit::AddText { page: 0, text }));
    });
    let t0 = std::time::Instant::now();
    assert!(!h.state_mut().save_active_in_background(pidf_ui_egui::SaveTarget::InPlace), "a large file saves on a worker");
    let save_call = t0.elapsed();
    let mut frames = 0_u32;
    while h.state().saving() {
        h.step();
        frames += 1;
        assert!(t0.elapsed() < std::time::Duration::from_secs(180), "the save finishes");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let save_total = t0.elapsed();
    let _ = settle_within(&mut h, "after Save", std::time::Duration::from_secs(180));
    eprintln!("PERF large file, Save: UI thread {save_call:?}, written after {save_total:?} ({frames} frames)");
    let written = std::fs::metadata(&saved_to).map(|m| m.len()).unwrap_or(0);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(written as usize > size, "the saved file holds the original and the edits: {written} bytes");
    assert!(!h.state().session.get(h.state().views[0].id).unwrap().dirty, "saved");
    for (label, t) in [("comment", &comment), ("field", &field), ("content", &content)] {
        // One working file and its display copy at most. No edit here touches an image, so
        // drawing the pages again decodes none: the new pool keeps the old one's (A1 step 1).
        assert!(t.writes <= 2, "{label} edit: {} whole-file writes", t.writes);
        assert_eq!(t.decodes, 0, "{label} edit: images decoded again to redraw");
        assert!(t.call < std::time::Duration::from_secs(30), "{label} edit held the UI thread {:?}", t.call);
    }
}
