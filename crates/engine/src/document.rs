//! An open document: its working file, view data and edit state.

use std::sync::{Arc, OnceLock};

use pidf_cos::{SaveOptions, write_incremental};
use pidf_render::{DocInfo, RenderConfig, RenderPool};

use crate::history::Editor;
use crate::{
    CalculationOrder, CheckStyle, DocId, Edit, EditError, EditableObject, FormFieldKind, Hidden, InitialView, Label, MarkKind, SecuritySummary,
    SignatureInfo, StatusCaptions, TabOrder, TrustStore, XfaLayout, a11y, form_appearance, guard, js, measure, optimize, renderer_password,
    signatures_of, unrestricted,
};
#[cfg(test)]
use crate::{record_link_scan, record_marker_scan};

pub struct Document {
    pub id: DocId,
    pub name: String,
    pub path: Option<String>,
    /// The working file: what Save writes. Its own buffer, or the first part of the display
    /// copy's (`display`), which then holds the working file followed by an update that draws
    /// for display only, so an edit copies the file once rather than twice
    /// ([`pidf_cos::write_incremental_with_display`]). Read it as a slice, never through
    /// [`pidf_cos::Bytes::buffer`], which may hold more.
    pub bytes: pidf_cos::Bytes,
    /// What is displayed (the page view, `page_render`, page images): `bytes`, plus what is drawn
    /// for display only ([`display_bytes`]): appearances for comments that have none, and the
    /// states of named-layer signatures. Never saved. Either `bytes` itself or a buffer of its
    /// own, which may begin with `bytes`.
    pub display: pidf_cos::Bytes,
    pub info: DocInfo,
    pub renderer: RenderPool,
    /// The password the document was opened with (needed to read attachments, etc.).
    pub password: Option<String>,
    /// `true` when there are edits that have not been saved.
    pub dirty: bool,
    /// Bumped on every change to the working file (edit, undo, redo, save); autosave compares it.
    pub(crate) generation: u64,
    /// The generation last handed out by `autosave_snapshots`, or another one when storing that
    /// snapshot failed (`autosave_failed`), so it is due again.
    pub(crate) snapshot_generation: u64,
    /// A save of it runs ([`crate::Session::begin_save`]): it is read-only until it ends.
    pub(crate) saving: bool,
    /// Why the document cannot be edited (e.g. encryption), if so.
    pub read_only_reason: Option<String>,
    /// Interactive form fields of the current state (empty without a form).
    pub form: Arc<Vec<pidf_forms::Field>>,
    pub(crate) marker_scan: OnceLock<pidf_edit::MarkerScan>,
    pub(crate) links: OnceLock<Vec<pidf_annot::links::LinkItem>>,
    /// Signature fields, validated against the session's trust store (Signatures panel).
    pub signatures: Arc<Vec<SignatureInfo>>,
    pub(crate) trust: Arc<TrustStore>,
    /// The words signature status layers are drawn with (the session's, see
    /// [`Session::set_signature_captions`](crate::Session::set_signature_captions)).
    pub(crate) captions: Arc<StatusCaptions>,
    pub(crate) sig_cache: Arc<pidf_sign::DigestCache>,
    pub(crate) editor: Option<Editor>,
    pub(crate) config: RenderConfig,
    /// What field scripts printed or asked for (see [`Session::take_js_output`]).
    pub(crate) js_output: js::JsOutput,
    pub(crate) js_runtime: js::Runtime,
    pub(crate) js_zoom: f64,
    pub(crate) js_page: usize,
    /// How its page actions and timers show it while it is read (see [`Session::show_page`](crate::Session::show_page)).
    pub(crate) live: crate::live_scripts::LiveView,
    /// Dynamic XFA forms: what laying the template out produced (pages and fields are
    /// PiDF's; Adobe's viewers draw the form from the XFA packets themselves).
    pub xfa: Option<XfaLayout>,
    /// The parsed template of a laid-out XFA form, for its scripts.
    pub(crate) xfa_template: Option<Arc<pidf_xfa::model::Template>>,
    /// A script of the XFA form ran away, so its scripts are off (see [`Document::xfa_scripts_off`]).
    pub(crate) xfa_scripts_off: bool,
    /// SOM paths of the XFA fields whose exit scripts ran with a value change ([`xfa::on_changes`])
    /// since they last gained focus: their exit on losing focus has run already
    /// ([`Session::field_focus`]).
    pub(crate) xfa_exited: std::collections::HashSet<String>,
    /// A content-only refresh keeps `info` from before the edit; an edit may have added or
    /// embedded fonts, so the font list is read again on demand ([`Session::refresh_fonts`]).
    pub(crate) fonts_stale: bool,
    /// XFA forms: what was approximated, rewritten or could not be written to the XFA data
    /// (also in `info.warnings`, kept there when the document is re-read).
    pub xfa_warnings: Vec<String>,
    /// What the last successful [`Session::apply`](crate::Session::apply) wants said (see
    /// [`EditNotice`]): text its fonts can't draw, pages whose own backdrop stays off, places
    /// applied redactions left that still hold the removed text. The interface shows it; tools
    /// return it.
    pub edit_notices: Vec<EditNotice>,
}

/// Something the last successful edit did that the user should hear about, never left silent
/// (AGENTS.md §4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditNotice {
    /// Text stored as typed but drawn with `?`.
    Undrawn(TextNotice),
    /// Remove background couldn't turn back on the white backdrop these pages (0-based,
    /// ascending) paint themselves: their content changed after the background replaced it, so
    /// turning it on could paint over something (`pidf_edit::backdrops_left_off`). They look
    /// the same on white paper.
    BackdropsLeftOff { pages: Vec<usize> },
    /// Applying redactions left these places as they were, and they still hold the removed text
    /// (bookmark titles, attachments, the comments that remain, XMP on other objects; see
    /// [`RedactionElsewhere`](crate::RedactionElsewhere)). Only when one is counted, or the text
    /// couldn't be searched for.
    RedactionElsewhere(pidf_redact::Elsewhere),
    /// Applying redactions removed the document's XMP packet, which held the removed text and
    /// said the file conforms to PDF/A or PDF/UA: each claim was written back in a packet of its
    /// own, or lost (see [`RedactionIdentification`](crate::RedactionIdentification)).
    RedactionIdentification(pidf_redact::Identification),
}

/// The standards whose identification `id` has as `claim`: "PDF/A", "PDF/UA" or both, joined.
pub(crate) fn standards_with(id: &pidf_redact::Identification, claim: pidf_redact::Claim) -> Option<String> {
    let names: Vec<&str> = [("PDF/A", id.pdfa), ("PDF/UA", id.pdfua)].into_iter().filter(|(_, c)| *c == claim).map(|(n, _)| n).collect();
    (!names.is_empty()).then(|| names.join(" and "))
}

impl std::fmt::Display for EditNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditNotice::Undrawn(n) => n.fmt(f),
            EditNotice::BackdropsLeftOff { pages } => {
                let (which, own) = if pages.len() == 1 { ("page", "its") } else { ("pages", "their") };
                write!(
                    f,
                    "{which} {} changed after the background was added, so {own} own white backdrop was not turned back on (it looks the same on white paper)",
                    page_runs(pages)
                )
            }
            EditNotice::RedactionElsewhere(e) => elsewhere_text(e, f),
            EditNotice::RedactionIdentification(id) => {
                use pidf_redact::Claim;
                write!(f, "the document's XMP metadata held the redacted text and was removed")?;
                if let Some(kept) = standards_with(id, Claim::Kept) {
                    write!(f, "; its {kept} identification was written back on its own")?;
                }
                match standards_with(id, Claim::Lost) {
                    Some(lost) => write!(f, "; its {lost} identification couldn't be kept, so the file no longer says it conforms to {lost}"),
                    None => Ok(()),
                }
            }
        }
    }
}

/// [`EditNotice::RedactionElsewhere`] in words (English; the interface has its own wording).
fn elsewhere_text(e: &pidf_redact::Elsewhere, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let places: Vec<String> = [
        count(e.bookmarks, "bookmark title", "bookmark titles"),
        count(e.attachments, "attachment", "attachments"),
        count(e.comments, "comment", "comments"),
        count(e.xmp, "other metadata stream", "other metadata streams"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let list = match places.split_last() {
        None => "no place counted".to_string(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    };
    if e.unsearched {
        write!(f, "the redacted text couldn't be searched for, so {list} may still hold it (Remove hidden information removes them)")
    } else {
        write!(f, "the redacted text also appears in {list}, which redaction doesn't change (Remove hidden information removes them)")
    }
}

/// 0-based pages as 1-based runs: `[0, 1, 2, 5]` is "1-3, 6".
pub(crate) fn page_runs(pages: &[usize]) -> String {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for &p in pages {
        match runs.last_mut() {
            Some((_, end)) if end.checked_add(1) == Some(p) => *end = p,
            _ => runs.push((p, p)),
        }
    }
    let one = |p: usize| p.saturating_add(1);
    runs.iter().map(|&(a, b)| if a == b { one(a).to_string() } else { format!("{}-{}", one(a), one(b)) }).collect::<Vec<_>>().join(", ")
}

/// Text an edit stored as typed but drew with `?` in place of `ch`, because the font it is drawn
/// with (a form field's, or the standard fonts for comments) can't draw that character. Acrobat
/// keeps such text too, drawing it with fonts PiDF can't embed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextNotice {
    /// The form field's full name, or `None` for a comment.
    pub field: Option<String>,
    /// The page (0-based) of the comment or of the field's widget.
    pub page: usize,
    pub ch: char,
    /// Other PDF viewers redraw it from the stored text (a form field, with `/NeedAppearances`
    /// set); otherwise the `?` shows in every viewer.
    pub redrawn_elsewhere: bool,
}

impl std::fmt::Display for TextNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ch = format!("\"{}\" (U+{:04X})", self.ch.escape_debug(), u32::from(self.ch));
        let page = self.page + 1;
        match (&self.field, self.redrawn_elsewhere) {
            (Some(name), true) => write!(
                f,
                "form field {name:?} (page {page}) holds {ch}, which its font can't draw: the value is saved, PiDF shows ? in its place, and other PDF viewers redraw the field from the value"
            ),
            (Some(name), false) => write!(
                f,
                "form field {name:?} (page {page}) holds {ch}, which its font can't draw: the value is saved, but this PDF/A document can't ask other viewers to redraw it, so ? shows in its place everywhere"
            ),
            (None, _) => write!(
                f,
                "a comment on page {page} has {ch}, which the standard fonts can't draw: its text is saved, but its appearance shows ? in its place in every viewer"
            ),
        }
    }
}

/// What `next` drew with `?` that `prev` didn't (a new or redrawn appearance carrying
/// `pidf_fonts::UNDRAWN_MARK`), one notice per field or comment, in page order.
pub(crate) fn undrawn_notices(prev: &pidf_cos::Document, next: &pidf_cos::Document) -> Vec<TextNotice> {
    let Ok(pages) = pidf_annot::page_refs(next) else { return Vec::new() };
    let redrawn_elsewhere = pidf_forms::need_appearances(next);
    let mut names: Option<std::collections::HashMap<pidf_cos::ObjRef, String>> = None;
    let mut out: Vec<TextNotice> = Vec::new();
    for (page, p) in pages.iter().enumerate() {
        let annots = next.get(*p).as_dict().and_then(|d| d.get(b"Annots").cloned()).map(|a| next.resolve(&a));
        for r in annots.as_deref().and_then(pidf_cos::Object::as_array).into_iter().flatten().filter_map(pidf_cos::Object::as_ref) {
            let now = next.get(r);
            let Some(d) = now.as_dict() else { continue };
            let Some(ch) = pidf_fonts::undrawn_mark(d) else { continue };
            // Only what this edit drew: a new annotation, or a new appearance.
            let was = prev.get(r);
            if was.as_dict().is_some_and(|w| w.get(b"AP") == d.get(b"AP") && pidf_fonts::undrawn_mark(w) == Some(ch)) {
                continue;
            }
            let field = (d.name(b"Subtype") == Some(b"Widget")).then(|| {
                let names = names.get_or_insert_with(|| {
                    pidf_forms::fields(next).into_iter().flat_map(|f| f.widgets.iter().map(|w| (w.obj, f.name.clone())).collect::<Vec<_>>()).collect()
                });
                names.get(&r).cloned().unwrap_or_default()
            });
            if field.is_some() && out.iter().any(|n| n.field == field) {
                continue;
            }
            out.push(TextNotice { redrawn_elsewhere: redrawn_elsewhere && field.is_some(), field, page, ch });
        }
    }
    out
}

impl Document {
    /// The decoded bytes of the attachment `att`, read through the open document (no copy of the
    /// file, no second parse); a document opened without one (read-only) reads them from its
    /// file, as it opened.
    pub fn attachment_data(&self, att: &pidf_render::Attachment) -> Result<Vec<u8>, String> {
        match &self.editor {
            Some(editor) => pidf_render::attachment_data_from(&editor.cos, att),
            None => pidf_render::attachment_data(&self.bytes, self.password.as_deref(), att),
        }
    }

    /// The places the last edit's applied redactions left that still hold the removed text
    /// ([`EditNotice::RedactionElsewhere`]), or `None` when there are none or the last edit
    /// applied none.
    pub fn redaction_elsewhere(&self) -> Option<pidf_redact::Elsewhere> {
        self.edit_notices.iter().find_map(|n| match n {
            EditNotice::RedactionElsewhere(e) => Some(*e),
            _ => None,
        })
    }

    /// What became of the PDF/A and PDF/UA identification when the last edit's applied
    /// redactions removed the document's XMP packet ([`EditNotice::RedactionIdentification`]),
    /// or `None` when no packet that made such a claim was removed.
    pub fn redaction_identification(&self) -> Option<pidf_redact::Identification> {
        self.edit_notices.iter().find_map(|n| match n {
            EditNotice::RedactionIdentification(id) => Some(*id),
            _ => None,
        })
    }

    /// How the document opens (Document Properties ▸ Initial View).
    /// Accessibility ▸ Check for accessibility: the full check (`None` if the document can't be
    /// read for editing).
    pub fn accessibility_check(&self, options: &a11y::Options) -> Option<a11y::Report> {
        self.editor.as_ref().map(|e| a11y::check(&e.cos, options))
    }

    /// A script of this XFA form ran past its time limit and was abandoned, so the form's
    /// scripts no longer run in this document (reopening it runs them again). The script's
    /// error is in the JavaScript output; this is the state, for a viewer to show.
    pub fn xfa_scripts_off(&self) -> bool {
        self.xfa_scripts_off
    }

    /// PDF Optimizer ▸ Audit space usage.
    pub fn audit_space(&self) -> Vec<optimize::SpaceUse> {
        self.editor.as_ref().map(|e| optimize::audit_space(&e.cos, self.bytes.len() as u64)).unwrap_or_default()
    }

    /// The backdrop `page` (0-based) paints itself, which hides a background (Add Background).
    pub fn page_backdrop(&self, page: usize) -> Option<pidf_edit::Backdrop> {
        self.editor.as_ref().and_then(|e| pidf_edit::page_backdrop(&e.cos, page).ok().flatten())
    }

    /// [`Self::page_backdrop`] for each of `pages`, in order, walking the page tree once: the
    /// way to check many pages. A page out of range has none.
    pub fn page_backdrops(&self, pages: &[usize]) -> Vec<Option<pidf_edit::Backdrop>> {
        match &self.editor {
            Some(e) => pidf_edit::page_backdrops(&e.cos, pages),
            None => vec![None; pages.len()],
        }
    }

    /// Edit a PDF: the images `page` draws (0-based).
    pub fn page_images(&self, page: usize) -> Vec<pidf_edit::PageImage> {
        self.editor.as_ref().and_then(|e| pidf_edit::page_images(&e.cos, page).ok()).unwrap_or_default()
    }

    /// Edit a PDF: the images `page` draws (0-based), as one shared slice, for callers that keep
    /// them across frames and hand them out without copying (Edit text & images).
    pub fn page_images_shared(&self, page: usize) -> Arc<[pidf_edit::PageImage]> {
        Arc::from(self.page_images(page))
    }

    /// Mixed editable objects on one page. Source inventories are zero-based and added items
    /// appear once. Rectangles are user-space points, independent of the viewer's zoom.
    pub fn editable_objects(&self, page: usize) -> Result<Vec<EditableObject>, String> {
        let editor = self.editor.as_ref().ok_or("the document can't be read")?;
        pidf_edit::editable_objects(&editor.cos, page).map_err(|e| e.to_string())
    }

    /// Displayed top-left-origin motion to a user-space vector. Use the linear map only,
    /// so even a large crop-box origin cannot erase a small drag by cancellation.
    pub fn object_move_offset(&self, page: usize, delta: [f64; 2]) -> Result<[f64; 2], String> {
        let p = self.info.pages.get(page).ok_or("the page no longer exists")?;
        let [x0, y0, x1, y1] = p.crop.map(f64::from);
        let (a, b) = (delta[0] / f64::from(p.width.max(1e-3)), delta[1] / f64::from(p.height.max(1e-3)));
        let (u, v) = match p.rotation {
            90 => (b, -a),
            180 => (-a, -b),
            270 => (-b, a),
            _ => (a, b),
        };
        let offset = [u * (x1 - x0), -v * (y1 - y0)];
        if !offset.iter().all(|v| v.is_finite()) {
            return Err("the move must be finite and non-zero".into());
        }
        Ok(offset)
    }

    /// Save image as: image `index` on `page` as a file (extension, bytes).
    pub fn page_image_file(&self, page: usize, index: usize) -> Result<(&'static str, Vec<u8>), String> {
        self.check_copying().map_err(|e| e.to_string())?;
        let editor = self.editor.as_ref().ok_or("the document can't be read")?;
        let img = self.page_images(page).into_iter().nth(index).ok_or_else(|| format!("page {} has no image {}", page + 1, index + 1))?;
        if img.is_form {
            return Err("grouped Form artwork is not a bitmap; Save Image As is only available for raster images".into());
        }
        pidf_create::image_file(&editor.cos, img.object.ok_or("the image has no object")?)
    }

    /// Edit text: whether grouped artwork `index` on `page` (0-based, as [`Self::page_images`]
    /// lists them) shows text that [`Edit::PrepareText`](crate::Edit::PrepareText) would make
    /// editable. Reads the page without changing it; `false` for a logo, a group that can't be
    /// opened or a page that can't be read.
    pub fn grouped_text_at(&self, page: usize, index: usize) -> bool {
        let Some(editor) = self.editor.as_ref() else { return false };
        crate::guard(|| pidf_edit::text::forms::grouped_text_at(&editor.cos, page, index)).is_ok_and(|r| r.is_ok_and(|yes| yes))
    }

    /// Edit a PDF ▸ Edit text: the paragraphs on `page` (0-based).
    pub fn text_blocks(&self, page: usize) -> Vec<pidf_edit::TextBlock> {
        self.text_blocks_shared(page).to_vec()
    }

    /// Edit a PDF ▸ Edit text: the paragraphs on `page` (0-based), as the editor's cached shared
    /// slice: no copy when the page is unchanged since they were last read.
    pub fn text_blocks_shared(&self, page: usize) -> Arc<[pidf_edit::TextBlock]> {
        self.editor.as_ref().and_then(|e| e.text_blocks(page).ok()).unwrap_or_else(|| Arc::from([]))
    }

    /// Saved measurement annotations, calculated from their geometry and PDF scales, plus
    /// the ones that couldn't be read (unsupported formats are skipped, not fatal).
    pub fn measurements(&self) -> Result<measure::Listing, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        Ok(measure::list(&e.cos))
    }
    pub fn measurement_scale(&self, page: usize, at: measure::Point) -> Result<measure::Scale, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::scale_at(&e.cos, page, at).map_err(|e| e.to_string())
    }
    /// [`Self::measurement_scale`], measuring true size in `unit` (`per_point` of them in a
    /// point) where the page sets no scale.
    pub fn measurement_scale_or(&self, page: usize, at: measure::Point, per_point: f64, unit: &str) -> Result<measure::Scale, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::scale_at_or(&e.cos, page, at, per_point, unit).map_err(|e| e.to_string())
    }
    pub fn measurement_to_user(&self, page: usize, point: measure::Point) -> Result<measure::Point, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::view_to_user(&e.cos, page, point).map_err(|e| e.to_string())
    }
    pub fn measurement_to_view(&self, page: usize, point: measure::Point) -> Result<measure::Point, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::user_to_view(&e.cos, page, point).map_err(|e| e.to_string())
    }
    pub fn measurement_paths(&self, page: usize) -> Result<measure::snap::Geometry, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::snap::geometry(&e.cos, page).map_err(|e| e.to_string())
    }

    /// [`Self::measurement_paths`] within `limits`.
    pub fn measurement_paths_within(&self, page: usize, limits: measure::snap::Limits) -> Result<measure::snap::Geometry, String> {
        let e = self.editor.as_ref().ok_or("the document can't be read")?;
        measure::snap::geometry_with_limits(&e.cos, page, limits).map_err(|e| e.to_string())
    }

    /// [`Self::measurement_paths`] as work to run away from the UI: a heavy drawing takes
    /// seconds to read (millions of segments). It works on a copy of the document as it is now.
    pub fn measurement_paths_job(&self, page: usize) -> impl FnOnce() -> Result<measure::snap::Geometry, String> + Send + 'static {
        let cos = self.editor.as_ref().map(|e| e.cos.clone());
        move || {
            let cos = cos.ok_or("the document can't be read")?;
            measure::snap::geometry(&cos, page).map_err(|e| e.to_string())
        }
    }

    /// A counter that changes with every edit (for caches of derived data).
    pub fn edit_generation(&self) -> u64 {
        self.generation
    }

    /// The styles the document's text is set in, the largest first, for bookmarks from text
    /// styles (#1693).
    /// Empty when the document doesn't allow copying: the samples are its text.
    pub fn text_styles(&self) -> Vec<crate::text_style_bookmarks::TextStyleUse> {
        if !self.allows_copying() {
            return Vec::new();
        }
        self.editor.as_ref().map(|e| crate::text_style_bookmarks::styles(&e.cos)).unwrap_or_default()
    }

    /// Create Table of Contents: bookmarks from the document's own table of contents, else its
    /// tagged headings, else its headings by how they look, for the user to review
    /// ([`crate::toc`]). Refused when the document doesn't allow copying text (the titles are its
    /// text) or changing pages and bookmarks, or when nothing was found.
    pub fn create_toc(&self) -> Result<crate::toc::TocProposal, crate::EditError> {
        if !self.allows_assembly() {
            return Err(crate::EditError::NotPermitted("page changes"));
        }
        if !self.allows_copying() {
            return Err(crate::EditError::NotPermitted("copying text and images"));
        }
        let editor = self.editor.as_ref().ok_or_else(|| crate::EditError::Invalid("this document can't be edited".into()))?;
        let mut source = self.toc_source(&editor.cos);
        crate::toc::create_toc_from(&editor.cos, &mut source).map_err(|e| crate::EditError::Invalid(e.to_string()))
    }

    /// [`Self::create_toc`] as a job that owns what it reads, for running on another thread: the
    /// same refusals, then a snapshot of the document as it is now ([`crate::toc::TocJob`]).
    pub fn toc_job(&self) -> Result<crate::toc::TocJob, crate::EditError> {
        if !self.allows_assembly() {
            return Err(crate::EditError::NotPermitted("page changes"));
        }
        if !self.allows_copying() {
            return Err(crate::EditError::NotPermitted("copying text and images"));
        }
        let editor = self.editor.as_ref().ok_or_else(|| crate::EditError::Invalid("this document can't be edited".into()))?;
        Ok(crate::toc::TocJob {
            doc: editor.cos.clone(),
            bytes: self.bytes.clone(),
            config: RenderConfig { system_fonts: false, ..self.config.clone() },
            pages: self.info.pages.clone(),
        })
    }

    /// The outline as rows a list edit ([`crate::Edit::EditBookmarks`]) writes back unchanged:
    /// every bookmark in listing order with its object. Refused when bookmarks nest deeper than
    /// the listing reaches.
    pub fn outline_rows(&self) -> Result<Vec<pidf_organize::Bookmark>, crate::EditError> {
        let editor = self.editor.as_ref().ok_or_else(|| crate::EditError::Invalid("this document can't be edited".into()))?;
        Ok(pidf_organize::outline_rows(&editor.cos)?)
    }

    /// Map printed page numbers to pages as Create Table of Contents does
    /// ([`crate::toc::place_printed`]): (page, heading left and top, title found there) per entry.
    pub fn place_printed(&self, entries: &[(String, Option<crate::toc::PageRef>)]) -> Vec<crate::toc::PlacedEntry> {
        match self.editor.as_ref() {
            Some(e) if self.allows_copying() => {
                let mut source = self.toc_source(&e.cos);
                crate::toc::place_printed_from(&e.cos, &mut source, entries)
            }
            _ => entries.iter().map(|_| (None, None, None, false)).collect(),
        }
    }

    /// The text Create Table of Contents reads: what the viewer finds and selects in, with the
    /// layers it shows, never drawn with fonts from the machine.
    fn toc_source<'a>(&'a self, cos: &'a pidf_cos::Document) -> crate::toc::RenderSource<'a> {
        let config = RenderConfig { system_fonts: false, ..self.config.clone() };
        crate::toc::RenderSource::new(self.bytes.clone(), config, &self.info.pages, cos)
    }

    /// Edit a PDF ▸ Edit text: the lines of existing text on `page` (0-based).
    pub fn text_lines(&self, page: usize) -> Vec<pidf_edit::TextLine> {
        self.editor.as_ref().and_then(|e| pidf_edit::text_lines(&e.cos, page).ok()).unwrap_or_default()
    }

    /// The form's calculation order: its calculated fields in the order they calculate, what each
    /// formula reads, what is wrong with the order, and the order Fix order writes.
    pub fn calculation_order(&self) -> CalculationOrder {
        self.editor.as_ref().map(|e| pidf_forms::calculation_order(&e.cos, &self.form)).unwrap_or_default()
    }

    /// Page properties ▸ Tab order: each page's tab order, in page order.
    pub fn tab_orders(&self) -> Vec<TabOrder> {
        self.editor.as_ref().map(|e| pidf_forms::tab_orders(&e.cos)).unwrap_or_default()
    }

    /// Add alternate text: the figures, in document order.
    pub fn figures(&self) -> Vec<a11y::Figure> {
        self.editor.as_ref().map(|e| a11y::figures(&e.cos)).unwrap_or_default()
    }

    /// Reachable indirect structure tags, in document order.
    pub fn tags(&self) -> Vec<a11y::TagInfo> {
        self.editor.as_ref().map(|e| a11y::tags(&e.cos)).unwrap_or_default()
    }

    /// Marked-content items directly owned by one reachable indirect structure tag.
    pub fn tag_content(&self, object: pidf_cos::ObjRef) -> Result<Vec<a11y::TagContentItem>, a11y::TagError> {
        self.editor.as_ref().map(|e| a11y::tag_content(&e.cos, object)).unwrap_or_else(|| Ok(Vec::new()))
    }

    /// The edit that fixes `rule`, for the rules with an automatic fix: the document language
    /// (`value` is the language), the title (`value` replaces it; else the current title or the
    /// file name) and the tab order.
    pub fn accessibility_fix(&self, rule: a11y::Rule, value: Option<&str>) -> Result<Edit, String> {
        let value = value.map(str::trim).filter(|v| !v.is_empty());
        match rule {
            a11y::Rule::PrimaryLanguage => {
                let mut v = self.initial_view();
                v.language = Some(value.ok_or("give the document language (for example en-US)")?.to_owned());
                Ok(Edit::SetInitialView(Box::new(v)))
            }
            a11y::Rule::Title => {
                let title = value
                    .map(str::to_owned)
                    .or_else(|| self.info_value("Title").filter(|t| !t.trim().is_empty()))
                    .unwrap_or_else(|| self.name.trim_end_matches(".pdf").trim_end_matches(".PDF").to_owned());
                let mut v = self.initial_view();
                v.display_title = true;
                Ok(Edit::Batch {
                    label: "Set document title".into(),
                    edits: vec![Edit::SetInfo { key: "Title".into(), value: title }, Edit::SetInitialView(Box::new(v))],
                })
            }
            a11y::Rule::TabOrder => Ok(Edit::SetTabOrder { pages: (0..self.info.pages.len()).collect(), order: TabOrder::Structure }),
            other => Err(format!("\"{}\" has no automatic fix", other.name())),
        }
    }

    pub fn initial_view(&self) -> InitialView {
        self.editor.as_ref().map(|e| pidf_organize::initial_view(&e.cos)).unwrap_or_default()
    }

    /// A save of this document is running ([`crate::Session::begin_save`]): it can't be changed
    /// until the save ends.
    pub fn is_saving(&self) -> bool {
        self.saving
    }

    /// Signed: at least one signature field holds a signature.
    pub fn is_signed(&self) -> bool {
        self.signatures.iter().any(|s| s.signed)
    }

    /// Whether comments are hidden (Comments ▸ Hide all comments).
    pub fn comments_hidden(&self) -> bool {
        self.config.hide_comments
    }

    /// Whether `Edit::DeleteAnnotation` would delete the annotation at `(page, index)`: the
    /// engine's own check (it, and every reply that would go with it, unlocked), for a Delete
    /// command to ask before it is offered.
    pub fn annotation_deletable(&self, page: usize, index: usize) -> bool {
        self.editor.as_ref().is_some_and(|e| pidf_annot::deletable(&e.cos, page, index).is_ok())
    }

    pub fn can_undo(&self) -> Option<&str> {
        self.undo_label().map(Label::as_str)
    }

    /// What Redo would redo, in English, when there is something to redo.
    pub fn can_redo(&self) -> Option<&str> {
        self.redo_label().map(Label::as_str)
    }

    /// How many steps Undo can take back: a step still at this depth is still the last one.
    pub fn undo_depth(&self) -> usize {
        self.editor.as_ref().map_or(0, |e| e.undo.len())
    }

    /// What Undo would undo, in parts, for an interface that says it in another language.
    pub fn undo_label(&self) -> Option<&Label> {
        self.editor.as_ref().and_then(|e| e.undo.back()).map(|(l, ..)| l)
    }

    /// What Redo would redo, in parts.
    pub fn redo_label(&self) -> Option<&Label> {
        self.editor.as_ref().and_then(|e| e.redo.last()).map(|(l, ..)| l)
    }

    pub fn editable(&self) -> bool {
        self.editor.is_some()
    }

    /// What the opening password allows; `None` when the document is not encrypted.
    pub fn permissions(&self) -> Option<pidf_cos::Permissions> {
        self.editor.as_ref().and_then(|e| e.cos.permissions())
    }

    /// The renderer opened an encrypted file that the editing parser did not, so its permission
    /// bits are unknown. Unknown is not unrestricted: printing and copying are refused.
    fn permissions_unknown(&self) -> bool {
        self.editor.is_none() && self.info.encrypted
    }

    /// Printing is allowed (Table 22, bit 3).
    pub fn allows_printing(&self) -> bool {
        !self.permissions_unknown() && self.permissions().is_none_or(|p| p.print())
    }

    /// Copying or otherwise extracting text and images is allowed (Table 22, bit 5): copying
    /// selected text, snapshots, Save Image As, exporting. Assistive technology may read the
    /// content regardless (§7.6.4.2), so reading aloud and accessibility tools don't ask.
    pub fn allows_copying(&self) -> bool {
        !self.permissions_unknown() && self.permissions().is_none_or(|p| p.copy())
    }

    /// [`Self::allows_copying`], as the error to report when it isn't.
    pub fn check_copying(&self) -> Result<(), EditError> {
        if self.allows_copying() { Ok(()) } else { Err(EditError::NotPermitted("copying text and images")) }
    }

    /// Page changes (insert, delete, rotate, move) are allowed.
    pub fn allows_assembly(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| p.assemble())
    }

    /// Pages may be taken out into new files (Extract, Split): the page changes above and copying,
    /// since the new files don't keep the document's protection (#5081).
    pub fn allows_page_extraction(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| p.extract_pages())
    }

    /// Redaction marks waiting to be applied.
    pub fn redaction_marks(&self) -> usize {
        self.info.annotations.iter().filter(|a| a.subtype == "Redact").count()
    }

    /// Page marks present (headers and footers, watermarks, backgrounds), for Update/Remove.
    pub fn marks(&self) -> &[MarkKind] {
        &self
            .marker_scan
            .get_or_init(|| {
                self.editor
                    .as_ref()
                    .map(|e| {
                        #[cfg(test)]
                        record_marker_scan();
                        pidf_edit::scan_markers(&e.cos)
                    })
                    .unwrap_or_default()
            })
            .marks
    }

    /// Text and images added with Edit a PDF ▸ Add content (still editable).
    pub fn added(&self) -> &[pidf_edit::Added] {
        &self
            .marker_scan
            .get_or_init(|| {
                self.editor
                    .as_ref()
                    .map(|e| {
                        #[cfg(test)]
                        record_marker_scan();
                        pidf_edit::scan_markers(&e.cos)
                    })
                    .unwrap_or_default()
            })
            .added
    }

    /// Link annotations, for Edit a PDF ▸ Link.
    pub fn links(&self) -> &[pidf_annot::links::LinkItem] {
        self.links.get_or_init(|| {
            self.editor
                .as_ref()
                .map(|e| {
                    #[cfg(test)]
                    record_link_scan();
                    pidf_annot::links::list(&e.cos)
                })
                .unwrap_or_default()
        })
    }

    /// Changes to content and document information are allowed.
    pub fn allows_modification(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| p.modify())
    }

    /// How widget `widget` of text field `name` lays its value out, for asking whether a typed
    /// value fits it ([`form_appearance::TextBox::fits`]): a field that doesn't scroll takes no
    /// more than fits. `None` without such a field or widget, or when the document can't be
    /// edited.
    pub fn field_text_box(&self, name: &str, widget: usize) -> Option<form_appearance::TextBox> {
        let cos = &self.editor.as_ref()?.cos;
        let f = self.form.iter().find(|f| f.name == name)?;
        let w = f.widgets.get(widget)?;
        Some(form_appearance::text_box(cos, f, w))
    }

    /// Filling in form fields is allowed (Table 22, bits 6 and 9).
    pub fn allows_form_filling(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| p.fill_forms())
    }

    /// Adding and changing comments is allowed (Table 22, bit 6).
    pub fn allows_annotation(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| p.annotate())
    }

    /// The document's security may be changed (Protect, Remove security): it is editable and,
    /// if encrypted, was opened with the owner password.
    pub fn allows_security_change(&self) -> bool {
        self.editable() && self.permissions().is_none_or(|p| unrestricted(&p))
    }

    /// A password restricts the document and it wasn't opened with the owner password: entering
    /// that password ([`Session::unlock`](crate::Session::unlock)) lifts the restrictions.
    pub fn can_unlock(&self) -> bool {
        self.editable() && self.permissions().is_some_and(|p| !unrestricted(&p))
    }

    /// A summary of the document's security for Document Properties ▸ Security, including
    /// protection applied in this session (written by the next save).
    pub fn security_summary(&self) -> Option<SecuritySummary> {
        let editor = self.editor.as_ref()?;
        let h = editor.cos.output_handler()?;
        let d = h.dict();
        let stream = d.crypt_filters.iter().find(|(name, _)| *name == d.stm_f).map(|(_, m)| *m);
        let method = match (d.v, stream) {
            (1..=3, _) if d.length_bits <= 40 => "RC4, 40-bit",
            (1..=3, _) | (_, Some(pidf_cos::CryptMethod::Rc4)) => "RC4, 128-bit",
            (_, Some(pidf_cos::CryptMethod::Aes128)) => "AES, 128-bit",
            (_, Some(pidf_cos::CryptMethod::Aes256)) => "AES, 256-bit",
            _ => "Attachments only",
        };
        let pending = editor.cos.encryption_changed();
        let permissions = if pending { pidf_cos::Permissions { owner: false, ..h.permissions() } } else { h.permissions() };
        Some(SecuritySummary { method: method.into(), owner: h.auth() == pidf_cos::Auth::Owner && !pending, permissions, pending })
    }

    /// Comment properties of the comment at `(page, index)` (Comment Properties dialog).
    pub fn comment_props(&self, page: usize, index: usize) -> Option<pidf_annot::Props> {
        self.editor.as_ref().and_then(|e| pidf_annot::props(&e.cos, page, index))
    }

    /// A form field's Appearance-tab look (borders, colours, font).
    pub fn field_look(&self, name: &str) -> Option<pidf_forms::Look> {
        let e = self.editor.as_ref()?;
        let f = self.form.iter().find(|f| f.name == name)?;
        Some(pidf_forms::look(&e.cos, f))
    }

    /// A check box's or radio button's mark (Field Properties ▸ Options), `None` for other fields.
    pub fn field_check_style(&self, name: &str) -> Option<CheckStyle> {
        let e = self.editor.as_ref()?;
        let f = self.form.iter().find(|f| f.name == name)?;
        matches!(f.kind, FormFieldKind::CheckBox | FormFieldKind::Radio).then(|| pidf_forms::check_style(&e.cos, f))
    }

    /// Whether text field `name`'s value is cut off by its box at the field's font size (#4018):
    /// the page (0-based) of the first widget that cuts it, and how.
    pub fn field_overflow(&self, name: &str) -> Option<(Option<usize>, pidf_forms::appearance::Overflow)> {
        let e = self.editor.as_ref()?;
        let f = self.form.iter().find(|f| f.name == name)?;
        f.widgets.iter().find_map(|w| pidf_forms::appearance::value_overflow(&e.cos, f, w).map(|o| (w.page, o)))
    }

    /// Remove Hidden Information: what each category would remove.
    pub fn hidden_info(&self) -> Vec<(Hidden, usize)> {
        self.editor.as_ref().map(|e| pidf_redact::sanitize::scan(&e.cos)).unwrap_or_default()
    }

    /// [`Self::hidden_info`] for the categories in `which` alone, without the reading the others
    /// need (see [`pidf_redact::sanitize::scan_only`]).
    pub fn hidden_info_of(&self, which: &[Hidden]) -> Vec<(Hidden, usize)> {
        self.editor.as_ref().map(|e| pidf_redact::sanitize::scan_only(&e.cos, which)).unwrap_or_default()
    }

    /// Verification: faux redactions (opaque covers over extractable text) and redaction
    /// marks that were never applied. Fails closed: any read error is returned, never an
    /// empty list.
    pub fn audit_redactions(&self) -> Result<Vec<pidf_audit::AuditFinding>, String> {
        let editor = self.editor.as_ref().ok_or("the document can't be read")?;
        pidf_audit::audit_redactions(&editor.cos).map_err(|e| e.to_string())
    }

    /// Every page's media, crop, bleed, trim and art boxes (user space), for Set Page Boxes.
    pub fn page_boxes(&self) -> Vec<[[f64; 4]; 5]> {
        self.editor.as_ref().and_then(|e| pidf_organize::page_boxes(&e.cos).ok()).unwrap_or_default()
    }

    /// Current value of a document-information entry (Title, Author, …).
    pub fn info_value(&self, key: &str) -> Option<String> {
        self.editor.as_ref().and_then(|e| pidf_organize::info(&e.cos, key))
    }

    /// Whether the document information has an entry `key`, of any type, listed or not.
    pub fn has_info(&self, key: &str) -> bool {
        self.editor.as_ref().is_some_and(|e| pidf_organize::has_info(&e.cos, key))
    }

    /// The custom document properties as they are now (name, text), Document Properties ▸ Custom.
    pub fn custom_info(&self) -> Vec<(String, String)> {
        self.editor.as_ref().map(|e| pidf_organize::custom_info(&e.cos)).unwrap_or_default()
    }

    /// The name shown on the tab and window: the document title when the document asks for it
    /// (Initial View ▸ Show: Document Title) and has a real one, else the file name.
    pub fn display_name(&self) -> String {
        self.editor
            .as_ref()
            .filter(|e| pidf_organize::displays_doc_title(&e.cos))
            .and_then(|e| pidf_organize::info(&e.cos, "Title"))
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty() && !is_placeholder_title(t))
            .unwrap_or_else(|| self.name.clone())
    }

    /// Where each saved revision of the file ends (oldest first; `bytes[..end]` is that
    /// revision). Unsaved edits aren't a revision yet.
    pub fn revision_ends(&self) -> Vec<usize> {
        self.editor.as_ref().map(|e| e.cos.revision_ends()).unwrap_or_default()
    }

    /// The file as last opened or saved, without unsaved edits: what an incremental save appends
    /// to. This stays that file when undo has restored an older snapshot.
    pub fn saved_bytes(&self) -> Arc<Vec<u8>> {
        self.editor.as_ref().map_or_else(|| own_buffer(&self.bytes), |e| e.saved.clone())
    }

    /// Notes about damage repaired while opening (Document Properties ▸ Advanced, notices).
    pub fn repair_log(&self) -> Vec<String> {
        self.editor.as_ref().map(|e| e.cos.repair_log().to_vec()).unwrap_or_default()
    }

    /// Objects of the file that could not be read and read as null, one line each (see
    /// [`pidf_cos::Document::unreadable_objects`]): only those read so far.
    pub fn unreadable_objects(&self) -> Vec<String> {
        self.editor.as_ref().map(|e| e.cos.unreadable_objects()).unwrap_or_default()
    }
}

/// A title that names no document: what a web browser writes when it saves a blank page or a
/// pop-up as PDF (`about:blank`), another browser-internal address, or a bare "Untitled". Such a
/// title says less than the file name, so the file name is shown instead. An address is one
/// word: "About: our company" is a real title.
pub(crate) fn is_placeholder_title(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    let address = !t.contains(char::is_whitespace) && ["about:", "blob:", "data:"].iter().any(|p| t.starts_with(p));
    address || t == "untitled"
}

/// What is displayed: the working file plus, in memory only and never saved, the appearances
/// PiDF draws for comments that have none ([`pidf_annot::with_missing_appearances`]) and
/// for form fields the file leaves to the viewer (#3470), and the signature states drawn into
/// named-layer signature appearances ([`pidf_sign::show_status_layers`]). The working file is
/// unchanged, and so is everything that reads it (saving, signatures, …). Image and text exports
/// and Print as Image read these bytes, so they show the page as displayed; validation badges
/// belong to the viewer and never enter them.
///
/// `signatures` is input and output: each one whose state gets drawn comes back marked
/// (`verdict_shown`). A mark describes the bytes returned, so every mark is cleared first and a
/// copy that cannot be written takes its marks with it.
pub(crate) fn display_bytes(
    editor: Option<&mut Editor>,
    bytes: &pidf_cos::Bytes,
    signatures: &mut [SignatureInfo],
    captions: &StatusCaptions,
) -> pidf_cos::Bytes {
    display_bytes_then(editor, bytes, signatures, captions, || {})
}

/// [`display_bytes`], calling `before_copy` once a copy is to be written, before it is: a caller
/// holding something only the working file's bytes can use (the renderer's parse of them, on
/// open) lets go of it there, so it isn't held while the copy is made.
pub(crate) fn display_bytes_then(
    editor: Option<&mut Editor>,
    bytes: &pidf_cos::Bytes,
    signatures: &mut [SignatureInfo],
    captions: &StatusCaptions,
    before_copy: impl FnOnce(),
) -> pidf_cos::Bytes {
    display_bytes_shown(editor, bytes, signatures, captions, before_copy).0
}

/// [`display_bytes_then`], with the document the displayed bytes were written from (the display
/// copy's, or the editor's when its working file `bytes` is what is displayed): what a render
/// pool of them compares with the next one to keep its decoded images (`RenderPool::with_basis`).
/// `None` without an editor.
pub(crate) fn display_bytes_shown(
    editor: Option<&mut Editor>,
    bytes: &pidf_cos::Bytes,
    signatures: &mut [SignatureInfo],
    captions: &StatusCaptions,
    before_copy: impl FnOnce(),
) -> (pidf_cos::Bytes, Option<pidf_cos::Document>) {
    let working = editor.as_ref().map(|e| e.cos.clone());
    match display_copy(editor, signatures, captions, before_copy) {
        Some((display, shown)) => (display, Some(shown)),
        None => (bytes.clone(), working),
    }
}

/// [`display_bytes_then`] without the working file's bytes: `None` where the working file is what
/// is displayed (no copy is needed, or it couldn't be written); else the copy and the document it
/// was written from.
fn display_copy(
    editor: Option<&mut Editor>,
    signatures: &mut [SignatureInfo],
    captions: &StatusCaptions,
    before_copy: impl FnOnce(),
) -> Option<(pidf_cos::Bytes, pidf_cos::Document)> {
    for sig in signatures.iter_mut() {
        sig.verdict_shown = false;
    }
    let e = editor?;
    let display = display_document(e, signatures, captions)?;
    before_copy();
    written_display_copy(e, &display, signatures).map(|bytes| (bytes, display))
}

/// What the display copy is, as a document: the editor's with appearances drawn for comments and
/// fields that have none, and the signature states drawn; `None` when nothing is drawn, so the
/// working file is what is displayed. Signatures whose state is drawn come back marked.
fn display_document(e: &mut Editor, signatures: &mut [SignatureInfo], captions: &StatusCaptions) -> Option<pidf_cos::Document> {
    let comments = pidf_annot::with_missing_appearances_cached(&e.cos, &mut e.appearances);
    let fields = pidf_forms::with_field_appearances_cached(comments.as_ref().unwrap_or(&e.cos), &mut e.field_appearances);
    if let Some(mut display) = fields.or(comments) {
        // Written whether or not a signature changed: the copy exists for the comments and fields.
        let _ = pidf_sign::show_status_layers(&mut display, signatures, captions);
        return Some(display);
    }
    // No comment or field needed an appearance, so there is no copy yet: build one only when a
    // signature's state would change it.
    if !pidf_sign::has_status_layers(&e.cos, signatures) {
        return None;
    }
    let mut display = e.cos.clone();
    pidf_sign::show_status_layers(&mut display, signatures, captions).then_some(display)
}

/// Write the display copy, or keep the working file when it cannot be written. The page then
/// shows the file's own artwork, so the marks are cleared. Losing the copy is a repair, so it is
/// logged, once however many refreshes lose it again. (Refreshes use [`written_display_copy`];
/// this form, with the working file to fall back on, is kept for its tests.)
#[cfg(test)]
pub(crate) fn write_display_copy(
    e: &mut Editor,
    bytes: &pidf_cos::Bytes,
    display: &pidf_cos::Document,
    signatures: &mut [SignatureInfo],
) -> pidf_cos::Bytes {
    written_display_copy(e, display, signatures).unwrap_or_else(|| bytes.clone())
}

/// [`write_display_copy`], `None` for "keep the working file".
fn written_display_copy(e: &mut Editor, display: &pidf_cos::Document, signatures: &mut [SignatureInfo]) -> Option<pidf_cos::Bytes> {
    match write_incremental(display, &SaveOptions::default()) {
        Ok(written) => Some(written.into()),
        Err(err) => {
            for sig in signatures.iter_mut() {
                sig.verdict_shown = false;
            }
            let line = format!("the display copy could not be written, so pages show the file as stored ({err})");
            if !e.cos.repair_log().contains(&line) {
                e.cos.note_repair(line);
            }
            None
        }
    }
}

/// The working file of an edit's refresh (`editor`'s document written incrementally, or its bytes
/// when it has no unsaved change) and what is displayed ([`display_bytes`]), with the signatures
/// `signatures_of` reads from the working file.
///
/// An unsigned document's display copy depends only on its objects, so both are written as one
/// file, the working file followed by the display copy's own update, where it can be
/// ([`pidf_cos::write_incremental_with_display`]): the working bytes are then the first part of
/// the display copy's buffer, and an edit copies the file once (perf audit A1 step 5). Where it
/// can't (a full save is needed, say), the two are written as before: the working file on a
/// scoped thread while this one writes the display copy (A1 step 3), joined before this returns.
/// A signed document draws signature states read from the working file, so its two writes go one
/// after the other. Each write is guarded (AGENTS.md §4): a panic is an error.
pub(crate) fn working_and_display(
    editor: &mut Editor,
    signed: bool,
    signatures_of: impl FnOnce(&pidf_cos::Document, &pidf_cos::Bytes) -> Vec<SignatureInfo>,
    captions: &StatusCaptions,
) -> Result<Refreshed, EditError> {
    // Test hook, read here: the write may run on another thread.
    #[cfg(test)]
    let panic_in_write = crate::take_refresh_write_panic();
    let working = |cos: &pidf_cos::Document| -> Result<pidf_cos::Bytes, EditError> {
        if !cos.is_modified() {
            return Ok(cos.source_bytes());
        }
        #[cfg(test)]
        assert!(!panic_in_write, "injected panic writing the working file");
        write_incremental(cos, &SaveOptions::default()).map(pidf_cos::Bytes::from).map_err(|e| EditError::Write(e.to_string()))
    };
    let guarded = |cos: &pidf_cos::Document| {
        guard(|| working(cos)).unwrap_or_else(|m| Err(EditError::Write(format!("writing the file failed unexpectedly ({m})"))))
    };
    if signed || !editor.cos.is_modified() {
        let bytes = guarded(&editor.cos)?;
        let mut signatures = if signed { signatures_of(&editor.cos, &bytes) } else { Vec::new() };
        let (display, shown) = display_bytes_shown(Some(editor), &bytes, &mut signatures, captions, || {});
        return Ok(Refreshed { bytes, display, signatures, shown });
    }
    // An unsigned document: no signature to read from the working file, so nothing to draw that
    // depends on it.
    let Some(shown) = display_document(editor, &mut [], captions) else {
        let bytes = guarded(&editor.cos)?;
        return Ok(Refreshed { display: bytes.clone(), bytes, signatures: Vec::new(), shown: Some(editor.cos.clone()) });
    };
    if let Some((bytes, display)) = written_together(
        &editor.cos,
        &shown,
        #[cfg(test)]
        panic_in_write,
    )? {
        return Ok(Refreshed { bytes, display, signatures: Vec::new(), shown: Some(shown) });
    }
    // The document the displayed bytes were written from: the copy's, or the working file's when
    // the copy couldn't be written.
    let shown_by = |copy: &Option<pidf_cos::Bytes>, working: &pidf_cos::Document| if copy.is_some() { shown.clone() } else { working.clone() };
    if cfg!(target_arch = "wasm32") {
        let bytes = guarded(&editor.cos)?;
        let copy = written_display_copy(editor, &shown, &mut []);
        let basis = shown_by(&copy, &editor.cos);
        let display = copy.unwrap_or_else(|| bytes.clone());
        return Ok(Refreshed { bytes, display, signatures: Vec::new(), shown: Some(basis) });
    }
    let cos = editor.cos.clone();
    let (bytes, display) = std::thread::scope(|scope| {
        let writer = std::thread::Builder::new().name("pidf-refresh-write".into()).spawn_scoped(scope, move || {
            #[cfg(test)]
            crate::record_refresh_write_off_thread();
            guarded(&cos)
        });
        let display = written_display_copy(editor, &shown, &mut []);
        let bytes = match writer {
            Ok(handle) => {
                handle.join().unwrap_or_else(|p| Err(EditError::Write(format!("writing the file failed unexpectedly ({})", panic_text(&p)))))
            }
            // No thread to be had: write here, after the copy.
            Err(_) => guarded(&editor.cos),
        };
        (bytes, display)
    });
    let bytes = bytes?;
    let basis = shown_by(&display, &editor.cos);
    let display = display.unwrap_or_else(|| bytes.clone());
    Ok(Refreshed { bytes, display, signatures: Vec::new(), shown: Some(basis) })
}

/// The working file of `cos` and its display copy `shown` (a copy of `cos` with more edits),
/// written as one file ([`pidf_cos::write_incremental_with_display`]): the working bytes are the
/// first part of the display copy's buffer. `None` when they can't be written that way, or the
/// write failed: the caller writes them apart, and reports what goes wrong then. A panic is an
/// error (AGENTS.md §4).
pub(crate) fn written_together(
    cos: &pidf_cos::Document,
    shown: &pidf_cos::Document,
    #[cfg(test)] panic_in_write: bool,
) -> Result<Option<(pidf_cos::Bytes, pidf_cos::Bytes)>, EditError> {
    let written = guard(|| {
        #[cfg(test)]
        assert!(!panic_in_write, "injected panic writing the working file");
        pidf_cos::write_incremental_with_display(cos, shown)
    })
    .map_err(|m| EditError::Write(format!("writing the file failed unexpectedly ({m})")))?;
    let Ok(Some(written)) = written else { return Ok(None) };
    let buffer = Arc::new(written.file);
    let Some(bytes) = pidf_cos::Bytes::prefix(buffer.clone(), written.working_len) else { return Ok(None) };
    #[cfg(test)]
    crate::record_refresh_written_together();
    Ok(Some((bytes, buffer.into())))
}

/// [`written_together`] for a refresh that draws no signature state: the editor's display
/// document, and the two written as one file, with that document.
pub(crate) fn working_and_display_together(
    e: &mut Editor,
    captions: &StatusCaptions,
) -> Option<(pidf_cos::Bytes, pidf_cos::Bytes, pidf_cos::Document)> {
    if !e.cos.is_modified() {
        return None;
    }
    let shown = display_document(e, &mut [], captions)?;
    let (bytes, display) = written_together(
        &e.cos,
        &shown,
        #[cfg(test)]
        false,
    )
    .ok()
    .flatten()?;
    Some((bytes, display, shown))
}

/// `bytes` in a buffer of exactly them: their own when they are all of it, else a copy. For
/// what must hold a file on its own (a saved file), never for the working file of an edit.
pub(crate) fn own_buffer(bytes: &pidf_cos::Bytes) -> Arc<Vec<u8>> {
    bytes.owned_buffer()
}

/// What [`working_and_display`] wrote.
pub(crate) struct Refreshed {
    /// The working file.
    pub(crate) bytes: pidf_cos::Bytes,
    /// What is displayed: the display copy, or the working file.
    pub(crate) display: pidf_cos::Bytes,
    /// The signatures, read from the working file (none for an unsigned document).
    pub(crate) signatures: Vec<SignatureInfo>,
    /// The document `display` was written from, for its render pool (`RenderPool::with_basis`).
    pub(crate) shown: Option<pidf_cos::Document>,
}

/// A panic's message, for an error.
fn panic_text(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

/// `doc` as the reader shows it: comments without an appearance stream drawn
/// (`pidf_annot::with_missing_appearances`) and form fields drawn from their values where the
/// file leaves that to the viewer. `None` when `doc` needs neither. The vector print draws from
/// this copy too, so what prints is what the page shows (#371, #3475 draw them for display only).
pub(crate) fn as_displayed(doc: &pidf_cos::Document) -> Option<pidf_cos::Document> {
    with_field_appearances(pidf_annot::with_missing_appearances(doc), doc)
}

/// Carry the marks across a revalidation that leaves the display copy alone, when it may: only
/// when every verdict is the one the copy was drawn with. Returns whether it did; otherwise the
/// copy has to be drawn again.
pub(crate) fn carry_verdict_marks(previous: &[SignatureInfo], next: &mut [SignatureInfo]) -> bool {
    let unchanged = previous.len() == next.len()
        && previous.iter().zip(next.iter()).all(|(p, n)| p.field == n.field && p.revision == n.revision && p.status == n.status);
    if unchanged {
        for (p, n) in previous.iter().zip(next.iter_mut()) {
            n.verdict_shown = p.verdict_shown;
        }
    }
    unchanged
}

/// `comments` (the display copy with comment appearances, if it needed any; else the document
/// itself) with its form fields drawn from their values where the file leaves that to the viewer.
fn with_field_appearances(comments: Option<pidf_cos::Document>, doc: &pidf_cos::Document) -> Option<pidf_cos::Document> {
    pidf_forms::with_field_appearances(comments.as_ref().unwrap_or(doc)).or(comments)
}

/// The reader shows the same pages in `a` and `b`: count, displayed size and rotation.
pub(crate) fn same_pages(a: &[pidf_render::PageInfo], b: &[pidf_render::PageInfo]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| (x.width - y.width).abs() < 0.01 && (x.height - y.height).abs() < 0.01 && x.rotation == y.rotation)
}

/// Each document-information field of `info` with its value in `cos` (`/Info`, else XMP), read
/// the way the full inspection reads them: NULs and spaces trimmed, empty is none.
pub(crate) fn info_fields<'a>(info: &'a mut DocInfo, cos: &pidf_cos::Document) -> [(&'a mut Option<String>, Option<String>); 6] {
    let read = |key| pidf_organize::info(cos, key).map(|v| v.trim_matches('\0').trim().to_string()).filter(|v| !v.is_empty());
    [
        (&mut info.title, read("Title")),
        (&mut info.author, read("Author")),
        (&mut info.subject, read("Subject")),
        (&mut info.keywords, read("Keywords")),
        (&mut info.creator, read("Creator")),
        (&mut info.producer, read("Producer")),
    ]
}

/// The copy PiDF displays when opening `bytes` with no trusted certificates and English
/// captions ([`display_bytes`]): appearances drawn, in memory only, for comments that have none
/// and form fields the file leaves to the viewer, and the state of each named-layer signature.
/// Render paths outside the app, such as the CLI, use this so their page images agree with the app
/// and independent viewers. It never changes the source document: a file with nothing to draw, an
/// unparseable file, a write failure or a parser panic gives back the original bytes.
pub fn display_bytes_for(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Arc<Vec<u8>> {
    guard(|| {
        let cos = pidf_cos::Document::open_with_password(bytes.clone(), password).ok()?;
        let mut signatures = signatures_of(&cos, &bytes, &TrustStore::default(), &pidf_sign::DigestCache::default());
        let layered = pidf_sign::has_status_layers(&cos, &signatures);
        let (mut display, added) = match as_displayed(&cos) {
            Some(display) => (display, true),
            None if layered => (cos, false),
            None => return None,
        };
        // As in the app, a layer recognised but not drawn after all makes no copy.
        let drawn = layered && pidf_sign::show_status_layers(&mut display, &mut signatures, &StatusCaptions::default());
        if !(added || drawn) {
            return None;
        }
        write_incremental(&display, &SaveOptions::default()).ok().map(Arc::new)
    })
    .ok()
    .flatten()
    .unwrap_or(bytes)
}

/// The password to give the renderer (`inspect`, `PageRenderer`) for `bytes` opened with
/// `password`. The renderer authenticates only the user password of R2–R4 files, so for their
/// owner password this is the user password that owner authentication recovers; otherwise it is
/// `password` itself. Render paths outside a [`Session`](crate::Session), such as the CLI, use this so the owner
/// password works there as it does in `doc_open`. A file that doesn't open with `password` keeps
/// it, so the renderer reports the same error it always did.
pub fn render_password_for(bytes: Arc<Vec<u8>>, password: Option<&str>) -> Option<String> {
    let password = password?;
    let recovered =
        guard(|| pidf_cos::Document::open_with_password(bytes, Some(password)).ok().and_then(|d| recovered_render_password(&d))).ok().flatten();
    Some(recovered.unwrap_or_else(|| password.to_owned()))
}

/// The user password owner authentication recovered from an R2–R4 `cos`, as the renderer takes it.
pub(crate) fn recovered_render_password(cos: &pidf_cos::Document) -> Option<String> {
    cos.security().and_then(|s| s.recovered_user_password()).map(|user| renderer_password(&user))
}

/// Fails when the renderer still draws text under an applied redaction mark.
///
/// Redaction decides what lies under a mark from the positions its own interpreter computes, and
/// its verify pass reuses them. Where they differ from the renderer's (a standard font without
/// /Widths, whose advances the interpreter approximates; a CMap
/// that it reads differently), a mark drawn over the text as displayed lies over glyphs the
/// interpreter believes are elsewhere: they stay in the file and nothing notices. The renderer is
/// what the user saw when placing the marks, so it is asked. `after` is written as a save would
/// write it, without the marks' own `overlays` (the box and its label are drawn on purpose), its
/// text is extracted, and a glyph still mostly inside a mark fails the edit: the caller keeps
/// the document as it was.
pub(crate) fn shown_under_redactions(
    after: &pidf_cos::Document,
    marks: &[(pidf_cos::ObjRef, pidf_redact::Mark)],
    overlays: &[pidf_cos::ObjRef],
    password: Option<&str>,
) -> Result<(), EditError> {
    use pidf_cos::Object;
    use pidf_redact::RedactError;
    let mut shown = after.clone();
    let model = pidf_model::pages(&shown);
    // A batch can move pages after the marks were collected: a mark is found by the page object it
    // was placed on, not by the index that page had when it was drawn. A page the batch deleted
    // takes its marks with it, so they are not checked against whatever page now holds the index.
    // One index, built once: each mark is resolved against it instead of scanning every page,
    // and the marks are grouped by resolved page in the same pass.
    let mut index: std::collections::HashMap<pidf_cos::ObjRef, usize> = std::collections::HashMap::new();
    for (i, p) in model.iter().enumerate() {
        index.entry(p.obj).or_insert(i);
    }
    let mut marked: Vec<usize> = Vec::new();
    let mut rects_of: std::collections::HashMap<usize, Vec<[f64; 4]>> = std::collections::HashMap::new();
    for (obj, m) in marks {
        let Some(&pi) = index.get(obj) else { continue };
        if !rects_of.contains_key(&pi) {
            marked.push(pi);
        }
        rects_of.entry(pi).or_default().extend(m.rects.iter().map(|r| [r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])]));
    }
    marked.sort_unstable();
    if marked.is_empty() {
        return Ok(());
    }
    for &pi in &marked {
        let Some(page) = model.get(pi) else { continue };
        let Some(Object::Array(list)) = page.dict.get(b"Contents").map(|c| (*shown.resolve(c)).clone()) else { continue };
        let kept: Vec<Object> = list.into_iter().filter(|o| !o.as_ref().is_some_and(|r| overlays.contains(&r))).collect();
        shown.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(kept))).map_err(|e| EditError::Write(e.to_string()))?;
    }
    let bytes = Arc::new(write_incremental(&shown, &SaveOptions::default()).map_err(|e| EditError::Write(e.to_string()))?);
    // Page geometry comes from the document as it is now written: a page moved earlier in the batch
    // brings its own size and rotation with it. `shown` is what was written: inspection reads it
    // rather than opening the bytes again.
    let pages = pidf_render::inspect_with_cos(bytes.clone(), Some(&shown), password).map_err(|e| EditError::Write(e.to_string()))?.pages;
    // The model counts one entry per `/Kids` entry; the renderer one per page it draws. If they
    // disagree, a mark's index could land on another page's text, and the check cannot confirm
    // the redaction.
    if pages.len() != model.len() {
        return Err(RedactError::AmbiguousPages.into());
    }
    let config = RenderConfig { password: password.map(Arc::from), ..Default::default() };
    let mut renderer = pidf_render::PageRenderer::new(bytes, config);
    let mut residue = 0;
    for &pi in &marked {
        let request = pidf_render::RenderRequest { page: pi, kind: pidf_render::RequestKind::Text, scale: 1.0, ..Default::default() };
        // A page that cannot be read back cannot be confirmed clean.
        let (Some(info), Some(text)) = (pages.get(pi), renderer.render(request).text) else { return Err(RedactError::Unreadable(pi + 1).into()) };
        let rects = rects_of.get(&pi).cloned().unwrap_or_default();
        for glyph in text.glyphs.iter().filter(|g| !text.glyph_text(g).trim().is_empty()) {
            let [x0, y0, x1, y1] = info.view_rect_to_user(glyph.rect).map(f64::from);
            let area = (x1 - x0) * (y1 - y0);
            if area.is_nan() || area <= 0.0 {
                continue;
            }
            // Redaction itself takes any glyph a fifth under a mark; one that is half under it
            // and still drawn was not where redaction thought it was.
            let under = |r: &[f64; 4]| (x1.min(r[2]) - x0.max(r[0])).max(0.0) * (y1.min(r[3]) - y0.max(r[1])).max(0.0) >= 0.5 * area;
            if rects.iter().any(under) {
                residue += 1;
            }
        }
    }
    if residue > 0 {
        return Err(RedactError::Residue(residue).into());
    }
    Ok(())
}
