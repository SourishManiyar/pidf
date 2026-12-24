//! A tab no pane shows lets go of its render pool's caches (its decoded images, its workers' font
//! caches) and keeps the pool's threads and its parse (step 5a): showing it again parses nothing
//! and decodes its images again as its pages need them. The active tab, and both documents of
//! split view, keep theirs.

use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use pidf_ui_egui::PiDFApp;

/// One 400 × 400 pt page covered by a 600 × 600 RGB image (uncompressed, about 1 MB decoded),
/// whose colours depend on `seed`.
fn scan_pdf(seed: u8) -> Vec<u8> {
    const SIDE: usize = 600;
    let samples: Vec<u8> = (0..SIDE * SIDE)
        .flat_map(|i| {
            let (x, y) = (i % SIDE, i / SIDE);
            [(x as u8).wrapping_add(seed), (y as u8) ^ seed, ((x ^ y) as u8).wrapping_mul(3)]
        })
        .collect();
    let content = b"q 400 0 0 400 0 0 cm /Im Do Q";
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 400] /Contents 4 0 R /Resources << /XObject << /Im 5 0 R >> >> >>".to_vec(),
    ];
    let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
    stream.extend_from_slice(content);
    stream.extend_from_slice(b"\nendstream");
    objects.push(stream);
    let mut image = format!(
        "<< /Type /XObject /Subtype /Image /Width {SIDE} /Height {SIDE} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
        samples.len()
    )
    .into_bytes();
    image.extend_from_slice(&samples);
    image.extend_from_slice(b"\nendstream");
    objects.push(image);
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}

fn harness(names: &'static [&'static str]) -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.run_inline = true;
        app.set_option("language", "en").unwrap();
        for (k, name) in names.iter().enumerate() {
            app.open_bytes(name, None, scan_pdf(k as u8 * 40)).unwrap();
        }
        app
    });
    h.run_steps(4);
    h
}

fn index(app: &PiDFApp, name: &str) -> usize {
    app.views.iter().position(|v| app.session.get(v.id).is_some_and(|d| d.name == name)).expect("tab open")
}

fn doc<'a>(app: &'a PiDFApp, name: &str) -> &'a pidf_engine::Document {
    app.session.get(app.views[index(app, name)].id).expect("open")
}

/// The bytes of decoded images `name`'s pool holds.
fn images(app: &PiDFApp, name: &str) -> usize {
    doc(app, name).renderer.decoded_image_bytes()
}

/// How many times `name`'s pool parsed its document.
fn parses(app: &PiDFApp, name: &str) -> u64 {
    doc(app, name).renderer.stats().parser_builds
}

/// `name`'s page is drawn and its image is cached.
fn drawn(app: &PiDFApp, name: &str) -> bool {
    app.views[index(app, name)].drawn_page_size(0).is_some() && images(app, name) > 0
}

/// Run frames until `ready`, rendering in between (renders arrive between frames).
fn wait(h: &mut Harness<'static, PiDFApp>, what: &str, ready: impl Fn(&PiDFApp) -> bool) {
    for _ in 0..600 {
        h.run_steps(1);
        if ready(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("timed out waiting for {what}");
}

fn show(h: &mut Harness<'static, PiDFApp>, name: &str) {
    h.get_by_role_and_label(Role::Tab, name).click();
    h.run_steps(2);
    assert_eq!(h.state().active, Some(index(h.state(), name)), "{name} is the active tab");
}

#[test]
fn a_hidden_tab_lets_go_of_its_images_and_parses_nothing_when_shown_again() {
    let mut h = harness(&["a.pdf", "b.pdf"]);
    wait(&mut h, "b.pdf drawn", |s| drawn(s, "b.pdf"));
    show(&mut h, "a.pdf");
    wait(&mut h, "a.pdf drawn", |s| drawn(s, "a.pdf"));
    // b.pdf is hidden now.
    wait(&mut h, "b.pdf to let go of its images", |s| images(s, "b.pdf") == 0);

    let (held, parsed, threads) = {
        let s = h.state();
        (images(s, "a.pdf"), parses(s, "a.pdf"), doc(s, "a.pdf").renderer.threads())
    };
    assert!(held >= 600 * 600 * 3, "a.pdf's image is cached decoded: {held} bytes");
    show(&mut h, "b.pdf");
    wait(&mut h, "b.pdf drawn again", |s| drawn(s, "b.pdf"));
    wait(&mut h, "a.pdf to let go of its images", |s| images(s, "a.pdf") == 0);
    assert_eq!(doc(h.state(), "a.pdf").renderer.threads(), threads, "its threads stay");
    assert_eq!(parses(h.state(), "a.pdf"), parsed, "and its parse");

    show(&mut h, "a.pdf");
    wait(&mut h, "a.pdf drawn again", |s| drawn(s, "a.pdf"));
    assert_eq!(parses(h.state(), "a.pdf"), parsed, "showing it again parses nothing");
    assert!(images(h.state(), "a.pdf") >= held, "its image is decoded again");
}

#[test]
fn the_active_tab_and_both_panes_of_split_view_keep_their_caches() {
    let mut h = harness(&["a.pdf", "b.pdf", "c.pdf"]);
    wait(&mut h, "c.pdf drawn", |s| drawn(s, "c.pdf"));
    show(&mut h, "a.pdf");
    wait(&mut h, "a.pdf drawn", |s| drawn(s, "a.pdf"));
    // The active tab keeps its caches, frame after frame.
    h.run_steps(30);
    assert!(images(h.state(), "a.pdf") > 0, "the active tab keeps its images");
    wait(&mut h, "c.pdf to let go of its images", |s| images(s, "c.pdf") == 0);

    // b.pdf split into the second pane, beside a.pdf.
    h.get_by_role_and_label(Role::Tab, "b.pdf").click_secondary();
    h.run_steps(2);
    h.get_by_label("Split right").click();
    h.run_steps(4);
    assert!(h.state().panes.split.is_some(), "split view is on");
    wait(&mut h, "both panes drawn", |s| drawn(s, "a.pdf") && drawn(s, "b.pdf"));
    h.run_steps(30);
    let s = h.state();
    assert!(images(s, "a.pdf") > 0 && images(s, "b.pdf") > 0, "neither pane's document lets go");
    assert_eq!(images(s, "c.pdf"), 0, "the hidden tab still holds nothing");

    // The first pane's tab is clicked: the second stays on screen, not active, and keeps its
    // caches.
    show(&mut h, "a.pdf");
    h.run_steps(30);
    assert!(images(h.state(), "b.pdf") > 0, "the pane not active keeps its images");
}
