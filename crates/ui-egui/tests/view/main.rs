//! UI integration tests for the page view: scrolling, zoom, layouts, split view, pointer input and
//! the control channel.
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

mod animate;
mod control;
mod hidden_tab_caches;
mod pointer;
mod scroll_prefetch;
mod split_view;
mod split_view_edits;
mod split_view_find;
mod split_view_render;
mod spreads;
mod view;
mod viewer;
mod viewer_prefs;
