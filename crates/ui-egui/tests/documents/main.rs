//! UI integration tests for whole documents: create, combine, organize, prepare, print, compare,
//! OCR, recovery and files.
//!
//! One of the area targets that split the shell's integration tests; they share `../common`
//! (the support helpers and the GPU lock). `perf.rs` keeps its own process: its frame-time
//! budgets would charge each measurement for the other tests running beside it.

// Each target uses part of the shared helpers.
#[allow(dead_code)]
#[path = "../common/mod.rs"]
mod common;
use common::gpu;
use common::support;

mod combine_grid;
mod compare;
mod create;
mod download_mime;
mod export;
mod folders;
mod ocr;
mod organize_drag;
mod pageboxes;
mod pickers;
mod portfolio;
mod prepare;
mod print;
mod print_custom_paper_names;
mod print_late_printer_list;
mod properties_session;
mod recent_files;
mod recognize_area;
mod recovery;
mod reload;
mod scan_clean;
mod snapshot_tabs;
