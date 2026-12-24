//! F-19: once the window is live, `open_bytes` hands the bytes to the background open worker, so
//! a large file no longer holds the window while it parses; every way a document opens behaves as
//! before apart from that.

// Test helpers: a failed setup should stop the test where it happened.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use super::*;
use std::time::Duration;

/// A `pages`-page PDF, each page saying its number.
fn pdf(pages: usize) -> Vec<u8> {
    pidf_engine::Session::new().create_blank(200.0, 300.0, pages).expect("a blank document").as_ref().clone()
}

/// A one-page PDF with `inner.pdf` (a two-page PDF) embedded in it.
fn with_attachment() -> Vec<u8> {
    let inner = pdf(2);
    let objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Names << /EmbeddedFiles << /Names [(inner.pdf) 5 0 R] >> >> >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> >>".to_vec(),
        [format!("<< /Type /EmbeddedFile /Length {} >>\nstream\n", inner.len()).as_bytes(), &inner, b"\nendstream"].concat(),
        b"<< /Type /Filespec /F (inner.pdf) /UF (inner.pdf) /EF << /F 4 0 R >> >>".to_vec(),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(o);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

/// A one-page PDF that needs the password `pw` to open.
fn encrypted() -> Vec<u8> {
    let mut session = pidf_engine::Session::new();
    let id = session.open("plain.pdf", None, std::sync::Arc::new(pdf(1)), None).expect("opens");
    let protection = pidf_engine::Protection { open_password: Some("pw".into()), ..Default::default() };
    session.apply(id, pidf_engine::Edit::Protect(protection)).expect("protects");
    session.save_bytes(id).expect("saves").as_ref().clone()
}

/// An app whose window is live: it has a context, as after its first frame.
fn live() -> PiDFApp {
    let mut app = PiDFApp::new();
    app.ctx = Some(egui::Context::default());
    app
}

/// Poll the open worker's replies until nothing is opening, failing after about 20 s.
fn settle(app: &mut PiDFApp) {
    for _ in 0..2_000 {
        app.poll_pending_opens();
        if !app.opens_pending() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("still opening: {} views, toast {:?}", app.views.len(), app.toast);
}

/// The call returns before the worker has even started preparing the file (it is held), with no
/// tab yet; the tab comes, in front, once the worker is done.
#[test]
fn a_live_open_of_bytes_returns_at_once_and_adds_the_tab_when_ready() {
    let mut app = live();
    let (gate, started, release, finished) = open_worker::prepare_gate();
    app.open_prepare_gate = Some(gate);
    app.open_bytes("big.pdf", None, pdf(3)).expect("handed to the worker");
    assert!(app.views.is_empty(), "nothing is opened on the calling thread");
    assert!(app.opens_pending());
    started.recv_timeout(Duration::from_secs(20)).expect("the worker prepares it");
    app.poll_pending_opens();
    assert!(app.views.is_empty(), "no half-made tab while it is prepared");
    release.send(()).expect("release the preparation");
    finished.recv_timeout(Duration::from_secs(20)).expect("prepared");
    settle(&mut app);
    assert_eq!(app.views.len(), 1);
    assert_eq!(app.active, Some(0));
    assert_eq!(app.session.get(app.views[0].id).expect("open").info.pages.len(), 3);
}

/// Before the first frame (files named at startup) and with `run_inline`, bytes open at once, as
/// before; on the web, which has no worker, they always do.
#[test]
fn before_the_first_frame_and_inline_bytes_open_at_once() {
    let mut app = PiDFApp::new();
    app.open_bytes("startup.pdf", None, pdf(1)).expect("opens");
    assert_eq!(app.views.len(), 1, "no context yet: opened here");
    let mut app = live();
    app.run_inline = true;
    app.open_bytes("inline.pdf", None, pdf(1)).expect("opens");
    assert_eq!(app.views.len(), 1, "run_inline: opened here");
    assert!(!app.opens_pending());
}

/// A file opened in the background (a startup file once the user has started working) leaves
/// the tab in front where it is, a PDF as well as a text file the worker hands back to convert.
#[test]
fn a_background_open_keeps_the_tab_in_front_converted_or_not() {
    let mut app = live();
    app.open_bytes("front.pdf", None, pdf(1)).expect("handed on");
    settle(&mut app);
    assert_eq!(app.active, Some(0));
    app.open_bytes_with_focus("behind.pdf", None, pdf(2), false).expect("handed on");
    app.open_bytes_with_focus("notes.txt", None, b"Minutes of the meeting".to_vec(), false).expect("handed on");
    assert_eq!(app.views.len(), 1);
    settle(&mut app);
    assert_eq!(app.views.len(), 3, "both opened, the text file converted to a PDF");
    assert_eq!(app.active, Some(0), "the tab in front stays in front");
    // Asked for in front, a converted file comes to the front.
    app.open_bytes("more.txt", None, b"More minutes".to_vec()).expect("handed on");
    settle(&mut app);
    assert_eq!(app.views.len(), 4);
    assert_eq!(app.active, Some(3));
}

/// An open that fails, or whose password prompt is cancelled, adds no tab, and says why.
#[test]
fn an_open_that_fails_or_is_cancelled_leaves_no_tab() {
    let mut app = live();
    app.open_bytes("broken.pdf", None, b"%PDF-1.7\nthis is not a document".to_vec()).expect("handed on");
    settle(&mut app);
    assert!(app.views.is_empty(), "no half-made tab");
    assert!(app.toast.as_ref().is_some_and(|(t, _)| t.contains("broken.pdf")), "said why: {:?}", app.toast);
    app.open_bytes("secret.pdf", None, encrypted()).expect("handed on");
    settle(&mut app);
    assert!(app.views.is_empty());
    assert_eq!(app.password_prompt.as_ref().map(|p| p.name.as_str()), Some("secret.pdf"), "asks for its password");
    app.submit_password(None);
    settle(&mut app);
    assert!(app.views.is_empty(), "cancelled: no tab");
    assert!(app.password_prompt.is_none());
}

/// An encrypted file opened live asks for its password once the worker has read it, a wrong one
/// asks again, and the right one opens it.
#[test]
fn an_encrypted_file_opened_live_asks_for_its_password_and_opens_with_it() {
    let mut app = live();
    app.open_bytes("secret.pdf", None, encrypted()).expect("handed on");
    settle(&mut app);
    assert!(app.password_prompt.is_some());
    app.submit_password(Some("wrong".into()));
    settle(&mut app);
    assert!(app.views.is_empty());
    assert!(app.password_prompt.as_ref().is_some_and(|p| p.error.is_some()), "asks again, saying it was wrong");
    app.submit_password(Some("pw".into()));
    settle(&mut app);
    assert_eq!(app.views.len(), 1);
    assert!(app.password_prompt.is_none());
}

/// An attachment opened twice in quick succession, before its first open finishes, gets one
/// tab, which belongs to it: opening it a third time brings that tab to the front.
#[test]
fn an_attachment_opened_twice_quickly_gets_one_tab() {
    let mut app = live();
    app.open_bytes("host.pdf", None, with_attachment()).expect("handed on");
    settle(&mut app);
    let host = app.views[0].id;
    let (gate, started, release, finished) = open_worker::prepare_gate();
    app.open_prepare_gate = Some(gate);
    // A new worker picks up the gate: the first one was started without it.
    app.open_worker = None;
    app.attachment_action(host, 0, true);
    started.recv_timeout(Duration::from_secs(20)).expect("the worker prepares it");
    app.attachment_action(host, 0, true);
    release.send(()).expect("release the preparation");
    finished.recv_timeout(Duration::from_secs(20)).expect("prepared");
    settle(&mut app);
    assert_eq!(app.views.len(), 2, "one tab for the attachment");
    assert_eq!(app.views[1].from_attachment, Some((host, "inner.pdf".to_string())));
    app.active = Some(0);
    app.attachment_action(host, 0, true);
    assert_eq!((app.views.len(), app.active), (2, Some(1)), "its tab comes to the front");
}

/// Closing the window while the worker prepares a file: the app goes, the worker finishes into a
/// reply nobody reads, and nothing crashes.
#[test]
fn closing_the_window_during_an_open_does_not_crash() {
    let mut app = live();
    let (gate, started, release, finished) = open_worker::prepare_gate();
    app.open_prepare_gate = Some(gate);
    app.open_bytes("big.pdf", None, pdf(3)).expect("handed on");
    started.recv_timeout(Duration::from_secs(20)).expect("the worker prepares it");
    eframe::App::on_exit(&mut app, None);
    drop(app);
    release.send(()).expect("release the preparation");
    finished.recv_timeout(Duration::from_secs(20)).expect("the worker finishes without the app");
}

/// A file named twice in quick succession (Open With, a recent file, the single-instance
/// hand-off: all name a path) gets one tab, as before F-19: the second request joins the open
/// under way.
#[test]
fn a_file_named_twice_quickly_gets_one_tab() {
    let path = std::env::temp_dir().join(format!("pidf-open-twice-{}.pdf", std::process::id()));
    std::fs::write(&path, pdf(2)).expect("write the file");
    let mut app = live();
    let (gate, started, release, finished) = open_worker::prepare_gate();
    app.open_prepare_gate = Some(gate);
    app.open_path(&path.to_string_lossy());
    started.recv_timeout(Duration::from_secs(20)).expect("the worker prepares it");
    app.open_path(&path.to_string_lossy());
    release.send(()).expect("release the preparation");
    finished.recv_timeout(Duration::from_secs(20)).expect("prepared");
    settle(&mut app);
    assert_eq!(app.views.len(), 1, "one tab");
    app.open_path(&path.to_string_lossy());
    assert!(!app.opens_pending(), "open already: its tab comes to the front");
    assert_eq!(app.views.len(), 1);
    let _ = std::fs::remove_file(path);
}
