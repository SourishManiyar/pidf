//! Background page rasterization.
//!
//! A `RenderPool` parses lazily once and shares that immutable parser between workers. Render
//! caches stay worker-local. Requests carry a caller tag that is echoed back.
//!
//! **Robustness:** every page render runs under `catch_unwind`. A panic inside the renderer on a
//! malformed page yields an error and permanently retires the pool's shared parser generation.
//! Workers discard its caches/results and fall back to private parsers. There is no shared
//! rebuild loop, and a timed-out shared initialization is never started again in that pool.

use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, sync_channel};

#[cfg(test)]
mod radial_softmask_tests;
mod work_queue;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use work_queue::{ResultReceiver, WorkQueue};

use hayro::hayro_interpret::font::{FontData, FontQuery};
use hayro::hayro_interpret::hayro_cmap::CidFamily;
use hayro::hayro_interpret::{InterpreterSettings, InterpreterWarning};
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::AlphaColor;
use hayro::vello_cpu::color::palette::css::{TRANSPARENT, WHITE};
use hayro::{RenderCache, RenderSettings, render_into, render_into_reporting, render_size};
use pidf_cos::Bytes;

use crate::{Pixels, ReadingColors};

mod pool;

use pool::lock;
#[cfg(test)]
use pool::{BusyPublishGate, ParseGate, ParserState, PoolParser, RenderGate, Shared, same_request, worker, worker_settings};
pub use pool::{KeptImages, PoolWatch, RenderPool, Retiring};

/// Monotonic-ish timer that is safe on wasm32 (where `std::time::Instant` panics).
#[derive(Clone, Copy)]
struct Stopwatch(#[cfg(not(target_arch = "wasm32"))] std::time::Instant);

impl Stopwatch {
    fn start() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        return Self(std::time::Instant::now());
        #[cfg(target_arch = "wasm32")]
        return Self();
    }
    fn millis(self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        return self.0.elapsed().as_millis() as u32;
        #[cfg(target_arch = "wasm32")]
        return 0;
    }
}

/// Per-document rendering configuration.
#[derive(Clone, Debug, Default)]
pub struct RenderConfig {
    /// User or owner password for encrypted documents.
    pub password: Option<Arc<str>>,
    /// Layer (optional content group) visibility overrides: (object number, generation, visible).
    pub layers: Arc<Vec<(i32, i32, bool)>>,
    /// View ▸ Hide all comments: markup annotations aren't drawn (fields and links still are).
    pub hide_comments: bool,
    /// Annotations shown or hidden for viewing in place of their Hidden and NoView flags (object
    /// number, generation, shown): fields a document's page actions and timers showed or hid
    /// (an animation's frames). Display only; the document never changes.
    pub annotations: Arc<Vec<(i32, i32, bool)>>,
    /// Annotations drawn with a form XObject as their normal appearance (object number and
    /// generation of the annotation, then of the form): push buttons a document's page actions
    /// and timers gave another icon (`buttonSetIcon`, an animation's frames). Display only; the
    /// document never changes.
    pub appearances: Arc<Vec<(i32, i32, i32, i32)>>,
    /// Refuse a whole-page raster that would be reduced by the renderer's hard size caps.
    /// Tiled requests remain available for pages that exceed those caps. Both modes refuse
    /// a raster whose rounded integer dimensions exceed the final pixel-allocation budget.
    pub reject_oversize: bool,
    /// View ▸ Reading colours: solid text and line-art paints are remapped for readability and
    /// the page clears to the setting's background. Display only; the document never changes.
    pub reading_colors: ReadingColors,
    /// The page clears to transparent instead of white (or the reading background): for a page
    /// holding only what is laid over another raster, such as a comment while it is dragged.
    pub transparent: bool,
    /// Draw a CID font of an Adobe CJK collection that the PDF does not embed with one face already
    /// installed on this machine (see `system_font`). Off by default and on only for on-screen
    /// viewer and preview rasters: exports, printing and OCR render without it, so nothing drawn with an
    /// installed font is saved or printed (AGENTS.md §1.2, §1.4).
    pub system_fonts: bool,
    /// The render is output for printing (print as image): the configuration's auto state for
    /// the View event (ISO 32000-2 §8.11.4.4) is not applied, since printing is not viewing.
    pub for_print: bool,
    /// Steps of JBIG2 decoding a render may take across the page's images, instead of the usual
    /// `hayro_syntax::MAX_PAGE_JBIG2_WORK`. Those past it aren't drawn, like an image that can't
    /// be decoded.
    pub jbig2_work: Option<u64>,
    /// Layer visibility overrides for print-preview rasters ([`PRINT_TAG`]), when the document
    /// prints its layers differently from how they are shown (the Print event's auto state, ISO
    /// 32000-2 §8.11.4.4): the preview shows the page as it prints. `None`: previews use `layers`.
    pub print_layers: Option<Arc<Vec<(i32, i32, bool)>>>,
}

impl RenderConfig {
    /// This configuration for a raster that is only shown on screen (the viewer, Combine
    /// thumbnails, figure previews): installed CJK faces may draw fonts the PDF doesn't embed.
    /// Never use it for anything that can be saved, printed, recognised or returned to an agent
    /// (AGENTS.md §1.2, §1.4).
    #[must_use]
    pub fn on_screen(self) -> Self {
        Self { system_fonts: true, ..self }
    }

    /// Build interpreter settings with layer and comment preferences and a font resolver that
    /// tries bundled Japanese faces, then opt-in installed CJK faces, then standard substitutes.
    /// Passwords belong to parser construction; request-specific preview overrides are applied
    /// by `render_page`, which also preserves the caller's warning and cancellation hooks.
    fn settings(&self) -> InterpreterSettings {
        let defaults = InterpreterSettings::default();
        let standard = defaults.font_resolver.clone();
        let system_fonts = self.system_fonts;
        InterpreterSettings {
            ocg_overrides: self.layers.clone(),
            view_auto_state: !self.for_print,
            hide_comments: self.hide_comments,
            annotation_overrides: self.annotations.clone(),
            appearance_overrides: self.appearances.clone(),
            font_resolver: Arc::new(move |query| {
                japanese_fallback(query).or_else(|| system_fonts.then(|| system_fallback(query)).flatten()).or_else(|| standard(query))
            }),
            jbig2_work: self.jbig2_work.unwrap_or(defaults.jbig2_work),
            ..defaults
        }
    }
}

/// A Japanese face from craft-fonts for a CID font of the Adobe-Japan1 collection that the PDF
/// doesn't embed (`HeiseiMin-W3`, `KozGoPro-Medium`, …). hayro's own substitutes for fonts that
/// aren't embedded are the Latin standard 14, so such text drew nothing. `None` for every other
/// font, and when PiDF was built without craft-fonts. Only Japanese: no other CJK face is
/// embedded whole.
fn japanese_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    if f.character_collection.as_ref()?.family != CidFamily::AdobeJapan1 {
        return None;
    }
    let face = match japanese_face(f.post_script_name.as_deref().unwrap_or_default(), f.is_serif, f.is_bold || f.font_weight >= 600) {
        // BIZ UDMincho before the document face (Shippori Mincho): it covers half-width katakana
        // (U+FF61–U+FF9F), which Shippori Mincho lacks, and a character the substitute lacks is
        // drawn as .notdef.
        JapaneseFace::Mincho => pidf_fonts::ui_japanese_fonts()
            .into_iter()
            .find(|c| c.family == "BIZ UDMincho" && c.style == "Regular")
            .or_else(pidf_fonts::document_japanese_font),
        JapaneseFace::Gothic { bold } => {
            let faces = pidf_fonts::ui_japanese_fonts();
            let style = if bold { "Bold" } else { "Regular" };
            faces.iter().find(|c| c.family == "BIZ UDPGothic" && c.style == style).or(faces.first()).copied()
        }
    }?;
    Some((Arc::new(face.bytes), 0))
}

/// An installed face for a CID font of an Adobe CJK collection that the PDF doesn't embed and
/// craft-fonts has no face for (Traditional and Simplified Chinese, Korean, and Japanese in a
/// build without craft-fonts). `None` for every other font.
fn system_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    crate::system_font::fallback(f)
}

#[derive(Debug, PartialEq)]
enum JapaneseFace {
    Mincho,
    Gothic { bold: bool },
}

/// Which kind of Japanese face stands in for the font named `name`: Mincho names (`HeiseiMin`,
/// `KozMin`, `Ryumin`, `MS-Mincho`) a serif Mincho; Gothic names (`…Gothic…`, `HeiseiKakuGo`,
/// `KozGo`, `…Maru…`) a sans Gothic; any other name by the font descriptor's serif flag.
fn japanese_face(name: &str, serif: bool, bold: bool) -> JapaneseFace {
    let name = name.to_ascii_lowercase();
    if name.contains("min") {
        JapaneseFace::Mincho
    } else if ["goth", "kakugo", "kozgo", "kaku", "maru"].iter().any(|k| name.contains(k)) || !serif {
        JapaneseFace::Gothic { bold }
    } else {
        JapaneseFace::Mincho
    }
}

/// Hard cap on a rendered side, to bound memory at extreme zoom levels (tiling arrives in M3.3).
pub const MAX_SIDE: f32 = 8192.0;
/// Hard cap on rendered pixels per page (~64 MP ≈ 256 MB RGBA).
pub const MAX_PIXELS: f32 = 64.0e6;

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RequestKind {
    /// A raster of the page.
    #[default]
    Pixels,
    /// The page's text layer (glyphs with Unicode and boxes); `scale` is ignored.
    Text,
    /// The page's glyph-level data ([`crate::text::math::MathPage`], as
    /// [`PageRenderer::glyph_details`] reads it): every glyph's ink box and baseline and every
    /// rule, for laying out what a page shows (a reference preview's block); `scale` and `tile`
    /// are ignored.
    Glyphs,
}

/// A region of a scaled page, in device pixels (for tiled rendering of large pages).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RenderRequest {
    pub page: usize,
    pub kind: RequestKind,
    /// Render only this region (device pixels at `scale`). `None` renders the whole page.
    pub tile: Option<Tile>,
    /// Device pixels per PDF point.
    pub scale: f32,
    /// Caller-defined tag, echoed back (used for zoom generations / thumbnail vs page).
    pub tag: u64,
    /// Low-detail render for previews (page backdrops, thumbnails): images covering only a
    /// few device pixels are skipped. Never set it for a final render (tiles, whole pages,
    /// print, export): previews may differ by those pixels.
    pub preview: bool,
}

/// The tag bit of a print-preview raster. Such requests always render the document's true
/// colours, ignoring `RenderConfig::reading_colors`: a preview's job is fidelity to the
/// printout, and the print itself — imposed from the document — is never recoloured.
/// Installed-font fallback is also disabled, matching the output's font policy.
pub const PRINT_TAG: u64 = 1 << 60;

/// The reading colours a request renders with: print previews ([`PRINT_TAG`]) ignore the
/// document's setting and render with reading colours off.
fn request_reading(config: &RenderConfig, req: &RenderRequest) -> ReadingColors {
    if req.tag & PRINT_TAG != 0 { ReadingColors::default() } else { config.reading_colors }
}

/// What a render that panicked or overran the watchdog is remembered by: its page and kind. Not
/// its scale, tile or tag: the canvas tags every zoom level and tile anew, so a wider key would
/// let one pathological page tie up a worker for the full watchdog limit per zoom and per tile
/// (exhausting worker replacements) and re-parse the document for every new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RequestFailureKey {
    page: usize,
    kind: RequestKind,
}

impl From<RenderRequest> for RequestFailureKey {
    fn from(req: RenderRequest) -> Self {
        Self { page: req.page, kind: req.kind }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub request: RenderRequest,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major. Empty when `error` is set.
    pub rgba: Pixels,
    /// Why the page could not be rendered (renderer panic, empty page box, …).
    pub error: Option<String>,
    /// For `RequestKind::Text`.
    pub text: Option<Arc<crate::text::PageText>>,
    /// For `RequestKind::Glyphs`.
    pub glyphs: Option<Arc<crate::text::math::MathPage>>,
    /// Non-fatal conditions that made the result partial or otherwise noteworthy.
    pub warnings: Vec<RenderWarning>,
    pub millis: u32,
}

/// A non-fatal condition reported while interpreting a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderWarning {
    /// Content was left out at one of the renderer's limits: content past the page's
    /// decoded-content budget or its JBIG2 allowance, or a picture whose JBIG2 mask is past a
    /// decoder limit.
    ContentTruncated,
    /// A colour could not be computed (a colour space that cannot be read, or a Separation or
    /// DeviceN tint transform that cannot be evaluated) and was painted in a fallback colour.
    ColourFallback,
    /// An image's `/Indexed` colour space is malformed (ISO 32000-2 §8.6.6.3), so the image may be
    /// drawn wrongly or not at all. It is drawn recovered when it can be: indices past a lookup
    /// table shorter than m × (hival + 1) bytes in black, a `hival` past 255 taken as 255, a real
    /// one truncated, or (a `hival` below zero or not a number) the image in DeviceGray. With no
    /// lookup table at all (missing, not a string or a stream, or a stream that does not decode)
    /// it is not drawn. Reported once per page however many images it affects.
    MalformedIndexedImage,
    /// A Type 3 font without the `/Widths` it requires (ISO 32000-2 Table 110) was used; its
    /// glyphs were spaced by the widths their glyph procedures give.
    Type3WidthsMissing,
}

/// Counters for work performed by a renderer or render pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Number of parser construction attempts.
    pub parser_builds: u64,
    /// Number of pixel page interpretations, including tiled requests.
    pub page_interpretations: u64,
    /// Number of render requests accepted for processing.
    pub render_requests: u64,
    /// Number of requests that render only a tile.
    pub tile_requests: u64,
    /// Number of text-layer interpretations.
    pub text_interpretations: u64,
    /// Number of pixel rasterizations.
    pub rasterizations: u64,
}

#[derive(Default)]
struct AtomicRenderStats {
    parser_builds: AtomicU64,
    page_interpretations: AtomicU64,
    render_requests: AtomicU64,
    tile_requests: AtomicU64,
    text_interpretations: AtomicU64,
    rasterizations: AtomicU64,
}

impl AtomicRenderStats {
    fn record_request(&self, req: RenderRequest) {
        self.render_requests.fetch_add(1, Ordering::Relaxed);
        if req.tile.is_some() {
            self.tile_requests.fetch_add(1, Ordering::Relaxed);
        }
        match req.kind {
            RequestKind::Pixels => {
                self.page_interpretations.fetch_add(1, Ordering::Relaxed);
                self.rasterizations.fetch_add(1, Ordering::Relaxed);
            }
            RequestKind::Text | RequestKind::Glyphs => {
                self.text_interpretations.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> RenderStats {
        RenderStats {
            parser_builds: self.parser_builds.load(Ordering::Relaxed),
            page_interpretations: self.page_interpretations.load(Ordering::Relaxed),
            render_requests: self.render_requests.load(Ordering::Relaxed),
            tile_requests: self.tile_requests.load(Ordering::Relaxed),
            text_interpretations: self.text_interpretations.load(Ordering::Relaxed),
            rasterizations: self.rasterizations.load(Ordering::Relaxed),
        }
    }
}

/// Clamp a requested scale so the output respects `MAX_SIDE` and `MAX_PIXELS`.
pub fn effective_scale(width_pt: f32, height_pt: f32, scale: f32) -> f32 {
    let (w, h) = (width_pt.max(1.0), height_pt.max(1.0));
    let by_side = MAX_SIDE / w.max(h);
    let by_area = (MAX_PIXELS / (w * h)).sqrt();
    // The caps always win: a floor here once let a 934-million-point-wide page (a fuzzed file)
    // render 9 million pixels wide. Only guard against a zero or non-finite scale.
    let capped = scale.min(by_side).min(by_area);
    if capped.is_finite() && capped > 0.0 { capped } else { by_side.min(by_area).max(f32::MIN_POSITIVE) }
}

/// Device pixels that cover `pt` points at `scale`: rounded up, as poppler's `pdftoppm` does, so
/// the last partial row or column of a page is drawn (anti-aliased against the background) rather
/// than cut off. Float noise up to 1/100 px is not rounded up, so 612 pt at 150 dpi stays 1275 px.
/// At least 1; saturates instead of overflowing.
pub fn device_pixels(pt: f32, scale: f32) -> u32 {
    let px = pt * scale - 0.01;
    if px.is_finite() { px.ceil().max(1.0) as u32 } else { 1 }
}

/// Render one page with a caller-owned parser and cache. Panics inside the renderer are caught
/// and reported as `Err((message, panicked))`.
type Output = (u32, u32, Pixels, Option<Arc<crate::text::PageText>>, Option<Arc<crate::text::math::MathPage>>);

/// Images the renderer decoded in this process ([`image_decodes_total`]).
static IMAGE_DECODES_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many images the renderer decoded while drawing pages in this process, on any thread, pool
/// workers included: the decoded-image cache's misses. For diagnostics and benchmarks (an edit
/// that leaves an image alone shouldn't decode it again).
pub fn image_decodes_total() -> u64 {
    IMAGE_DECODES_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

/// [`render_page_uncounted`], counting the images it decoded in [`image_decodes_total`].
fn render_page<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
) -> Result<Output, (String, bool)> {
    let before = hayro::hayro_interpret::image_decodes_on_this_thread();
    let out = render_page_uncounted(pdf, cache, settings, config, req);
    let decoded = hayro::hayro_interpret::image_decodes_on_this_thread().saturating_sub(before);
    IMAGE_DECODES_TOTAL.fetch_add(u64::try_from(decoded).unwrap_or(u64::MAX), std::sync::atomic::Ordering::Relaxed);
    out
}

fn render_page_uncounted<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
) -> Result<Output, (String, bool)> {
    // Print previews share the viewer pool, but must use the output font policy and the layers
    // as they print (`print_layers`). Keep the caller's cancellation/warning hooks and annotation
    // settings, except what a document's scripts show while it is read (`annotations`,
    // `appearances`), which never prints. A fresh cache is essential: hayro keys cached fonts by PDF dictionary, not by the
    // font resolver, so the viewer cache could supply an installed face even after changing the
    // resolver (and a cached missing font from print preview could blank the viewer on switching
    // back); nothing drawn with the viewer's layers is reused either.
    let print_settings;
    let print_cache;
    let print = req.tag & PRINT_TAG != 0;
    let print_layers = config.print_layers.as_ref().filter(|_| print);
    let live = !settings.annotation_overrides.is_empty() || !settings.appearance_overrides.is_empty();
    let (settings, cache) = if print && (config.system_fonts || print_layers.is_some() || live) {
        print_settings = InterpreterSettings {
            font_resolver: RenderConfig { system_fonts: false, ..config.clone() }.settings().font_resolver,
            ocg_overrides: print_layers.cloned().unwrap_or_else(|| settings.ocg_overrides.clone()),
            annotation_overrides: Arc::default(),
            appearance_overrides: Arc::default(),
            ..settings.clone()
        };
        print_cache = RenderCache::new();
        (&print_settings, &print_cache)
    } else {
        (settings, cache)
    };
    let reading = request_reading(config, &req);
    if req.kind == RequestKind::Glyphs {
        let read = || crate::text::math::extract_math_page_in(pdf, req.page, settings, Default::default(), cache.interpreter_cache());
        return match catch_unwind(AssertUnwindSafe(read)) {
            Ok(Ok(m)) => Ok((0, 0, Pixels::default(), None, Some(Arc::new(m)))),
            Ok(Err(e)) => Err((format!("the glyphs of page {} could not be read: {e}", req.page + 1), false)),
            Err(panic) => Err((format!("glyph extraction crashed on page {}: {}", req.page + 1, panic_message(&panic)), true)),
        };
    }
    if req.kind == RequestKind::Text {
        let read = || crate::text::extract_page_filtered_in(pdf, req.page, settings, Default::default(), cache.interpreter_cache());
        return match catch_unwind(AssertUnwindSafe(read)) {
            Ok(Ok(t)) => Ok((0, 0, Pixels::default(), Some(Arc::new(t)), None)),
            Ok(Err(_)) => Err((format!("page {} does not exist", req.page + 1), false)),
            Err(panic) => Err((format!("text extraction crashed on page {}: {}", req.page + 1, panic_message(&panic)), true)),
        };
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let pages = pdf.pages();
        let page = pages.get(req.page).ok_or_else(|| format!("page {} does not exist", req.page + 1))?;
        let (w, h) = page.render_dimensions();
        if !(w.is_finite() && h.is_finite()) || w < 0.5 || h < 0.5 {
            return Err(format!("page {} has an empty or invalid page box ({w}×{h} pt)", req.page + 1));
        }
        // Reading colours: the page clears to the setting's background, and solid text and
        // line-art paints are remapped (images and patterns never are). Off renders as before.
        let (bg_color, color_replacement) = match reading.params {
            Some(p) => (AlphaColor::from_rgb8(p.background[0], p.background[1], p.background[2]), Some(hayro::ColorReplacement::from(p))),
            None => (WHITE, None),
        };
        let bg_color = if config.transparent { TRANSPARENT } else { bg_color };
        let rs = match req.tile {
            // Tiles are bounded by construction, so the page itself may be arbitrarily large.
            Some(t) => {
                let scale = req.scale.clamp(0.01, 400.0);
                let (tw, th) = (t.w.clamp(1, 4096), t.h.clamp(1, 4096));
                RenderSettings {
                    x_scale: scale,
                    y_scale: scale,
                    width: Some(tw as u16),
                    height: Some(th as u16),
                    x_offset: t.x as f32,
                    y_offset: t.y as f32,
                    bg_color,
                    color_replacement,
                    ..Default::default()
                }
            }
            None => {
                let scale = effective_scale(w, h, req.scale);
                if config.reject_oversize && (!(req.scale.is_finite() && req.scale > 0.0) || req.scale > scale) {
                    return Err(format!(
                        "requested page {} raster scale {req_scale} exceeds renderer limits (maximum scale {scale})",
                        req.page + 1,
                        req_scale = req.scale
                    ));
                }
                // hayro floors the size when none is given, losing the partial edge pixels. The
                // scale keeps each side within MAX_SIDE (give or take float noise), so it fits u16.
                let side = |pt: f32| device_pixels(pt, scale).min(MAX_SIDE as u32) as u16;
                RenderSettings {
                    x_scale: scale,
                    y_scale: scale,
                    width: Some(side(w)),
                    height: Some(side(h)),
                    bg_color,
                    color_replacement,
                    ..Default::default()
                }
            }
        };
        // Rendered straight into a buffer of whole pixels, which the GUI takes over as is.
        let (w, h) = render_size(page, &rs);
        if u64::from(w).checked_mul(u64::from(h)).is_none_or(|pixels| pixels > MAX_PIXELS as u64) {
            return Err(format!("page {} raster size {w}x{h} exceeds renderer pixel limit", req.page + 1));
        }
        let mut pixels = Pixels::zeroed(w.into(), h.into()).ok_or_else(|| format!("page {} is too large to render", req.page + 1))?;
        // Previews render at low detail (tiny images are skipped); finals always draw all.
        let mut preview_settings = settings.clone();
        preview_settings.preview = req.preview;
        // A print preview shows what prints, and printing is not the View event.
        preview_settings.view_auto_state &= req.tag & PRINT_TAG == 0;
        let report = render_into_reporting(page, cache, &preview_settings, &rs, pixels.bytes_mut());
        // The dark mode's gamma shapes the rendered tones, but not pictures: a second pass draws
        // only what keeps its own colours on a transparent page, and the gamma leaves alone
        // what it covers. A gamma of 1, or a transparent page (laid over another raster), has
        // nothing to shape. When the first pass drew nothing that keeps its colours (a page of
        // text and line art), the second would draw nothing: it is skipped, and the gamma
        // shapes every pixel, as an empty mask would have it do. Otherwise the second pass is
        // one render clipped to the box the first pass found those paints in (`kept_bounds`, the
        // pictures of a page of text), which it draws nothing outside, so the gamma shapes
        // everything there as it would under an empty mask (F-05). The clip keeps the render's
        // own origin, running from it to the box's far corner: rendered from the box's corner
        // instead (an offset, as tiles are), vello's single-precision edge coverage comes out a
        // level apart on some antialiased edges at fractional scales, and the pictures' surround
        // would no longer be the pixels it was.
        if let Some(params) = reading.params.filter(|p| p.gamma.is_some_and(|g| g != 100) && !config.transparent) {
            match report.kept_bounds {
                Some(bounds) => {
                    let [x, y, bw, bh] = bounds;
                    // Within the render (`kept_bounds` is clipped to it), so the sums fit.
                    let (bw, bh) = if full_page_picture_pass() { (w, h) } else { (x.saturating_add(bw).min(w), y.saturating_add(bh).min(h)) };
                    let mut mask = Pixels::zeroed(bw.into(), bh.into()).ok_or_else(|| format!("page {} is too large to render", req.page + 1))?;
                    let hide = color_replacement.map(|r| hayro::ColorReplacement { hide_paints: true, ..r });
                    let mask_settings = RenderSettings { width: Some(bw), height: Some(bh), bg_color: TRANSPARENT, color_replacement: hide, ..rs };
                    render_into(page, cache, &preview_settings, &mask_settings, mask.bytes_mut());
                    #[cfg(test)]
                    MASK_PASSES.with(|n| n.set(n.get() + 1));
                    #[cfg(test)]
                    MASK_PIXELS.with(|n| n.set(n.get() + usize::from(bw) * usize::from(bh)));
                    let at = [0, 0, usize::from(bw), usize::from(bh)];
                    crate::reading::dark_gamma_in_box(pixels.bytes_mut(), w.into(), &mask, at, &params);
                }
                None => crate::reading::dark_gamma(pixels.bytes_mut(), None, &params),
            }
        }
        Ok((w.into(), h.into(), pixels, None, None))
    }));
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err((e, false)),
        Err(panic) => Err((format!("renderer crashed on page {}: {}", req.page + 1, panic_message(&panic)), true)),
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the dark mode's picture passes rendered on this thread.
    pub(crate) static MASK_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tests: the pixels those passes rendered.
    pub(crate) static MASK_PIXELS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Tests: render the picture pass over the whole page, as before F-05, to compare.
    pub(crate) static FULL_PAGE_PICTURE_PASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the picture pass covers the whole page (tests comparing against the old pass).
fn full_page_picture_pass() -> bool {
    #[cfg(test)]
    return FULL_PAGE_PICTURE_PASS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    false
}

fn finish(req: RenderRequest, start: Stopwatch, r: Result<Output, (String, bool)>, warnings: Vec<RenderWarning>) -> RenderedPage {
    let millis = start.millis();
    match r {
        Ok((width, height, rgba, text, glyphs)) => RenderedPage { request: req, width, height, rgba, error: None, text, glyphs, warnings, millis },
        Err((e, _)) => {
            RenderedPage { request: req, width: 0, height: 0, rgba: Pixels::default(), error: Some(e), text: None, glyphs: None, warnings, millis }
        }
    }
}

fn warning_settings(settings: &InterpreterSettings, warnings: Arc<Mutex<Vec<RenderWarning>>>) -> InterpreterSettings {
    let target = warnings;
    InterpreterSettings {
        warning_sink: Arc::new(move |warning| {
            // Nested forms, Type 3 glyphs and patterns are interpreted again and each reports the
            // exhausted budget, or the colours that fell back, and several images can share one
            // malformed colour space: each warning is recorded once per page.
            let warning = match warning {
                InterpreterWarning::ContentTruncated => RenderWarning::ContentTruncated,
                InterpreterWarning::ColorFallback => RenderWarning::ColourFallback,
                InterpreterWarning::MalformedIndexedImage => RenderWarning::MalformedIndexedImage,
                InterpreterWarning::Type3WidthsMissing => RenderWarning::Type3WidthsMissing,
                InterpreterWarning::UnsupportedFont | InterpreterWarning::ImageDecodeFailure => return,
            };
            let mut warnings = lock(&target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        ..settings.clone()
    }
}

fn take_warnings(warnings: &Mutex<Vec<RenderWarning>>) -> Vec<RenderWarning> {
    std::mem::take(&mut *lock(warnings))
}

/// Most fonts a render cache kept for a whole document holds before it starts afresh. Fonts
/// and glyph outlines have no byte budget (decoded images do, `MAX_DECODED_IMAGE_BYTES`), and a
/// long document can embed new subset fonts on every page (a thousand merged invoices): kept
/// for every page, they would all stay parsed. Checked between pages, so a page keeps what it
/// needs, and a document whose pages share their fonts never reaches it.
const MAX_CACHED_FONTS: usize = 64;
/// Most glyph outlines (about 1–5 KB each) a render cache kept for a whole document holds.
/// A CJK document uses a few thousand glyphs; a Latin one a few hundred per font.
const MAX_CACHED_OUTLINES: usize = 16_384;
/// Most other objects (colour spaces, functions, patterns, ICC profiles) a render cache kept
/// for a whole document holds.
const MAX_CACHED_OBJECTS: usize = 4_096;

/// Whether `cache`, kept from page to page, holds more than it should keep: its owner then
/// starts a fresh one before the next page (a fresh epoch, as decoded images have when their
/// budget is spent), which costs only parsing again what later pages use.
pub(crate) fn cache_is_full(cache: &RenderCache<'_>) -> bool {
    let interpreter = cache.interpreter_cache();
    interpreter.font_count() > MAX_CACHED_FONTS || cache.outline_count() > MAX_CACHED_OUTLINES || interpreter.object_count() > MAX_CACHED_OBJECTS
}

self_cell::self_cell!(
    /// A parsed document with the cache its pages are rendered and read through: fonts, CMaps,
    /// glyph outlines and decoded images are parsed once for the document, not once per page.
    /// The cache borrows from the document, so the two live (and are dropped) together.
    struct DocCache {
        owner: Arc<Pdf>,
        #[not_covariant]
        dependent: RenderCache,
    }
);

/// Most [`DocCache`]s one thread keeps, for the page renderers used on it; past it, the one
/// used longest ago is dropped (its renderer parses its fonts again on its next page).
const MAX_DOC_CACHES_PER_THREAD: usize = 4;

/// Tells [`PageRenderer`]s apart, to find their caches.
static NEXT_RENDERER: AtomicU64 = AtomicU64::new(0);

std::thread_local! {
    /// The caches of the page renderers used on this thread, by renderer, the most recently
    /// used last. A cache holds `Rc`s, so it can't move with its renderer, which is `Send` and
    /// does move (export hands one to a worker thread): it stays on the thread that filled it,
    /// and a renderer used on another thread gets a cache there. A renderer dropped on this
    /// thread drops its cache; one dropped elsewhere leaves its cache holding the only
    /// reference to its document, and such caches are dropped the next time this thread reads a
    /// page, or when it exits.
    static DOC_CACHES: std::cell::RefCell<Vec<(u64, DocCache)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `read` on `pdf` through the cache renderer `renderer` keeps for it on this thread (a
/// fresh one if there is none, or [`cache_is_full`]). The cache is taken out of the thread's
/// list while `read` runs, so a read that uses another renderer finds the list free; a panic in
/// `read` drops it, with whatever the panicking page left half-built in it.
fn with_doc_cache<R>(renderer: u64, pdf: &Arc<Pdf>, read: impl for<'q> FnOnce(&'q Pdf, &RenderCache<'q>) -> R) -> R {
    let kept = DOC_CACHES
        .try_with(|caches| {
            let mut caches = caches.try_borrow_mut().ok()?;
            // Caches whose renderers are gone (or parsed their bytes again) hold the only
            // reference to their documents.
            caches.retain(|(_, doc)| Arc::strong_count(doc.borrow_owner()) > 1);
            let at = caches.iter().position(|(owner, _)| *owner == renderer)?;
            Some(caches.remove(at).1)
        })
        .ok()
        .flatten();
    let mut doc = match kept {
        Some(doc) if Arc::ptr_eq(doc.borrow_owner(), pdf) => doc,
        _ => DocCache::new(pdf.clone(), |_| RenderCache::new()),
    };
    doc.with_dependent_mut(|_, cache| {
        if cache_is_full(cache) {
            *cache = RenderCache::new();
        }
    });
    let out = doc.with_dependent(|pdf, cache| read(pdf, cache));
    // Not kept when the thread is exiting, or its list is in use (a read nested in another).
    let _ = DOC_CACHES.try_with(|caches| {
        if let Ok(mut caches) = caches.try_borrow_mut() {
            if caches.len() >= MAX_DOC_CACHES_PER_THREAD {
                caches.remove(0);
            }
            caches.push((renderer, doc));
        }
    });
    out
}

/// Drop the cache renderer `renderer` keeps on this thread, if any.
fn forget_doc_cache(renderer: u64) {
    let _ = DOC_CACHES.try_with(|caches| {
        if let Ok(mut caches) = caches.try_borrow_mut() {
            caches.retain(|(owner, _)| *owner != renderer);
        }
    });
}

/// The renderer's parse of a document, made while inspecting it ([`crate::inspect_for_rendering`]),
/// to hand to the render pool that shows the same bytes ([`RenderPool::with_parsed`]): the pool
/// then has nothing to parse. It remembers which bytes it is of, and the password, and is used
/// only for those.
#[derive(Clone)]
pub struct ParsedPdf {
    pdf: Arc<Pdf>,
    bytes: Bytes,
    password: Option<Arc<str>>,
}

impl ParsedPdf {
    pub(crate) fn new(pdf: Pdf, bytes: Bytes, password: Option<&str>) -> Self {
        Self { pdf: Arc::new(pdf), bytes, password: password.map(Arc::from) }
    }

    /// The parse, when it is of `bytes` (the same allocation, not equal bytes) opened with
    /// `password`; `None` otherwise, and the caller parses.
    pub(crate) fn of(&self, bytes: &Bytes, password: Option<&str>) -> Option<Arc<Pdf>> {
        (self.bytes.same(bytes) && self.password.as_deref() == password).then(|| self.pdf.clone())
    }
}

std::thread_local! {
    /// Documents parsed on this thread ([`parses_on_this_thread`]).
    static PARSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How many times the renderer has parsed a document on this thread: inspection,
/// [`PageRenderer`]s and inline render pools. A pool's worker threads count theirs in its
/// [`RenderStats::parser_builds`]. For tests and diagnostics.
pub fn parses_on_this_thread() -> u64 {
    PARSES.try_with(std::cell::Cell::get).unwrap_or(0)
}

/// Documents the renderer parsed in this process ([`parses_total`]).
static PARSES_TOTAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times the renderer has parsed a document in this process, on any thread, pool
/// workers included. For diagnostics and benchmarks of work that leaves the calling thread.
pub fn parses_total() -> u64 {
    PARSES_TOTAL.load(std::sync::atomic::Ordering::Relaxed)
}

/// Parse `bytes` (every parse of the renderer goes through here, to be counted). May panic in
/// the parser: callers catch it.
pub(crate) fn parse_pdf(bytes: &Bytes, password: Option<&str>) -> Result<Pdf, hayro::hayro_syntax::LoadPdfError> {
    // Not counted on a thread that is exiting: the count is only ever read on a live one.
    let _ = PARSES.try_with(|n| n.set(n.get().saturating_add(1)));
    PARSES_TOTAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Pdf::new_with_password(pdf_data(bytes), password.unwrap_or(""))
}

/// `bytes` as the parser holds them: their buffer when they are all of it, else the view (a
/// working file that its display copy's update follows in one buffer), so the parser never sees
/// past their end.
pub(crate) fn pdf_data(bytes: &Bytes) -> hayro::hayro_syntax::PdfData {
    match bytes.whole() {
        Some(buf) => buf.clone().into(),
        None => Arc::new(bytes.clone()).into(),
    }
}

/// A single-threaded renderer over one parsed document (used by the CLI and tests). Every page
/// is read through one cache for the document (see [`with_doc_cache`]), so a pass over all the
/// pages (export, print, OCR, word count, find URLs, compare) parses each font once.
pub struct PageRenderer {
    bytes: Bytes,
    config: RenderConfig,
    pdf: Option<Arc<Pdf>>,
    /// Finds this renderer's cache ([`DOC_CACHES`]).
    id: u64,
    settings: InterpreterSettings,
    stats: RenderStats,
}

impl Drop for PageRenderer {
    fn drop(&mut self) {
        forget_doc_cache(self.id);
    }
}

impl PageRenderer {
    pub fn new(bytes: impl Into<Bytes>, config: RenderConfig) -> Self {
        Self::with_parsed(bytes, config, None)
    }

    /// [`Self::new`], using `parsed` when it is of these bytes with this password, so nothing
    /// is parsed again.
    pub fn with_parsed(bytes: impl Into<Bytes>, config: RenderConfig, parsed: Option<&ParsedPdf>) -> Self {
        let bytes = bytes.into();
        let (pdf, parser_builds) = match parsed.and_then(|p| p.of(&bytes, config.password.as_deref())) {
            Some(pdf) => (Some(pdf), 0),
            // No bytes is no document: nothing to parse, and every request answers "could not be
            // parsed", as a failed parse does. This is the placeholder a document's pool becomes
            // while an edit is refreshed (`release_working`), so each edit parsed it once for nothing.
            None if bytes.is_empty() => (None, 0),
            None => (parse(&bytes, config.password.as_deref()).map(Arc::new), 1),
        };
        let settings = config.settings();
        let id = NEXT_RENDERER.fetch_add(1, Ordering::Relaxed);
        Self { bytes, config, pdf, id, settings, stats: RenderStats { parser_builds, ..RenderStats::default() } }
    }

    pub fn page_count(&self) -> usize {
        self.pdf.as_ref().map(|p| p.pages().len()).unwrap_or(0)
    }

    /// Snapshot the work counters collected by this renderer.
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Extract one page for statistics, with semantic exclusions. Never rasterizes or panics.
    pub fn filtered_text(&mut self, page: usize, filter: crate::text::TextFilter) -> Result<crate::PageText, String> {
        let pdf = self.pdf.as_ref().ok_or("the document could not be parsed")?;
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        let settings = &self.settings;
        catch_unwind(AssertUnwindSafe(|| {
            with_doc_cache(self.id, pdf, |pdf, cache| crate::text::extract_page_filtered_in(pdf, page, settings, filter, cache.interpreter_cache()))
        }))
        .map_err(|e| format!("text extraction failed: {}", panic_message(&e)))?
    }

    /// Every glyph and rule of one page for reading mathematics (character codes, font and glyph
    /// names, exact ink boxes, baselines; unmapped glyphs kept), see [`crate::text::math`]. Never
    /// rasterizes or panics: an interpreter panic comes back as an error.
    pub fn glyph_details(&mut self, page: usize) -> Result<crate::text::math::MathPage, String> {
        let pdf = self.pdf.as_ref().ok_or("the document could not be parsed")?;
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        let settings = &self.settings;
        catch_unwind(AssertUnwindSafe(|| {
            with_doc_cache(self.id, pdf, |pdf, cache| {
                crate::text::math::extract_math_page_in(pdf, page, settings, Default::default(), cache.interpreter_cache())
            })
        }))
        .map_err(|e| format!("glyph extraction crashed on page {}: {}", page.saturating_add(1), panic_message(&e)))?
    }

    /// Render one page. Never panics.
    pub fn render(&mut self, req: RenderRequest) -> RenderedPage {
        let start = Stopwatch::start();
        if self.pdf.is_some() {
            self.stats.render_requests += 1;
            if req.tile.is_some() {
                self.stats.tile_requests += 1;
            }
            match req.kind {
                RequestKind::Pixels => {
                    self.stats.page_interpretations += 1;
                    self.stats.rasterizations += 1;
                }
                RequestKind::Text | RequestKind::Glyphs => self.stats.text_interpretations += 1,
            }
        }
        let Some(pdf) = self.pdf.as_ref() else {
            return finish(req, start, Err(("the document could not be parsed".into(), false)), Vec::new());
        };
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let settings = warning_settings(&self.settings, warnings.clone());
        let config = &self.config;
        let r = with_doc_cache(self.id, pdf, |pdf, cache| render_page(pdf, cache, &settings, config, req));
        let warnings = take_warnings(&warnings);
        if matches!(r, Err((_, true))) {
            // The page panicked (caught in `render_page`): a fresh parse, and a fresh cache.
            forget_doc_cache(self.id);
            self.pdf = parse(&self.bytes, self.config.password.as_deref()).map(Arc::new);
            self.stats.parser_builds += 1;
        }
        finish(req, start, r, warnings)
    }

    /// Let go of the fonts, objects, glyph outlines and decoded images this renderer keeps on
    /// this thread, keeping its parse (a pool without threads whose document is hidden,
    /// [`RenderPool::release_caches`]). The next page read starts a fresh cache.
    pub fn release_caches(&self) {
        forget_doc_cache(self.id);
    }

    /// How many fonts this renderer's cache on this thread holds (tests).
    #[cfg(test)]
    pub(crate) fn cached_fonts(&self) -> usize {
        DOC_CACHES.with(|caches| {
            caches
                .borrow()
                .iter()
                .find(|(owner, _)| *owner == self.id)
                .map_or(0, |(_, doc)| doc.with_dependent(|_, cache| cache.interpreter_cache().font_count()))
        })
    }
}

fn parse(bytes: &Bytes, password: Option<&str>) -> Option<Pdf> {
    catch_unwind(AssertUnwindSafe(|| parse_pdf(bytes, password).ok())).ok().flatten()
}

pub(crate) fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

#[cfg(test)]
mod tests;
