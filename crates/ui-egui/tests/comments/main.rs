//! UI integration tests for comments, markup, stamps and redaction, bookmarks, attachments and
//! links.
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

mod attach_picker_target;
mod attachment_row;
mod bookmark_position;
mod bookmarks;
mod citation_preview;
mod comment_pin;
mod comments;
mod document_links;
mod inferred_preview;
mod link_preview;
mod links;
mod marks;
mod pdf_links;
mod redact;
mod stamps;
