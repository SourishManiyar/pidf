//! Timing of edits and Save on a large file (perf audit A1/A2): not a test of behaviour, so it is
//! ignored by default. Run it on a file of your own (never commit a large one, AGENTS.md §2):
//!
//! ```text
//! PIDF_PERF_PDF=/path/to/big.pdf cargo test -p pidf-engine --lib perf_bench -- --ignored --nocapture
//! ```
//!
//! The file needs a comment (page 1, first), a text field named `field1` and at least 6 pages.
//! Each operation prints its wall time, the process's peak resident memory during it (Linux:
//! reset through `/proc/self/clear_refs` before it), and what it counted: documents opened by
//! pidf-cos, documents parsed by the renderer (pool workers included) and whole files written
//! (each a buffer the size of the file). "Redraw" is the first raster of the edited page after
//! the edit, through the document's render pool.

use crate::{DocId, Edit, FieldValue, Session};
use std::sync::Arc;
use std::time::Instant;

struct Counts {
    opens: u64,
    parses: u64,
    writes: u64,
}

fn counts() -> Counts {
    Counts { opens: pidf_cos::Document::opens_total(), parses: pidf_render::parses_total(), writes: pidf_cos::writes_total() }
}

/// Peak resident memory since the last reset, in MB, and reset it. `None` off Linux or where
/// `/proc` can't be written.
fn peak_mb_and_reset() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kb: u64 = status.lines().find(|l| l.starts_with("VmHWM:"))?.split_whitespace().nth(1)?.parse().ok()?;
    std::fs::write("/proc/self/clear_refs", "5").ok()?;
    Some(kb / 1024)
}

fn redraw(s: &Session, id: DocId, page: usize) -> u128 {
    let start = Instant::now();
    let Some(doc) = s.get(id) else { return 0 };
    doc.renderer.set_queue(vec![pidf_render::RenderRequest { page, scale: 1.0, ..Default::default() }]);
    loop {
        if let Some(p) = doc.renderer.try_recv() {
            assert!(p.error.is_none(), "{:?}", p.error);
            return start.elapsed().as_millis();
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(120), "no render");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn measure(label: &str, run: impl FnOnce()) {
    let _ = peak_mb_and_reset();
    let before = counts();
    let start = Instant::now();
    run();
    let ms = start.elapsed().as_millis();
    let after = counts();
    let peak = peak_mb_and_reset().map_or_else(|| "?".into(), |m| m.to_string());
    println!(
        "| {label} | {ms} ms | {peak} MB | {} cos + {} hayro | {} |",
        after.opens - before.opens,
        after.parses - before.parses,
        after.writes - before.writes
    );
}

#[test]
#[ignore = "timing on a large file of your own: set PIDF_PERF_PDF"]
fn perf_bench() {
    let Ok(path) = std::env::var("PIDF_PERF_PDF") else {
        println!("PIDF_PERF_PDF not set; nothing measured");
        return;
    };
    let bytes = Arc::new(std::fs::read(&path).unwrap());
    let size = bytes.len();
    let out = std::env::temp_dir().join("pidf-perf-bench-out.pdf");
    let mut s = Session::new();
    println!("file: {} MB", size / (1024 * 1024));
    println!("| operation | wall | peak RSS | parses | whole-file writes |");
    println!("|---|---|---|---|---|");
    let mut id = None;
    measure("open", || id = Some(s.open("big.pdf", Some(path.clone()), bytes, None).unwrap()));
    let id = id.unwrap();
    measure("first raster, page 1", || {
        redraw(&s, id, 0);
    });
    measure("first raster, page 6", || {
        redraw(&s, id, 5);
    });
    measure("comment edit", || s.apply(id, Edit::SetAnnotationContents { page: 0, index: 0, text: "Edited comment".into() }).unwrap());
    measure("  redraw page 1", || {
        redraw(&s, id, 0);
    });
    measure("form-field edit", || s.apply(id, Edit::SetFieldValue { name: "field1".into(), value: FieldValue::Text("typed".into()) }).unwrap());
    measure("  redraw page 1", || {
        redraw(&s, id, 0);
    });
    measure("content edit", || {
        let text = crate::AddedText { rect: [36.0, 100.0, 300.0, 130.0], text: "Added text".into(), ..Default::default() };
        s.apply(id, Edit::AddText { page: 5, text }).unwrap();
    });
    measure("  redraw page 6", || {
        redraw(&s, id, 5);
    });
    // Save in its three parts, so the disk's flush (which varies run to run) stays apart.
    let mut saved = None;
    measure("Save: serialize + check", || {
        let bytes = s.save_bytes(id).unwrap();
        s.check_save(id, &bytes).unwrap();
        saved = Some(bytes);
    });
    let saved = saved.unwrap();
    measure("Save: write + fsync", || {
        use std::io::Write;
        let mut f = std::fs::File::create(&out).unwrap();
        f.write_all(&saved).unwrap();
        f.sync_all().unwrap();
    });
    measure("Save: mark saved (reopen)", || s.mark_saved(id, saved, Some(out.to_string_lossy().into_owned())).unwrap());
    measure("  redraw page 6", || {
        redraw(&s, id, 5);
    });
    let _ = std::fs::remove_file(&out);
}
