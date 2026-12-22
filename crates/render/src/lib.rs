//! pidf-render — page rasterization and document inspection.
//!
//! **Bootstrap status (see ADR-0004):** rasterization goes straight through the `hayro` crate
//! (hayro-interpret + vello_cpu). Inspection reads the lazy `pidf-cos` reader's objects in place,
//! the same reader that edits and saves. The renderer is replaced by `model` and the DisplayList
//! design in M1–M2. The public API is what the engine and UI rely on, so the swap stays internal
//! to this crate.

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod inspect;
mod link_area;
mod pixels;
mod raster;
mod reading;
mod structure;
mod system_font;
#[cfg(test)]
mod test_doc;
pub mod text;
pub mod transition;

pub use inspect::{
    Annotation, Annotations, Attachment, AttachmentSource, DestView, DocInfo, Field, FieldKind, FontInfo, Layer, LayerItem, LayerOp, LayerRow, Link,
    LinkTarget, Links, LinksOnPage, MAX_DEST_NAME_BYTES, MAX_GROUP_DEPTH, MAX_NAMED_DESTINATIONS, NamedDestination, NamedDestinations, OutlineItem,
    PageInfo, PageTransition, Popup, Portfolio, PortfolioView, RemoteDestination, ReviewStates, TransitionStyle, Xfa, attachment_data,
    attachment_data_from, check_pages, fill_group_text, group_primaries, inspect, inspect_fonts, inspect_for_rendering, inspect_with_cos,
    link_list_reads, link_replies, named_destination, named_destinations, pretty_date, thread_tops,
};
pub use link_area::{MAX_LINK_QUADS, MAX_URI_BASE_BYTES, link_quads, quad_contains, resolve_uri};
pub use pixels::Pixels;
pub use raster::{
    KeptImages, MAX_PIXELS, MAX_SIDE, PRINT_TAG, PageRenderer, ParsedPdf, PoolWatch, RenderConfig, RenderPool, RenderRequest, RenderStats,
    RenderWarning, RenderedPage, RequestKind, Retiring, Tile, device_pixels, effective_scale, image_decodes_total, parses_on_this_thread,
    parses_total,
};
pub use reading::{DARK_GAMMA_DEFAULT, DARK_GAMMA_RANGE, ReadingColors, ReadingParams};
pub use text::{PageText, TextGlyph};

/// Errors surfaced to the user when a document cannot be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the file is not a readable PDF: {0}")]
    Invalid(String),
    #[error("the document is protected by a password")]
    NeedsPassword,
    #[error("the password is incorrect")]
    WrongPassword,
    #[error("{0}")]
    Unsupported(String),
}

#[cfg(test)]
mod lab_bradford_tests;
