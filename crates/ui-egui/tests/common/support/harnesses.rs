//! Test harnesses that several modules built the same way.
use super::fixtures;
use egui_kittest::Harness;
use pidf_ui_egui::PiDFApp;

/// The form fixture with its work done inline and the left panel closed.
pub fn form_inline() -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|_cc| {
        let mut app = PiDFApp::new();
        app.run_inline = true;
        app.set_option("language", "en").unwrap();
        app.open_bytes("form.pdf", None, include_bytes!("../../data/form.pdf").to_vec()).unwrap();
        app.set_option("left", "closed").unwrap();
        app
    });
    h.run_steps(4);
    h
}

/// The form fixture, as the print dialog tests open it.
pub fn form() -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(|_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("form.pdf", None, include_bytes!("../../data/form.pdf").to_vec()).unwrap();
        app
    });
    h.run_steps(4);
    h
}

/// [`fixtures::CONTRACT`], with exports and saves going to `dir`.
pub fn contract(dir: std::path::PathBuf) -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.open_bytes("contract.pdf", None, fixtures::CONTRACT.to_vec()).expect("opens");
        app.set_option("left", "closed").unwrap();
        app.export_dir_override = Some(dir.to_string_lossy().into_owned());
        app.save_override = Some(dir.join("contract_signed.pdf").to_string_lossy().into_owned());
        app
    });
    h.run_steps(6);
    h
}
