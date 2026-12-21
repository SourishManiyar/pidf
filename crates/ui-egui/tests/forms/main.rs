//! UI integration tests for forms, Fill & Sign, signing, XFA, JavaScript and document actions.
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

mod actions;
mod bulk_fields;
mod buttons;
mod date_format;
mod field_triggers;
mod fill_sign;
mod forms;
mod identity;
mod javascript;
mod open_action;
mod protect;
mod script_noop;
mod signing;
mod trust_signer;
mod xfa;
