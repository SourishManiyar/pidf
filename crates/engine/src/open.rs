//! Opening a document: preparing it away from the session, then registering it.

use std::sync::{Arc, OnceLock};

use pidf_cos::{SaveOptions, write_incremental};
use pidf_render::{DocInfo, OpenError, ParsedPdf, RenderConfig, RenderPool, inspect_for_rendering};

use crate::history::{Editor, Keys, TextBlocksCache};
use crate::{
    AppearanceCache, DocId, Document, Session, StatusCaptions, TrustStore, XFA_SCRIPTS_OFF, XfaLayout, display_bytes_shown, display_config, guard,
    info_fields, js, note_warnings, print_preview_layers, recovered_render_password, render_threads, same_pages, signatures_of, xfa, xfa_layout,
    xfa_values_from_datasets,
};

/// Immutable session state needed while a document is prepared away from its owning thread.
#[derive(Clone)]
pub struct OpenContext {
    now: Option<i64>,
    js_off: bool,
    trust: Arc<TrustStore>,
    highlight: bool,
    captions: Arc<StatusCaptions>,
    xfa_time_scale: u32,
}

/// A fully prepared document that has not yet been registered in a session.
pub struct PreparedDocument {
    document: Document,
}

struct DocumentOpenData<'a> {
    name: String,
    path: Option<String>,
    bytes: Arc<Vec<u8>>,
    info: DocInfo,
    /// The renderer's parse of `bytes`, for the render pool when it shows them.
    parsed: Option<ParsedPdf>,
    structure: Result<Result<pidf_cos::Document, pidf_cos::CosError>, Box<dyn std::any::Any + Send>>,
    render_password: Option<String>,
    password: Option<&'a str>,
    xfa: Option<XfaLayout>,
}

impl OpenContext {
    /// This context with Highlight fields `on`, which the document's scripts read as
    /// `app.runtimeHighlight` while it opens. A new document opens with the remembered setting
    /// while the session keeps the one of the document in front, which its scripts read.
    pub fn with_highlight(mut self, on: bool) -> Self {
        self.highlight = on;
        self
    }

    /// Prepare a document without mutating the session that supplied this context.
    pub fn prepare_open(
        &self,
        name: impl Into<String>,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        let name = name.into();
        guard(|| Session::prepare_open_unguarded(self, name, path, bytes, password))
            .unwrap_or_else(|m| Err(OpenError::Invalid(format!("reading it failed unexpectedly ({m})"))))
    }
}

impl Session {
    /// Snapshot the session state that affects open-time scripts, dates and signature trust.
    pub fn open_context(&self) -> OpenContext {
        OpenContext {
            now: self.now(),
            js_off: self.js_off,
            trust: self.trust.clone(),
            highlight: self.field_highlight,
            captions: self.captions.clone(),
            xfa_time_scale: self.xfa_time_scale.unwrap_or(1),
        }
    }

    /// Prepare a document without adding it to this session.
    pub fn prepare_open(
        &self,
        name: impl Into<String>,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        self.open_context().prepare_open(name, path, bytes, password)
    }

    /// Register a prepared document. This is the only open step that mutates the session.
    pub fn commit_open(&mut self, prepared: PreparedDocument) -> DocId {
        self.next_id += 1;
        let id = DocId(self.next_id);
        let mut document = prepared.document;
        document.id = id;
        // Trust or the interface language may have changed while it was prepared on another
        // thread.
        if !Arc::ptr_eq(&document.trust, &self.trust) {
            document.captions = self.captions.clone();
            Self::revalidate(&mut document, self.trust.clone());
        } else if *document.captions != *self.captions {
            Self::draw_captions(&mut document, self.captions.clone());
        }
        self.docs.push(document);
        self.run_open_scripts(id);
        id
    }

    /// Synchronous convenience API used by the CLI and automation.
    pub fn open(&mut self, name: impl Into<String>, path: Option<String>, bytes: Arc<Vec<u8>>, password: Option<&str>) -> Result<DocId, OpenError> {
        let prepared = self.prepare_open(name, path, bytes, password)?;
        Ok(self.commit_open(prepared))
    }

    /// What [`OpenContext::prepare_open`] runs inside its panic guard: read, decrypt and lay out
    /// the document, and run an XFA form's opening scripts.
    fn prepare_open_unguarded(
        context: &OpenContext,
        name: String,
        path: Option<String>,
        bytes: Arc<Vec<u8>>,
        password: Option<&str>,
    ) -> Result<PreparedDocument, OpenError> {
        let cos = std::panic::catch_unwind(|| pidf_cos::Document::open_with_password(bytes.clone(), password));
        let cos_doc = match &cos {
            Ok(Ok(d)) => Some(d),
            _ => None,
        };
        // Inspection reads the structure through the document just opened, and the renderer's
        // parse it makes is kept for the render pool: the file is parsed once by each.
        // The renderer authenticates on its own. It cannot use the owner password of R2–R4
        // files, so give it the user password that owner authentication recovers.
        let (info, parsed, render_password) = match inspect_for_rendering(bytes.clone(), cos_doc, password) {
            Ok((info, parsed)) => (info, parsed, password.map(str::to_owned)),
            Err(OpenError::WrongPassword) => {
                let user = cos_doc.and_then(recovered_render_password).ok_or(OpenError::WrongPassword)?;
                let (info, parsed) = inspect_for_rendering(bytes.clone(), cos_doc, Some(&user))?;
                (info, parsed, Some(user))
            }
            Err(e) => return Err(e),
        };
        // Dropped before any step writes the document again: the new bytes are parsed instead.
        let mut parsed = Some(parsed);
        // A dynamic XFA form is a shell around an XML template; lay the template out into real
        // pages and fields so the rest of the engine works on it. The original bytes stay: the
        // laid-out form is one appended revision.
        let opts = SaveOptions { mod_date: context.now.map(pidf_cos::pdf_date), ..SaveOptions::default() };
        // Write `work` as one more revision and reopen it: what the document then is. The notes
        // about damage repaired while reading the file stay with it (Document Properties), once.
        // The renderer's parse of the old bytes goes first, so two aren't held; on success
        // `parsed` is the new bytes', on failure the render pool parses whichever bytes it shows.
        let rebase = |work: &pidf_cos::Document, parsed: &mut Option<ParsedPdf>| -> Result<(Arc<Vec<u8>>, DocInfo, pidf_cos::Document), String> {
            *parsed = None;
            let new_bytes = write_incremental(work, &opts).map(Arc::new).map_err(|e| e.to_string())?;
            let mut new_cos = pidf_cos::Document::open_with_password(new_bytes.clone(), password).map_err(|e| e.to_string())?;
            let (new_info, new_parsed) =
                inspect_for_rendering(new_bytes.clone(), Some(&new_cos), render_password.as_deref()).map_err(|e| e.to_string())?;
            for line in work.repair_log() {
                if !new_cos.repair_log().contains(line) {
                    new_cos.note_repair(line.clone());
                }
            }
            *parsed = Some(new_parsed);
            Ok((new_bytes, new_info, new_cos))
        };
        let (bytes, info, cos, xfa) = match (info.xfa, cos) {
            (Some(pidf_render::Xfa::Dynamic), Ok(Ok(cos))) if pidf_xfa::existing_layout(&cos).is_none() => {
                let mut work = cos.clone();
                let laid_out =
                    guard(|| xfa_layout(&mut work)).unwrap_or_else(|m| Err(format!("laying it out failed unexpectedly ({m})"))).and_then(|report| {
                        if work.is_modified() { rebase(&work, &mut parsed).map(|(b, i, c)| (Some((b, i, c)), report)) } else { Ok((None, report)) }
                    });
                match laid_out {
                    Ok((Some((b, i, c)), report)) => (b, i, Ok(Ok(c)), Some(report)),
                    // Nothing laid out to write: the document is as it was.
                    Ok((None, report)) => (bytes, info, Ok(Ok(cos)), Some(report)),
                    Err(e) => {
                        let mut info = info;
                        info.warnings.push(format!("This dynamic XFA form could not be laid out: {e}"));
                        (bytes, info, Ok(Ok(cos)), None)
                    }
                }
            }
            // A static XFA form, or a dynamic one laid out earlier: its datasets may hold values
            // filled in by another viewer since; give the fields those values.
            (Some(_), Ok(Ok(cos))) => {
                let report = pidf_xfa::existing_layout(&cos);
                let mut work = cos.clone();
                let synced =
                    guard(|| xfa_values_from_datasets(&mut work)).unwrap_or_else(|m| Err(format!("reading its data failed unexpectedly ({m})")));
                match synced {
                    Ok(names) if names.is_empty() || !work.is_modified() => (bytes, info, Ok(Ok(cos)), report),
                    Ok(names) => match rebase(&work, &mut parsed) {
                        Ok((b, mut i, c)) => {
                            // The fields were rewritten from the XFA data: say so, and which.
                            let shown: Vec<&str> = names.iter().take(5).map(String::as_str).collect();
                            let more = if names.len() > shown.len() { format!(" and {} more", names.len() - shown.len()) } else { String::new() };
                            i.warnings.push(format!(
                                "{} form field value{} were taken from this form's XFA data (filled in by another viewer): {}{more}",
                                names.len(),
                                if names.len() == 1 { "" } else { "s" },
                                shown.join(", ")
                            ));
                            (b, i, Ok(Ok(c)), report)
                        }
                        Err(e) => {
                            let mut info = info;
                            info.warnings.push(format!("The values in this form's XFA data could not be applied: {e}"));
                            (bytes, info, Ok(Ok(cos)), report)
                        }
                    },
                    Err(e) => {
                        let mut info = info;
                        info.warnings.push(format!("The values in this form's XFA data could not be applied: {e}"));
                        (bytes, info, Ok(Ok(cos)), report)
                    }
                }
            }
            (_, cos) => (bytes, info, cos, None),
        };
        // A laid-out XFA form: its initialize and calculate scripts run now, as on opening in
        // Acrobat; what they change is one more revision, still nothing to save.
        let mut script_output = js::JsOutput::default();
        let mut ran_away = false;
        let xfa_template = match (&xfa, &cos) {
            (Some(_), Ok(Ok(c))) => xfa::template(c),
            _ => None,
        };
        let (bytes, info, cos) = match (&xfa, cos) {
            (Some(_), Ok(Ok(cos))) if !context.js_off => match xfa_template.clone() {
                Some(tpl) => {
                    let mut work = cos.clone();
                    let pages = info.pages.len();
                    let ran = guard(|| {
                        let mut run = xfa::XfaRun {
                            page_count: pages,
                            out: &mut script_output,
                            datasets: None,
                            ran_away: false,
                            highlight: context.highlight,
                            time_scale: context.xfa_time_scale,
                        };
                        let changes = xfa::on_open(&mut work, &tpl, &mut run);
                        if run.ran_away {
                            ran_away = true;
                        }
                        changes
                    })
                    .unwrap_or_else(|m| Err(format!("its scripts failed unexpectedly ({m})")));
                    match ran {
                        Ok(changes) if work.is_modified() => match rebase(&work, &mut parsed) {
                            Ok((b, mut i, c)) => {
                                // The file as saved differs from what opening shows: say so.
                                if !changes.is_empty() {
                                    i.warnings.push(format!(
                                        "This form's scripts changed it on opening ({}); saving keeps those changes",
                                        changes.describe()
                                    ));
                                }
                                (b, i, Ok(Ok(c)))
                            }
                            Err(e) => {
                                script_output.errors.push(format!("The form's scripts could not be applied: {e}"));
                                (bytes, info, Ok(Ok(cos)))
                            }
                        },
                        Ok(_) => (bytes, info, Ok(Ok(cos))),
                        Err(e) => {
                            script_output.errors.push(format!("The form's scripts could not run: {e}"));
                            (bytes, info, Ok(Ok(cos)))
                        }
                    }
                }
                None => (bytes, info, Ok(Ok(cos))),
            },
            (_, cos) => (bytes, info, cos),
        };
        // The catalog leads to no page, but the reader found pages by scanning: gather the page
        // objects into a page tree as one more revision, or page edits address none of them
        // (#1656). Kept only when the reader then shows the same pages, and never on a signed
        // document, where writing the repair could rewrite the file under its signatures.
        let (bytes, info, cos) = match cos {
            Ok(Ok(cos)) if !info.pages.is_empty() && pidf_organize::page_count(&cos).unwrap_or(0) == 0 => {
                let mut work = cos.clone();
                let signed = || pidf_sign::pdf::list(&cos, &bytes, &context.trust).iter().any(|s| s.signed);
                let rebuilt = match pidf_organize::recover_page_tree(&mut work) {
                    Ok(n) if n > 0 && work.is_modified() && !signed() => {
                        rebase(&work, &mut parsed).ok().filter(|(_, i, _)| same_pages(&i.pages, &info.pages))
                    }
                    _ => None,
                };
                match rebuilt {
                    Some((b, i, mut c)) => {
                        c.note_repair(format!("the page tree is missing; its {} pages were found by scanning the file", i.pages.len()));
                        (b, i, Ok(Ok(c)))
                    }
                    None => (bytes, info, Ok(Ok(cos))),
                }
            }
            cos => (bytes, info, cos),
        };
        // XFA notes survive the document being re-read after edits.
        let xfa_warnings: Vec<String> = if info.xfa.is_some() { info.warnings.clone() } else { Vec::new() };
        let mut document =
            Self::build_document(context, DocumentOpenData { name, path, bytes, info, parsed, structure: cos, render_password, password, xfa });
        // A script that ran away on open turns the form's scripts off for this document.
        document.xfa_template = if ran_away { None } else { xfa_template };
        document.js_output.append(script_output);
        if ran_away {
            document.xfa_scripts_off = true;
            document.js_output.errors.push(XFA_SCRIPTS_OFF.into());
        }
        note_warnings(&mut document.xfa_warnings, &xfa_warnings);
        Ok(PreparedDocument { document })
    }

    /// The last step of opening: build the document record and register it.
    fn build_document(context: &OpenContext, data: DocumentOpenData<'_>) -> Document {
        let DocumentOpenData { name, path, bytes, mut info, mut parsed, structure: cos, render_password, password, xfa } = data;
        let bytes = pidf_cos::Bytes::from(bytes);
        let mut config = RenderConfig { password: render_password.as_deref().map(Arc::from), ..Default::default() };
        let (mut editor, read_only_reason) = match cos {
            Ok(Ok(cos)) => {
                let keys = Keys { render: render_password.clone(), reopen: password.map(str::to_owned) };
                let saved = cos.bytes().clone();
                (
                    Some(Editor {
                        cos,
                        saved,
                        saved_keys: keys.clone(),
                        unsaved_file: false,
                        undo: std::collections::VecDeque::new(),
                        redo: Vec::new(),
                        keys,
                        appearances: AppearanceCache::default(),
                        field_appearances: pidf_forms::FieldAppearanceCache::default(),
                        text_blocks: TextBlocksCache::default(),
                    }),
                    None,
                )
            }
            Ok(Err(e)) => (None, Some(e.to_string())),
            Err(_) => (None, Some("the document structure could not be read for editing".into())),
        };
        let sig_cache = Arc::new(pidf_sign::DigestCache::default());
        let mut signatures = editor.as_ref().map(|e| signatures_of(&e.cos, &bytes, &context.trust, &sig_cache)).unwrap_or_default();
        // The inspection reads only `/Info`; a file stating its title or author only in XMP still
        // shows them (#2373).
        if let Some(e) = &editor {
            for (field, value) in info_fields(&mut info, &e.cos) {
                if field.is_none() {
                    *field = value;
                }
            }
        }
        // The print preview draws the layers as they print.
        config.print_layers = print_preview_layers(editor.as_ref().map(|e| &e.cos), &info.layers);
        // A display copy is parsed by the pool: the parse of the working file goes before the
        // copy is written, so the two aren't held together. When the file itself is shown, the
        // pool starts from its parse.
        let (display, shown) = display_bytes_shown(editor.as_mut(), &bytes, &mut signatures, &context.captions, || parsed = None);
        // The pool knows what its bytes were written from, so the first edit's pool keeps the
        // images the edit leaves alone (perf audit A1 step 1).
        let renderer = match shown {
            Some(basis) => RenderPool::with_basis(display.clone(), render_threads(), display_config(&config), parsed, basis, None),
            None => RenderPool::with_parsed(display.clone(), render_threads(), display_config(&config), parsed),
        };
        let (form, adopted) = editor
            .as_ref()
            .map(|e| {
                let mut fields = pidf_forms::fields_with_adopted(&e.cos);
                xfa::mark_script_buttons(&e.cos, &mut fields.items);
                (fields.items, fields.adopted_page_fields)
            })
            .unwrap_or_default();
        // Fields the file lists only as page widgets are adopted leniently; the file says so.
        if adopted > 0
            && let Some(e) = &mut editor
        {
            let line = if adopted == 1 {
                "the form's /Fields list omits 1 field; it was read from the page annotations".to_string()
            } else {
                format!("the form's /Fields list omits {adopted} fields; they were read from the page annotations")
            };
            e.cos.note_repair(line);
        }
        Document {
            id: DocId(0),
            name,
            path,
            bytes,
            display,
            info,
            renderer,
            password: render_password,
            dirty: false,
            generation: 0,
            snapshot_generation: 0,
            saving: false,
            read_only_reason,
            form: Arc::new(form),
            marker_scan: OnceLock::new(),
            links: OnceLock::new(),
            signatures: Arc::new(signatures),
            trust: context.trust.clone(),
            captions: context.captions.clone(),
            sig_cache,
            editor,
            config,
            js_output: Default::default(),
            js_runtime: Default::default(),
            js_zoom: 100.0,
            js_page: 0,
            live: Default::default(),
            xfa,
            xfa_template: None,
            xfa_scripts_off: false,
            xfa_exited: Default::default(),
            fonts_stale: false,
            xfa_warnings: Vec::new(),
            edit_notices: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use pidf_render::{PageRenderer, RenderRequest, RenderedPage};

    use crate::{DocId, Session};

    /// Page 1 of document `id`, through its render pool.
    fn pool_render(session: &Session, id: DocId) -> RenderedPage {
        let doc = session.get(id).expect("the document is open");
        doc.renderer.set_queue(vec![RenderRequest { page: 0, scale: 1.0, ..Default::default() }]);
        let start = std::time::Instant::now();
        loop {
            if let Some(page) = doc.renderer.try_recv() {
                assert!(page.error.is_none(), "{:?}", page.error);
                return page;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(30), "the page never rendered");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Opening `bytes`: the documents `pidf-cos` opened and the renderer parsed on this thread,
    /// and the document.
    fn open_counting(bytes: Vec<u8>) -> (u64, u64, Session, DocId) {
        let (cos, renderer) = (pidf_cos::Document::opens_on_this_thread(), pidf_render::parses_on_this_thread());
        let mut session = Session::new();
        let id = session.open("counted.pdf", None, Arc::new(bytes), None).expect("opens");
        (pidf_cos::Document::opens_on_this_thread() - cos, pidf_render::parses_on_this_thread() - renderer, session, id)
    }

    /// F-03: opening a file parses it once for each engine, a damaged one (no cross-reference
    /// table, which lopdf used to load a third time) too. `pidf-cos` opens it once, for the
    /// editor, and inspection reads the structure through that document; the renderer parses it
    /// once, for inspection, and the render pool starts from that parse, so drawing a page
    /// parses nothing more. The page is drawn as a renderer that parses the file itself draws it.
    #[test]
    fn opening_parses_the_file_once_per_engine() {
        let whole = pidf_testkit::Pdf::new()
            .obj("<< /Type /Catalog /Pages 2 0 R >>")
            .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R >>")
            .stream("", "0 0 1 rg 20 20 160 60 re f")
            .build();
        let table = whole.windows(6).position(|w| w == b"\nxref\n").expect("a table") + 1;
        let trailer = whole.windows(8).position(|w| w == b"trailer\n").expect("a trailer");
        let startxref = whole.windows(10).position(|w| w == b"startxref\n").expect("startxref");
        let damaged = [&whole[..table], &whole[trailer..startxref], b"%%EOF\n"].concat();
        for (name, bytes) in [("whole", whole), ("no cross-reference table", damaged)] {
            let (cos, renderer, session, id) = open_counting(bytes);
            assert_eq!((cos, renderer), (1, 1), "{name}: pidf-cos opens, renderer parses");
            let doc = session.get(id).expect("open");
            assert!(doc.display.same(&doc.bytes), "{name}: nothing is drawn for display: the file itself is shown");
            let shown = pool_render(&session, id);
            assert_eq!(doc.renderer.stats().parser_builds, 0, "{name}: the render pool parses nothing");
            let request = RenderRequest { page: 0, scale: 1.0, ..Default::default() };
            let fresh = PageRenderer::new(doc.display.clone(), crate::display_config(&doc.config)).render(request);
            assert_eq!((shown.width, shown.height), (fresh.width, fresh.height));
            assert!(shown.rgba == fresh.rgba, "{name}: the page is drawn as a fresh renderer draws it");
        }
    }

    /// A file shown through a display copy (a comment without an appearance, drawn for display
    /// only) gives up the parse of its working file before the copy is written: the render pool
    /// parses the copy, the only bytes it shows.
    #[test]
    fn a_display_copy_is_parsed_by_the_pool_not_kept_alongside() {
        let bytes = pidf_testkit::Pdf::new()
            .obj("<< /Type /Catalog /Pages 2 0 R >>")
            .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Annots [4 0 R] >>")
            .obj("<< /Type /Annot /Subtype /Square /Rect [20 20 180 80] /C [1 0 0] /BS << /W 4 >> >>")
            .build();
        let (cos, renderer, session, id) = open_counting(bytes);
        assert_eq!((cos, renderer), (1, 1));
        let doc = session.get(id).expect("open");
        assert!(!doc.display.same(&doc.bytes), "the comment is drawn into a display copy");
        let shown = pool_render(&session, id);
        assert_eq!(doc.renderer.stats().parser_builds, 1, "the pool parses the display copy");
        let fresh = PageRenderer::new(doc.display.clone(), crate::display_config(&doc.config)).render(RenderRequest {
            page: 0,
            scale: 1.0,
            ..Default::default()
        });
        assert!(shown.rgba == fresh.rgba);
    }
}
