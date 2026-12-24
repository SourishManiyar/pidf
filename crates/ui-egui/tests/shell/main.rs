//! UI integration tests for the shell: menus, commands, panels, preferences, themes, fonts,
//! accessibility, find and text selection.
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

mod accessibility;
mod camera;
mod column_select;
mod commands;
mod content;
mod customize;
mod dialog_chrome;
mod find_focus;
mod find_replace;
mod fonts;
mod installed_fonts;
mod layer_actions;
mod min_window;
mod panel_snapshots;
mod pinned_tools;
mod preferences_layout;
mod preferences_tabs;
mod reading_colors;
mod search_position;
mod side_panels;
mod status_layers;
mod text_select;
mod theme;
mod theme_button;
mod ui;
