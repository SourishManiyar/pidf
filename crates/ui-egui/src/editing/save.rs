use super::{PiDFApp, StagingName, staging_suffixes};
#[cfg(not(target_arch = "wasm32"))]
use crate::file_filter::AddFilterAnyCase as _;

/// A save held back by [`Dialog::OverwriteChanged`](crate::Dialog::OverwriteChanged): the file
/// on disk is another version than the document came from (#2166).
#[cfg(not(target_arch = "wasm32"))]
pub struct PendingOverwrite {
    pub id: pidf_engine::DocId,
    pub dest: String,
    target: SaveTarget,
    mode: SaveMode,
    /// What was to run once the document is written (close its tab, quit).
    after: Box<dyn FnOnce(&mut PiDFApp) + Send>,
}

/// A save held back by [`Dialog::LockSignatures`](crate::Dialog::LockSignatures) (#2149).
pub struct PendingLock {
    pub id: pidf_engine::DocId,
    target: SaveTarget,
    mode: SaveMode,
    /// What was to run once the document is written (close its tab, quit).
    after: Box<dyn FnOnce(&mut PiDFApp) + Send>,
}

/// Where Save writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveTarget {
    /// The file's own path; asks for one if the document has none (e.g. opened from bytes).
    InPlace,
    /// Always ask for a new location.
    As,
}

/// How a save runs once it knows where to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveMode {
    /// Here, the caller waiting: for a caller that goes on with the saved file (closing its tab,
    /// quitting, a script, tests).
    Wait,
    /// On a worker while the window goes on, the document read-only meanwhile (the File ▸ Save
    /// and Save As commands, perf audit A2), for a file of [`BACKGROUND_SAVE_FROM`] or more.
    /// Here for a smaller file, when jobs run inline or when there is no window.
    Background,
}

/// The size of working file from which a background save runs on a worker: about where writing
/// and flushing it starts to take a noticeable part of a second.
#[cfg(not(target_arch = "wasm32"))]
const BACKGROUND_SAVE_FROM: usize = 8 * 1024 * 1024;

/// A save running on a worker ([`SaveMode::Background`]).
#[cfg(not(target_arch = "wasm32"))]
pub struct RunningSave {
    id: pidf_engine::DocId,
    dest: String,
    name: String,
    done: std::sync::mpsc::Receiver<SaveResult>,
    /// What was to run once the document is written (close its tab, quit).
    after: Box<dyn FnOnce(&mut PiDFApp) + Send>,
}

/// What a save's worker reports: the checked, written file, or why not.
#[cfg(not(target_arch = "wasm32"))]
type SaveResult = Result<pidf_engine::SavedFile, SaveFailure>;

#[cfg(not(target_arch = "wasm32"))]
enum SaveFailure {
    /// Serializing, or the check that the bytes reopen, failed: nothing was written.
    Check(pidf_engine::EditError),
    /// Writing the file failed: the old file is as it was (`write_atomically`).
    Write(std::io::Error),
}

impl PiDFApp {
    /// Save the active document. Returns `true` if it was written.
    pub fn save_active(&mut self, target: SaveTarget) -> bool {
        match self.active {
            Some(i) => self.save_view(i, target),
            None => false,
        }
    }

    /// File ▸ Save and Save As: [`Self::save_active`], writing on a worker while the window goes
    /// on ([`SaveMode::Background`]). Returns `true` if it was written now (jobs run inline).
    pub fn save_active_in_background(&mut self, target: SaveTarget) -> bool {
        match self.active {
            Some(i) => self.save_then_mode(i, target, SaveMode::Background, |_| {}),
            None => false,
        }
    }

    /// Save the document shown in tab `index`. Returns `true` if it was written now. When it has
    /// to ask where (a new document, or Save As) it returns `false` and saves on a later frame,
    /// once the user has chosen.
    pub fn save_view(&mut self, index: usize, target: SaveTarget) -> bool {
        self.save_then(index, target, |_| {})
    }

    /// [`Self::save_view`], then `after` once the document is written: now, or on a later frame
    /// when the user had to choose where. `after` never runs when the save fails or is cancelled.
    pub(crate) fn save_then(&mut self, index: usize, target: SaveTarget, after: impl FnOnce(&mut Self) + Send + 'static) -> bool {
        self.save_then_mode(index, target, SaveMode::Wait, after)
    }

    /// [`Self::save_then`], run as `mode` says once it knows where to write.
    pub(crate) fn save_then_mode(
        &mut self,
        index: usize,
        target: SaveTarget,
        mode: SaveMode,
        after: impl FnOnce(&mut Self) + Send + 'static,
    ) -> bool {
        // What's typed in a field is part of what's saved (#166).
        if let Some(id) = self.views.get(index).map(|v| v.id)
            && !self.commit_typing_in(id)
        {
            return false;
        }
        let Some(id) = self.views.get(index).map(|v| v.id) else { return false };
        // A signature just placed with Fill & Sign is a removable comment unless it is flattened:
        // ask once whether to lock it into the page (#2149). Only while a Fill & Sign mark is still
        // there (undo may have taken it away), and never on a digitally signed document: locking
        // changes page content in an update, which validators report as a change after signing.
        let still_marked = self.session.get(id).is_some_and(|d| d.info.annotations.iter().any(|a| a.fill_sign));
        let signed = self.session.get(id).is_some_and(|d| d.is_signed());
        let answered = self.lock_answered.take() == Some(id);
        if self.ask_to_lock_signatures
            && !self.flatten_fill_sign_on_save
            && self.placed_signatures.contains(&id)
            && still_marked
            && !signed
            && !answered
        {
            self.pending_lock = Some(PendingLock { id, target, mode, after: Box::new(after) });
            self.dialog = Some(crate::Dialog::LockSignatures);
            return false;
        }
        let Some(doc) = self.session.get(id) else { return false };
        let (name, path) = (doc.name.clone(), doc.path.clone());
        // After Apply redactions, Save asks where and proposes the name with `_Redacted`.
        // In the web build a delivered step stays counted, so only the steps applied since the
        // last delivery make Save ask where.
        let redacted = self.views.get(index).is_some_and(|v| v.redactions_applied > 0);
        let not_delivered = self.views.get(index).is_some_and(|v| v.redactions_applied > v.redactions_downloaded);
        let name = if redacted { pidf_engine::redacted_file_name(&name) } else { name };
        // Undo past a saved Apply redactions brings back content that the file on disk has
        // redacted: ask where instead of writing it over that file. In the web build a delivered
        // step stays counted in `redactions_applied`, so fewer steps than were delivered means one
        // was undone.
        let unredacted = self.views.get(index).is_some_and(restores_saved_redactions);
        // The restored content is not a redacted copy: propose the name without `_Redacted`, so
        // the dialog's default is not the redacted file.
        let name = if unredacted && !redacted { unredacted_file_name(&name) } else { name };
        let target = if not_delivered || unredacted { SaveTarget::As } else { target };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let doc_path = path.clone();
            let destination = match (target, path, &self.save_override) {
                (_, _, Some(p)) => p.clone(),
                // An email attachment's temporary copy is no place to keep work: ask, as for a new
                // document (`is_mail_temp_copy`).
                // Neither is a path read back from a recovery sidecar until a save confirms it:
                // anyone who can write the recovery folder can name any file there (#3923).
                (SaveTarget::InPlace, Some(p), _) if !is_mail_temp_copy(&p) && !self.recovered_paths.contains(&id) => p,
                _ => {
                    let name = if name.to_ascii_lowercase().ends_with(".pdf") { name } else { format!("{name}.pdf") };
                    let dialog = rfd::AsyncFileDialog::new().add_filter_any_case("PDF", &["pdf"]).set_file_name(name);
                    let dialog = in_document_folder(dialog, doc_path.as_deref());
                    // The bytes are taken once the user has chosen, so edits made meanwhile are saved too.
                    self.ask_one(crate::pickers::Ask::Save(dialog), None, move |app, dest| {
                        // An Apply redactions or an Undo of one while the dialog was open makes the
                        // name it proposed wrong: ask again with the name for the current content.
                        let asked = (redacted, unredacted);
                        let changed = |v: &crate::DocView| v.id == id && (v.redactions_applied > 0, restores_saved_redactions(v)) != asked;
                        if let Some(index) = app.views.iter().position(changed) {
                            app.save_then_mode(index, SaveTarget::As, mode, after);
                            return;
                        }
                        app.save_doc_to_then(id, &dest.to_string_lossy(), target, mode, Box::new(after));
                    });
                    return false;
                }
            };
            self.save_doc_to_then(id, &destination, target, mode, Box::new(after))
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The web build delivers the bytes to the browser here: there is no file to wait for.
            let _ = (path, mode);
            if !self.flatten_fill_sign_for_save(id) {
                return false;
            }
            self.run_document_actions(id, pidf_engine::js::DocumentScriptEvent::WillSave);
            let bytes = match self.session.save_bytes(id) {
                Ok(b) => b,
                Err(e) => {
                    self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                    return false;
                }
            };
            // An embedding page that asked for saves (`?host=parent`) gets the bytes; otherwise
            // the browser downloads them.
            let to_host = self.host_save.is_some();
            let delivered = match &self.host_save {
                Some(save) => save(&name, &bytes, matches!(target, SaveTarget::As)),
                None => download(&name, &bytes),
            };
            match delivered {
                Ok(()) => {
                    // As the native save does: what was saved isn't asked about again (#2149).
                    if self.session.mark_saved(id, bytes, None).is_ok() {
                        self.placed_signatures.remove(&id);
                    }
                    if let Some(doc) = self.session.get(id)
                        && let Some(view) = self.views.get_mut(index)
                    {
                        view.document_changed(&doc.info);
                        // `redactions_applied` stays set: the document keeps its name here, so
                        // later downloads are named after the redacted copy too.
                        view.redactions_downloaded = view.redactions_applied;
                    }
                    // The host reports where the file went (and any failure) itself.
                    if !to_host {
                        self.notify_fmt("Downloaded {name}", &[("name", &name)]);
                    }
                    after(self);
                    true
                }
                Err(e) if to_host => {
                    self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e)]);
                    false
                }
                Err(e) => {
                    self.notify_fmt("Couldn't download {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                    false
                }
            }
        }
    }

    /// [`Self::save_doc_to`], then `after`. When `dest` is the document's own file and it is
    /// another version on disk than the one the document came from (something else wrote it
    /// since the open or the last save, #2166), it asks first: the save waits in
    /// `pending_overwrite` behind [`Dialog::OverwriteChanged`](crate::Dialog::OverwriteChanged).
    /// Returns `true` if written now.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_doc_to_then(
        &mut self,
        id: pidf_engine::DocId,
        dest: &str,
        target: SaveTarget,
        mode: SaveMode,
        after: Box<dyn FnOnce(&mut Self) + Send>,
    ) -> bool {
        // A save of it already running decides what is on disk: wait for it before comparing.
        self.wait_for_save(id);
        let own = self.session.get(id).and_then(|d| d.path.as_deref()).is_some_and(|p| crate::same_file(p, dest));
        if own && self.watch.disk_differs(id, dest, self.session.get(id).map(|d| d.saved_bytes())) {
            self.pending_overwrite = Some(PendingOverwrite { id, dest: dest.to_string(), target, mode, after });
            self.dialog = Some(crate::Dialog::OverwriteChanged);
            return false;
        }
        self.save_doc_to(id, dest, target, mode, after)
    }

    /// The dialog's Save anyway: write over the changed file.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn overwrite_changed_file(&mut self) {
        let Some(p) = self.pending_overwrite.take() else { return };
        self.save_doc_to(p.id, &p.dest, p.target, p.mode, p.after);
    }

    /// The dialog's Save as…: leave the file on disk as it is and ask where to put this version.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn save_changed_file_elsewhere(&mut self) {
        let Some(p) = self.pending_overwrite.take() else { return };
        if let Some(index) = self.views.iter().position(|v| v.id == p.id) {
            self.save_then_mode(index, SaveTarget::As, p.mode, p.after);
        }
    }

    /// The Lock signatures dialog answered (#2149): lock the document's Fill & Sign marks into
    /// its pages first when `lock`, then save as was asked. With `remember`, the answer becomes
    /// the preference (flatten on every save, or never ask again). Nothing changes when locking
    /// fails: the document still counts as holding a placed signature, so the next save asks
    /// again, and the answer isn't remembered. The placed-signature mark stays until the save
    /// succeeds, so a save that fails or is cancelled asks again too.
    pub(crate) fn answer_lock_signatures(&mut self, lock: bool, remember: bool) {
        let Some(p) = self.pending_lock.take() else { return };
        if lock && !self.flatten_fill_sign_on_save && !self.flatten_fill_sign_in(p.id) {
            return;
        }
        self.lock_answered = Some(p.id);
        if remember {
            if lock {
                self.flatten_fill_sign_on_save = true;
            } else {
                self.ask_to_lock_signatures = false;
            }
        }
        if let Some(index) = self.views.iter().position(|v| v.id == p.id) {
            self.save_then_mode(index, p.target, p.mode, p.after);
        }
    }

    /// Lock now, on the notice shown after a signature is placed (#2149): lock document `id`'s
    /// Fill & Sign marks into its pages, as the save-time question's Lock does but without
    /// saving. Undoable. The next save doesn't ask, as no Fill & Sign mark is left to lock; the
    /// placed-signature mark itself stays, so undoing the lock brings back both the notice and the
    /// save-time question. Never on a digitally signed document.
    pub(crate) fn lock_signatures_now(&mut self, id: pidf_engine::DocId) {
        if self.session.get(id).is_none_or(|d| d.is_signed()) {
            return;
        }
        if self.flatten_fill_sign_in(id) {
            self.notify_tr("Signature locked into the page.");
        }
    }

    /// Lock document `id`'s Fill & Sign marks into its pages (an undoable edit). Returns false,
    /// having told the user why, when that fails.
    fn flatten_fill_sign_in(&mut self, id: pidf_engine::DocId) -> bool {
        let before = self.session.get(id).map(|d| d.edit_generation());
        if let Err(e) = self.session.apply(id, pidf_engine::Edit::FlattenFillSign) {
            self.notify_error(e);
            return false;
        }
        if before != self.session.get(id).map(|d| d.edit_generation())
            && let Some(doc) = self.session.get(id)
            && let Some(view) = self.views.iter_mut().find(|v| v.id == id)
        {
            view.document_changed(&doc.info);
            // The marks left the comments: a selected one is gone, and its (page, index) could
            // now name another comment.
            view.comments.selected = None;
        }
        true
    }

    /// Write document `id` to `dest` and make it the document's file, then run `after`. Returns
    /// `true` if written now. With [`SaveMode::Background`] (and a window, jobs not inline) the
    /// work after the scripts and the commit of typing (serializing, the check that the bytes
    /// reopen, writing the file and its flush) runs on a worker, the document read-only meanwhile
    /// ([`pidf_engine::Session::begin_save`]); [`Self::poll_saves`] finishes it, `after` included.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_doc_to(
        &mut self,
        id: pidf_engine::DocId,
        dest: &str,
        target: SaveTarget,
        mode: SaveMode,
        after: Box<dyn FnOnce(&mut Self) + Send>,
    ) -> bool {
        // One save of a document at a time: a later one writes what it holds once the first has.
        self.wait_for_save(id);
        // Save As answers on a later frame: commit what was typed meanwhile, too (#166), even
        // if another tab is active by then.
        if !self.commit_typing_in(id) || !self.flatten_fill_sign_for_save(id) {
            return false;
        }
        let recovered = self.recovered_paths.contains(&id);
        let Some((name, full)) = self.session.get(id).map(|d| {
            // Save As to another file and a recovered document are clean copies, without earlier
            // revisions that may retain deleted pages or replaced text (#2165, #3923). A signed
            // document stays incremental so its signatures keep covering the file.
            let full = (target == SaveTarget::As || recovered)
                && !d.path.as_deref().is_some_and(|p| crate::same_file(p, dest))
                && d.read_only_reason.is_none()
                && !d.is_signed();
            (d.name.clone(), full)
        }) else {
            self.notify_tr("The document was closed before it could be saved.");
            return false;
        };
        self.run_document_actions(id, pidf_engine::js::DocumentScriptEvent::WillSave);
        let job = match self.session.save_job(id, full) {
            Ok(job) => job,
            Err(e) => {
                self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                return false;
            }
        };
        let destination = dest.to_string();
        #[cfg(test)]
        let (hold, flush_fails) = (self.save_hold.take(), self.save_flush_fails);
        // The check comes before the write, as it always has (#1698): bytes that don't reopen
        // never replace the file. The write is atomic, with its flush (`write_atomically`).
        let work = move || -> SaveResult {
            #[cfg(test)]
            if let Some(hold) = hold {
                let _ = hold.recv();
            }
            let saved = job.run().map_err(SaveFailure::Check)?;
            #[cfg(test)]
            if flush_fails {
                let full = |_: &std::fs::File| Err(std::io::Error::other("no space left on device (test)"));
                write_atomically_syncing(&destination, &saved.bytes, staging_suffixes(), full).map_err(SaveFailure::Write)?;
                return Ok(saved);
            }
            write_atomically(&destination, &saved.bytes).map_err(SaveFailure::Write)?;
            Ok(saved)
        };
        // A small file saves in milliseconds: a worker, a read-only document and a "Saving…" card
        // flashing past would buy nothing, so only a file that can hold the window that long goes
        // to one.
        let large = self.session.get(id).is_some_and(|d| d.bytes.len() >= self.background_save_from());
        let background = mode == SaveMode::Background && large && self.ctx.is_some() && !self.run_inline;
        if background && self.session.begin_save(id).is_ok() {
            let (tx, done) = std::sync::mpsc::channel();
            let ctx = self.ctx.clone();
            let run = move || {
                // A panic on the worker is a failed save, never a lost one: the document stays
                // unsaved and the file as it was (AGENTS.md §4).
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|p| {
                    let m = p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_default();
                    Err(SaveFailure::Check(pidf_engine::EditError::Write(format!("the save stopped unexpectedly ({m})"))))
                });
                let _ = tx.send(result);
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            };
            match std::thread::Builder::new().name("pidf-save".into()).spawn(run) {
                Ok(_) => {
                    self.saves.push(RunningSave { id, dest: dest.to_string(), name, done, after });
                    self.show_saving();
                    return false;
                }
                Err(e) => {
                    // No worker: the work was moved into the failed spawn, so say so; nothing was
                    // written and the document is as unsaved as before.
                    self.session.end_save(id);
                    self.notify_fmt("Couldn't save {name}: {e}", &[("name", &name), ("e", &e.to_string())]);
                    return false;
                }
            }
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err(SaveFailure::Check(pidf_engine::EditError::Write("the save stopped unexpectedly".into()))));
        self.finish_save(id, dest, &name, result, after)
    }

    /// The end of a save, here or on a worker: mark the document saved from the checked file, or
    /// say why it wasn't, leaving it unsaved and editable. Returns whether it was saved; runs
    /// `after` only then.
    #[cfg(not(target_arch = "wasm32"))]
    fn finish_save(&mut self, id: pidf_engine::DocId, dest: &str, name: &str, result: SaveResult, after: Box<dyn FnOnce(&mut Self) + Send>) -> bool {
        let saved = match result {
            Ok(saved) => saved,
            Err(failure) => {
                self.session.end_save(id);
                match failure {
                    SaveFailure::Check(e) => self.notify_fmt("Couldn't save {name}: {e}", &[("name", name), ("e", &e.to_string())]),
                    SaveFailure::Write(e) => self.notify_fmt("Couldn't save {name}: {e}", &[("name", dest), ("e", &e.to_string())]),
                }
                return false;
            }
        };
        // Our own write is not a change on disk to reload (#431).
        self.watch.known_now(id, dest);
        match self.session.mark_saved_from(id, saved, Some(dest.to_string())) {
            Ok(()) => {
                self.forget_recovery(id);
                self.placed_signatures.remove(&id);
                // The tab in use: `sync_views` brings any other tab of the document up to date.
                if let Some(doc) = self.session.get(id)
                    && let Some(view) = self.asking_tab(id).and_then(|i| self.views.get_mut(i))
                {
                    view.document_changed(&doc.info);
                }
                // Saving over a version that changed on disk keeps this one: nothing to ask.
                for view in self.views.iter_mut().filter(|v| v.id == id) {
                    view.disk_changed = false;
                    view.redactions_applied = 0;
                    view.redactions_undone_after_save = 0;
                    view.saved_redactions_cut_off = false;
                }
                self.notify_fmt("Saved {name}", &[("name", &short_name(dest))]);
                #[cfg(target_os = "macos")]
                crate::macos_association::repair(std::path::Path::new(dest));
                after(self);
                true
            }
            Err(e) => {
                self.notify_fmt("Saved, but reopening failed: {e}", &[("e", &e.to_string())]);
                false
            }
        }
    }

    /// Each frame: finish the saves whose workers are done, and keep "Saving…" on screen while
    /// one runs. A worker gone without an answer is a failed save.
    pub(crate) fn poll_saves(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut i = 0;
            while let Some(run) = self.saves.get(i) {
                let result = match run.done.try_recv() {
                    Ok(result) => result,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        i += 1;
                        continue;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        Err(SaveFailure::Check(pidf_engine::EditError::Write("the save stopped unexpectedly".into())))
                    }
                };
                let run = self.saves.remove(i);
                self.finish_save(run.id, &run.dest, &run.name, result, run.after);
            }
            self.show_saving();
        }
    }

    /// Wait for the save of document `id` that runs on a worker, if one does, and finish it: for
    /// what must see the document as that save leaves it (another save of it, closing its tab).
    pub(crate) fn wait_for_save(&mut self, id: pidf_engine::DocId) {
        #[cfg(not(target_arch = "wasm32"))]
        while let Some(i) = self.saves.iter().position(|r| r.id == id) {
            let run = self.saves.remove(i);
            let result =
                run.done.recv().unwrap_or_else(|_| Err(SaveFailure::Check(pidf_engine::EditError::Write("the save stopped unexpectedly".into()))));
            self.finish_save(run.id, &run.dest, &run.name, result, run.after);
            self.show_saving();
        }
        #[cfg(target_arch = "wasm32")]
        let _ = id;
    }

    /// Wait for every save running on a worker (quitting: none is cut off, and what it leaves
    /// unsaved is still asked about).
    pub fn wait_for_saves(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        while let Some(id) = self.saves.first().map(|r| r.id) {
            self.wait_for_save(id);
        }
    }

    /// The working-file size from which File ▸ Save runs on a worker ([`BACKGROUND_SAVE_FROM`],
    /// lowered by tests).
    #[cfg(not(target_arch = "wasm32"))]
    fn background_save_from(&self) -> usize {
        #[cfg(test)]
        if let Some(from) = self.background_save_from {
            return from;
        }
        BACKGROUND_SAVE_FROM
    }

    /// Whether a save of document `id` runs on a worker.
    pub fn saving_document(&self, id: pidf_engine::DocId) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.saves.iter().any(|r| r.id == id);
        #[cfg(target_arch = "wasm32")]
        {
            let _ = id;
            false
        }
    }

    /// Whether a save runs on a worker.
    pub fn saving(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return !self.saves.is_empty();
        #[cfg(target_arch = "wasm32")]
        false
    }

    /// "Saving <name>…" in the progress card while a save runs and no other job holds the card;
    /// taken down when the last one ends.
    #[cfg(not(target_arch = "wasm32"))]
    fn show_saving(&mut self) {
        let shown = self.saving_label.take();
        let ours = self.progress_notice.as_ref().is_some_and(|p| Some(&p.label) == shown.as_ref());
        let Some(run) = self.saves.first() else {
            if ours {
                self.progress_notice = None;
            }
            return;
        };
        if self.progress_notice.is_none() || ours {
            let label = crate::i18n::fmt(tl!("Saving {name}…"), &[("name", &short_name(&run.dest))]);
            self.progress_notice = Some(crate::widgets::ProgressNotice { label: label.clone(), fraction: 0.0, cancellable: false });
            self.saving_label = Some(label);
            if let Some(ctx) = &self.ctx {
                // The card's sweep moves while the worker runs.
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// Whether `path` is the temporary copy an email client opened an attachment from, so that Save
/// asks where to keep the document instead of writing to it.
///
/// Outlook opens an attachment from its own cache: `INetCache\Content.Outlook\<random>\` for
/// classic Outlook (`Temporary Internet Files\Content.Outlook\` on older Windows), and the
/// `Packages\Microsoft.OutlookForWindows_<id>` package folder for the new Outlook. The patterns
/// follow those layouts, so an ordinary folder that merely shares a name doesn't match. Saving there either fails,
/// because Outlook can still hold the file, or appears to work while the edits stay out of the
/// email and are deleted with the cache. Apple Mail opens one from `Mail Downloads/<UUID>/` in
/// its sandbox container, where other apps can't write, so saving there fails (#2751). Matched on
/// either separator and in any case, so it can be tested on every platform.
pub(crate) fn is_mail_temp_copy(path: &str) -> bool {
    let p = path.replace('\\', "/").to_ascii_lowercase();
    // Outlook's cache holds `<marker><random folder>/<file>`: exactly one folder, then the file.
    let in_outlook_cache = |marker: &str| {
        p.split_once(marker)
            .is_some_and(|(_, rest)| matches!(rest.split('/').collect::<Vec<_>>()[..], [dir, file] if !dir.is_empty() && !file.is_empty()))
    };
    in_outlook_cache("/inetcache/content.outlook/")
        || in_outlook_cache("/temporary internet files/content.outlook/")
        || p.contains("/packages/microsoft.outlookforwindows_")
        || p.contains("/library/containers/com.apple.mail/data/library/mail downloads/")
}

/// Whether `view` holds content that a saved or delivered Apply redactions removed: a saved step
/// is undone, cannot be redone, or (in the web build) fewer steps are in effect than were
/// delivered.
fn restores_saved_redactions(view: &crate::DocView) -> bool {
    view.redactions_undone_after_save > 0 || view.saved_redactions_cut_off || view.redactions_applied < view.redactions_downloaded
}

/// `name` without the `_Redacted` that [`pidf_engine::redacted_file_name`] adds before the
/// extension ("contract_Redacted.pdf" gives "contract.pdf"). Any other name is returned as it is.
pub(crate) fn unredacted_file_name(name: &str) -> String {
    let cut = name.len().saturating_sub(4);
    let (stem, ext) = match (name.get(..cut), name.get(cut..)) {
        (Some(stem), Some(ext)) if ext.eq_ignore_ascii_case(".pdf") => (stem, ext),
        _ => (name, ""),
    };
    match stem.strip_suffix("_Redacted") {
        Some(base) if !base.is_empty() => format!("{base}{ext}"),
        _ => name.to_string(),
    }
}

/// The folder a Save As style dialog should open in for a document stored at `path`: the
/// document's own folder, as Acrobat and Foxit do, instead of whichever folder the system picks.
/// `None` (keep the system's choice) for a new document, a path with no parent, or an email
/// attachment's temporary copy (`is_mail_temp_copy`), which is no place to keep work. Also right
/// for UNC paths on Windows (`\\server\share\dir\f.pdf` gives `\\server\share\dir`).
pub(crate) fn save_dialog_folder(path: Option<&str>) -> Option<std::path::PathBuf> {
    let path = path.filter(|p| !is_mail_temp_copy(p))?;
    let parent = std::path::Path::new(path).parent()?;
    (!parent.as_os_str().is_empty()).then(|| parent.to_path_buf())
}

/// `dialog` opened in the folder of the document stored at `path` ([`save_dialog_folder`]).
pub(crate) fn in_document_folder(dialog: rfd::AsyncFileDialog, path: Option<&str>) -> rfd::AsyncFileDialog {
    match save_dialog_folder(path) {
        Some(dir) => dialog.set_directory(dir),
        None => dialog,
    }
}

/// Write via a temporary file in the same directory and rename over the target, so a crash or
/// full disk never leaves a half-written PDF where the original was.
pub fn write_atomically(path: &str, bytes: &[u8]) -> std::io::Result<()> {
    write_atomically_with(path, bytes, staging_suffixes())
}

/// [`write_atomically`], trying the staging names that `suffixes` give.
pub(super) fn write_atomically_with(path: &str, bytes: &[u8], suffixes: impl IntoIterator<Item = u64>) -> std::io::Result<()> {
    write_atomically_syncing(path, bytes, suffixes, std::fs::File::sync_all)
}

/// [`write_atomically_with`], flushing the staging file with `sync_all` (the standard library's
/// in the app, a failing one in tests). The writer itself is the platform crate's, shared with
/// the tools and the CLI (#2166); the desktop app keeps its staging-name form.
pub(super) fn write_atomically_syncing(
    path: &str,
    bytes: &[u8],
    suffixes: impl IntoIterator<Item = u64>,
    sync_all: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    pidf_platform::staging::write_atomically_with(std::path::Path::new(path), bytes, StagingName::TagThenSuffix, suffixes, sync_all)
}

#[cfg(not(target_arch = "wasm32"))]
fn short_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string())
}

/// The MIME type a download of `name` is offered as, from its extension.
#[doc(hidden)]
pub fn download_mime_type(name: &str) -> &'static str {
    let ext = std::path::Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "csv" => "text/csv",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "xml" => "application/xml",
        "json" => "application/json",
        "xfdf" => "application/vnd.adobe.xfdf",
        "fdf" => "application/vnd.fdf",
        "rtf" => "application/rtf",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Offer bytes as a browser download.
#[cfg(target_arch = "wasm32")]
pub(crate) fn download(name: &str, bytes: &[u8]) -> Result<(), String> {
    use wasm_bindgen::JsCast;
    let err = |e: wasm_bindgen::JsValue| format!("{e:?}");
    let array = js_sys::Uint8Array::from(bytes);
    let parts = js_sys::Array::of1(&array);
    let opts = web_sys::BlobPropertyBag::new();
    opts.set_type(download_mime_type(name));
    let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &opts).map_err(err)?;
    let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(err)?;
    let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
    let a: web_sys::HtmlAnchorElement = document.create_element("a").map_err(err)?.dyn_into().map_err(|_| "anchor")?;
    a.set_href(&url);
    a.set_download(name);
    a.click();
    let _ = web_sys::Url::revoke_object_url(&url);
    Ok(())
}

/// Perf audit A2: File ▸ Save writes on a worker while the window goes on. (The web build has
/// no worker and no file: it delivers the bytes, and its tests aren't built.)
#[cfg(test)]
mod background_save_tests {
    use super::*;
    use pidf_engine::Edit;
    use std::time::{Duration, Instant};

    struct Dir(std::path::PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An app with a window to wake, showing one document opened from a file in a folder of its
    /// own, with an unsaved edit. Returns the file's path and its bytes as written.
    fn app_with_edited_file(tag: &str) -> (PiDFApp, Dir, String, Vec<u8>) {
        let dir = std::env::temp_dir().join(format!("pidf-background-save-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = PiDFApp::new();
        // Even this small file goes to a worker.
        app.background_save_from = Some(0);
        let original = app.session.create_blank(200.0, 300.0, 1).unwrap().to_vec();
        let path = dir.join("doc.pdf").to_string_lossy().into_owned();
        std::fs::write(&path, &original).unwrap();
        // Opened before there is a window, so it opens here.
        app.open_path(&path);
        assert_eq!(app.views.len(), 1);
        app.active = Some(0);
        assert!(app.apply_edit(title("Edited")));
        app.ctx = Some(egui::Context::default());
        (app, Dir(dir), path, original)
    }

    fn title(value: &str) -> Edit {
        Edit::SetInfo { key: "Title".into(), value: value.into() }
    }

    fn doc(app: &PiDFApp) -> &pidf_engine::Document {
        app.session.get(app.views[0].id).unwrap()
    }

    fn toast(app: &PiDFApp) -> String {
        app.toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    /// Frames until no save runs.
    fn until_saved(app: &mut PiDFApp) {
        let start = Instant::now();
        while app.saving() {
            assert!(start.elapsed() < Duration::from_secs(30), "the save never ended");
            app.poll_saves();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Release a held save in a moment, from another thread, while this one waits.
    fn release_soon(tx: std::sync::mpsc::Sender<()>) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            let _ = tx.send(());
        })
    }

    /// Save returns at once while its worker is held (it would hang here if it waited), shows
    /// "Saving…", refuses an edit with the reason meanwhile, and once the worker is done the
    /// file holds the document, which is saved and editable again.
    #[test]
    fn save_runs_on_a_worker_and_the_document_waits_read_only() {
        let (mut app, _dir, path, original) = app_with_edited_file("worker");
        let (tx, hold) = std::sync::mpsc::channel();
        app.save_hold = Some(hold);
        assert!(!app.save_active_in_background(SaveTarget::InPlace), "not written yet: it runs on a worker");
        assert!(app.saving() && doc(&app).is_saving());
        assert!(
            app.progress_notice.as_ref().is_some_and(|p| p.label.contains("Saving doc.pdf")),
            "{:?}",
            app.progress_notice.as_ref().map(|p| &p.label)
        );
        assert_eq!(std::fs::read(&path).unwrap(), original, "nothing written while it's held");
        assert!(!app.apply_edit(title("During")), "an edit is refused");
        assert!(toast(&app).contains("being saved"), "with the reason: {}", toast(&app));
        app.poll_saves();
        assert!(app.saving(), "a frame doesn't wait for it");
        tx.send(()).unwrap();
        until_saved(&mut app);
        let d = doc(&app);
        assert!(!d.dirty && !d.is_saving());
        assert_eq!(std::fs::read(&path).unwrap(), d.bytes.as_slice(), "the file holds the document");
        assert_eq!(d.info.title.as_deref(), Some("Edited"));
        assert!(toast(&app).contains("Saved doc.pdf"), "{}", toast(&app));
        assert!(app.progress_notice.is_none(), "the card goes with the save");
        assert!(app.apply_edit(title("After")), "editable again");
    }

    /// A small file saves at once, as before: the command returns with it written and saved.
    #[test]
    fn a_small_file_saves_at_once() {
        let (mut app, _dir, path, _) = app_with_edited_file("small");
        app.background_save_from = None;
        assert!(app.save_active_in_background(SaveTarget::InPlace), "written at once");
        assert!(!app.saving() && !doc(&app).dirty);
        assert_eq!(std::fs::read(&path).unwrap(), doc(&app).bytes.as_slice());
    }

    /// Quitting while a save runs waits for it: the file is written and nothing is left unsaved
    /// to ask about, so the quit goes on.
    #[test]
    fn quitting_during_a_save_waits_for_it() {
        let (mut app, _dir, path, _) = app_with_edited_file("quit");
        let (tx, hold) = std::sync::mpsc::channel();
        app.save_hold = Some(hold);
        assert!(!app.save_active_in_background(SaveTarget::InPlace));
        let release = release_soon(tx);
        let ctx = app.ctx.clone().unwrap();
        assert!(app.request_quit(&ctx), "the quit goes on once the save is done");
        release.join().unwrap();
        assert!(!app.saving());
        assert!(!doc(&app).dirty);
        assert_eq!(std::fs::read(&path).unwrap(), doc(&app).bytes.as_slice());
    }

    /// Closing the tab while its document is being saved waits for the save, then closes.
    #[test]
    fn closing_a_document_during_its_save_waits_for_it() {
        let (mut app, _dir, path, _) = app_with_edited_file("close");
        let (tx, hold) = std::sync::mpsc::channel();
        app.save_hold = Some(hold);
        assert!(!app.save_active_in_background(SaveTarget::InPlace));
        let saved_title = doc(&app).info.title.clone();
        let release = release_soon(tx);
        app.close_tab(0);
        release.join().unwrap();
        assert!(app.views.is_empty() && !app.saving());
        let mut check = pidf_engine::Session::new();
        let id = check.open("check.pdf", None, std::sync::Arc::new(std::fs::read(&path).unwrap()), None).unwrap();
        assert_eq!(check.get(id).unwrap().info.title, saved_title, "the edit reached the file");
    }

    /// A save that can't write (the disk full when the file is flushed, or a folder that can't be
    /// written) leaves the document unsaved and editable, and the file as it was.
    #[test]
    fn a_failed_save_keeps_the_document_unsaved_and_the_old_file() {
        let (mut app, dir, path, original) = app_with_edited_file("fails");
        app.save_flush_fails = true;
        assert!(!app.save_active_in_background(SaveTarget::InPlace));
        until_saved(&mut app);
        assert!(doc(&app).dirty && !doc(&app).is_saving(), "still unsaved");
        assert!(toast(&app).contains("Couldn't save") && toast(&app).contains("no space left"), "{}", toast(&app));
        assert_eq!(std::fs::read(&path).unwrap(), original, "the old file is untouched");
        let names = |d: &std::path::Path| std::fs::read_dir(d).unwrap().count();
        assert_eq!(names(&dir.0), 1, "no staging file is left behind");
        app.save_flush_fails = false;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o555)).unwrap();
            // Root writes anywhere: only check what a user sees.
            if std::fs::write(dir.0.join("probe"), b"").is_err() {
                assert!(!app.save_active_in_background(SaveTarget::InPlace));
                until_saved(&mut app);
                assert!(doc(&app).dirty, "still unsaved");
                assert_eq!(std::fs::read(&path).unwrap(), original, "the old file is untouched");
            }
            std::fs::set_permissions(&dir.0, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(app.apply_edit(title("Again")), "editable");
        assert!(!app.save_active_in_background(SaveTarget::InPlace));
        until_saved(&mut app);
        assert!(!doc(&app).dirty, "a later save works");
        assert_eq!(std::fs::read(&path).unwrap(), doc(&app).bytes.as_slice());
    }
}
