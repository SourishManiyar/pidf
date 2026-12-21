//! UI integration tests for editing page content: text and image editing, object selection, paste
//! and the editor taps.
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

mod editing;
mod editor_taps;
mod object_selection;
mod paste_ownership;
