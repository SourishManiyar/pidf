use super::{Align, Align2, Color32, CornerRadius, DocInfo, Layout, Nav, Rect, Sense, Stroke, Tokens, icons, pos2, theme, vec2};

/// Page tools in the Pages panel's header (#4415): a menu, as Bookmark options is in its panel,
/// to insert a blank page or pages from a file, rotate, extract and delete. Each runs its
/// command on the selected pages (the current page when none is), so it does what Pages ▸ …
/// does; the items say so, apart from the thumbnails' own menu. `enabled` is false while the
/// document may not be assembled or a dialog is open. Returns the command a click asks for.
pub(super) fn page_tools(ui: &mut egui::Ui, enabled: bool) -> Option<&'static str> {
    let tools: [(&'static str, &str); 6] = [
        ("page.insert_blank", tl!("Insert a blank page after the selection")),
        ("page.insert", tl!("Insert pages from a file after the selection…")),
        ("page.rotate_ccw", tl!("Rotate the selected pages counterclockwise")),
        ("page.rotate", tl!("Rotate the selected pages clockwise")),
        ("page.extract", tl!("Extract the selected pages…")),
        ("page.delete", tl!("Delete the selected pages")),
    ];
    let mut picked = None;
    ui.add_enabled_ui(enabled, |ui| {
        let more = icons::button(ui, "ellipsis", 26.0, false, tl!("Page tools"));
        egui::Popup::menu(&more).show(|ui| {
            ui.set_min_width(260.0);
            for (id, label) in tools {
                let Some(spec) = pidf_engine::commands::command(id) else { continue };
                let item = egui::Button::image_and_text(icons::image(spec.icon, 16.0, ui.visuals().text_color()), label);
                if ui.add(item).clicked() {
                    picked = Some(id);
                    ui.close();
                }
            }
        });
    });
    picked
}

/// Size controls stay above the scroll area, so they remain reachable on long documents.
pub(super) fn thumbnail_size(ui: &mut egui::Ui, t: &Tokens, view: &mut crate::DocView, enabled: bool) {
    let before = view.thumbnail_zoom();
    let mut zoom = before;
    let label = ui
        .horizontal(|ui| {
            let label = ui.label(egui::RichText::new(tl!("Thumbnail size")).small().color(t.text_muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("{:.0}%", before * 100.0)).small().color(t.text_muted));
            });
            label
        })
        .inner;
    ui.add_enabled_ui(enabled, |ui| {
        ui.spacing_mut().slider_width = (ui.available_width() - 52.0 - 2.0 * ui.spacing().item_spacing.x).max(1.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled_ui(zoom > *crate::canvas::THUMBNAIL_ZOOM_RANGE.start(), |ui| {
                    icons::button(ui, "zoom-out", 26.0, false, tl!("Smaller thumbnails"))
                })
                .inner
                .clicked()
            {
                zoom -= 0.25;
            }
            let mut percent = zoom * 100.0;
            let range = (*crate::canvas::THUMBNAIL_ZOOM_RANGE.start() * 100.0)..=(*crate::canvas::THUMBNAIL_ZOOM_RANGE.end() * 100.0);
            ui.scope(|ui| {
                // The regular field fill blends into this panel; keep the slider's full rail visible.
                ui.visuals_mut().widgets.inactive.bg_fill = t.border;
                let slider = ui.add(egui::Slider::new(&mut percent, range).step_by(1.0).show_value(false).trailing_fill(true)).labelled_by(label.id);
                slider.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), f64::from(percent), tl!("Thumbnail size")));
            });
            zoom = percent / 100.0;
            if ui
                .add_enabled_ui(zoom < *crate::canvas::THUMBNAIL_ZOOM_RANGE.end(), |ui| {
                    icons::button(ui, "zoom-in", 26.0, false, tl!("Larger thumbnails"))
                })
                .inner
                .clicked()
            {
                zoom += 0.25;
            }
        });
    });
    if zoom != before {
        view.set_thumbnail_zoom(zoom);
    }
    ui.add_space(6.0);
}

/// The page thumbnails. A click goes to the page; ⌘/Ctrl-click and ⇧-click pick several pages
/// (the selection page commands and Print act on) without moving the document. Right-click
/// offers Extract, Cut, Copy and Paste on the selection, or on the page clicked; dragging
/// moves the selection, or the page grabbed, to the gap it is dropped on.
#[allow(clippy::too_many_arguments)]
pub(super) fn pages(
    ui: &mut egui::Ui,
    t: &Tokens,
    info: &DocInfo,
    view: &mut crate::DocView,
    modal: bool,
    keys: crate::page_keys::PageKeys,
    editable: bool,
    nav: &mut Option<Nav>,
) {
    let focus_id = ui.make_persistent_id(("pages-keyboard", view.id));
    view.pages_focus_id = Some(focus_id);
    let keyboard = ui.interact(ui.clip_rect(), focus_id, Sense::focusable_noninteractive());
    keyboard.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Group, ui.is_enabled(), tl!("Pages")));
    let owns_keyboard = keyboard.has_focus();
    // Escape remains with the panel after the pointer moves away.
    ui.memory_mut(|m| m.set_focus_lock_filter(focus_id, egui::EventFilter { escape: true, ..Default::default() }));
    // Escape drops the selection while the pointer is over the panel and nothing else wants the key.
    if !view.selected.is_empty()
        && (owns_keyboard || !ui.ctx().egui_wants_keyboard_input())
        && (owns_keyboard || ui.rect_contains_pointer(ui.clip_rect()))
        && keys.take(ui.ctx(), egui::Key::Escape)
    {
        view.clear_page_selection(Some(view.current));
    }
    // Delete (or Backspace) deletes the selection, or the current page, likewise.
    if editable
        && (owns_keyboard || !ui.ctx().egui_wants_keyboard_input())
        && (owns_keyboard || ui.rect_contains_pointer(ui.clip_rect()))
        && (keys.take(ui.ctx(), egui::Key::Delete) || keys.take(ui.ctx(), egui::Key::Backspace))
    {
        delete_pages(view, info.pages.len());
    }
    // A new current page scrolls its thumbnail into view, as little as it takes (Acrobat), but
    // not while thumbnails are dragged: then the change counts as seen. A wheel turned or a
    // scroll bar dragged by the user already wins over a scroll to a place in egui.
    let follow = view.panel_followed != Some(view.current) && view.panel_drag.is_none();
    view.panel_followed = Some(view.current);
    let available = (ui.available_width() - 16.0).max(1.0);
    let usual = (ui.available_width() - 40.0).clamp(1.0, 150.0);
    let w = (usual * view.thumbnail_zoom()).min(available);
    let count = info.pages.len();
    // Every thumbnail's place comes from the page sizes alone (rect math, no widgets), so only
    // the thumbnails near the visible area are built and painted: laying out thousands of them
    // every frame made scrolling janky. The full list still serves dragging, dropping and
    // following the current page, wherever it is.
    let spacing = ui.spacing().item_spacing.y;
    let label_font = theme::medium(12.0);
    // A label is one line (it truncates), and a line's height comes from the font's family
    // metrics, whatever the glyphs: measure it as laid out, so rows match the labels exactly.
    let label_h = ui.ctx().fonts_mut(|f| f.layout_no_wrap("0".to_owned(), label_font.clone(), Color32::PLACEHOLDER)).size().y;
    let avail = ui.available_rect_before_wrap();
    let mut layout = std::mem::take(&mut view.pages_rows);
    layout.update(&info.pages, RowsKey::new(w, spacing, label_h), pos2(avail.center().x, avail.top()));
    let clip = ui.clip_rect();
    let mut build: Vec<usize> = if count <= LAY_OUT_WHOLE { (0..count).collect() } else { layout.near(clip.expand(MARGIN)).collect() };
    // Rows held by the pointer, the keyboard or a menu stay built wherever they scroll: their
    // widget must see the drag end, keep its focus, or keep its menu open.
    build.extend(layout.keep.iter().copied().filter(|i| *i < count));
    build.sort_unstable();
    build.dedup();
    let mut keep = Vec::new();
    let mut dropped = false;
    if follow && let Some(r) = layout.placed.get(view.current) {
        ui.scroll_to_rect(r.with_max_y(r.bottom() + spacing + label_h), None);
    }
    for i in build {
        let (Some(p), Some(&rect)) = (info.pages.get(i), layout.placed.get(i)) else { continue };
        let sense = if editable { Sense::click_and_drag() } else { Sense::click() };
        let resp = ui.interact(rect, focus_id.with(("page-thumb", i)), sense);
        if rect.intersects(clip.expand(MARGIN)) {
            view.need_thumbnail(i, rect.intersects(clip));
        }
        // Only the primary button drags pages (the middle button scrolls, the secondary one opens the menu).
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if !view.target_pages().contains(&i) {
                view.click_page(i, egui::Modifiers::NONE, true);
            }
            view.panel_drag = Some(view.target_pages());
        }
        if resp.drag_stopped() {
            dropped = true;
        }
        if resp.has_focus() {
            // Tab and the arrow keys move focus to a neighbour, so that one has to exist.
            keep.extend([i.saturating_sub(1), i, i + 1]);
        } else if resp.dragged() || resp.is_pointer_button_down_on() {
            keep.push(i);
        }
        let info = crate::i18n::fmt(tl!("Page {label}"), &[("label", &p.label)]);
        let picked = view.selected.contains(&i);
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, picked, info.clone()));
        // The current page keeps its heavier border; picked pages share its fill.
        let selected = i == view.current;
        let press = theme::Press::track(ui, &resp);
        press.wash(ui, rect, 8, selected || picked);
        if picked {
            ui.painter().rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.5, t.accent), egui::StrokeKind::Inside);
        }
        let pr = rect.translate(press.offset()).shrink(8.0);
        ui.painter().rect_filled(pr, CornerRadius::ZERO, Color32::WHITE);
        if let Some(tex) = view.thumb(i) {
            ui.painter().image(tex.id(), pr, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        ui.painter().rect_stroke(
            pr,
            CornerRadius::ZERO,
            Stroke::new(if selected { 2.0 } else { 1.0 }, if selected { t.accent } else { t.border }),
            egui::StrokeKind::Outside,
        );
        // The label sits one item spacing under the thumbnail, centred, as a vertical layout
        // would put it; a long one is cut short (its full text on hover) so rows keep their height.
        let label_rect = Rect::from_min_size(pos2(avail.left(), rect.bottom() + spacing), vec2(avail.width(), label_h));
        let mut label_ui = ui.new_child(
            egui::UiBuilder::new().scope_id(focus_id.with(("page-label", i))).max_rect(label_rect).layout(Layout::top_down(Align::Center)),
        );
        label_ui.add(
            egui::Label::new(egui::RichText::new(&p.label).font(label_font.clone()).color(if selected || picked {
                t.accent_text
            } else {
                t.text_muted
            }))
            .truncate(),
        );
        let resp = theme::hand(resp);
        if resp.clicked() {
            ui.memory_mut(|m| m.request_focus(focus_id));
            let m = ui.input(|i| i.modifiers);
            if m.shift || m.command {
                view.click_page(i, m, true);
            } else {
                view.clear_page_selection(Some(i));
                // A page clicked here is in view already: the panel stays put.
                view.panel_followed = Some(i);
                *nav = Some(Nav::Page(i));
            }
        }
        let menu = resp.context_menu(|ui| {
            // A page outside the selection becomes the selection, as in the organize grid.
            if !view.target_pages().contains(&i) {
                view.click_page(i, egui::Modifiers::NONE, true);
            }
            if ui.button(tl!("Extract pages")).clicked() {
                view.pending_action = Some(crate::canvas::ViewAction::Extract);
                ui.close();
            }
            if ui.button(tl!("Split document…")).clicked() {
                if view.selected.is_empty() {
                    view.select_pages(&[i]);
                }
                view.pending_action = Some(crate::canvas::ViewAction::SplitBeforeSelected);
                ui.close();
            }
            if ui.add_enabled(editable, egui::Button::new(tl!("Replace pages…"))).clicked() {
                view.pending_action = Some(crate::canvas::ViewAction::ReplacePages);
                ui.close();
            }
            ui.separator();
            if ui.add_enabled(editable, egui::Button::new(tl!("Cut"))).clicked() {
                view.pending_action = Some(crate::canvas::ViewAction::CopyPages { cut: true });
                ui.close();
            }
            if ui.button(tl!("Copy")).clicked() {
                view.pending_action = Some(crate::canvas::ViewAction::CopyPages { cut: false });
                ui.close();
            }
            if ui.add_enabled(editable, egui::Button::new(tl!("Paste after"))).clicked() {
                view.pending_action = Some(crate::canvas::ViewAction::PastePages);
                ui.close();
            }
            ui.separator();
            let some_left = view.target_pages().len() < count;
            // Never every page: a document keeps at least one.
            if ui.add_enabled(editable && some_left, egui::Button::new(tl!("Delete pages"))).clicked() {
                delete_pages(view, count);
                ui.close();
            }
        });
        if menu.is_some() {
            keep.push(i);
        }
    }
    layout.keep = keep;
    // The list takes its whole height, built or not: the scroll bar and the scroll offset see
    // every page, and the space after the last label is what it always was.
    if let Some(first) = layout.placed.first() {
        ui.advance_cursor_after_rect(Rect::from_min_size(pos2(first.left(), avail.top()), vec2(first.width(), layout.height)));
        ui.add_space(4.0);
    }
    page_drag(ui, t, view, &layout.placed, dropped);
    file_drop(ui, t, view, &layout.placed, editable && !modal);
    view.pages_rows = layout;
}

/// Up to this many pages the panel builds every thumbnail, so each stays in the accessibility
/// tree (as the Comments panel does); a longer document builds only those near the visible area.
const LAY_OUT_WHOLE: usize = 100;
/// How far past the visible area thumbnails are built and their renders asked for (prefetch).
const MARGIN: f32 = 200.0;
/// A thumbnail is at most this many times as tall as it is wide: page sizes come from the file,
/// and a row of absurd height would leave the others nowhere finite to go.
const MAX_ASPECT: f32 = 100.0;

/// What the Pages panel's row geometry depends on besides the page sizes, as bits: thumbnail
/// width, the item spacing and the label's line height.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct RowsKey {
    width: u32,
    spacing: u32,
    label: u32,
}

impl RowsKey {
    fn new(width: f32, spacing: f32, label: f32) -> Self {
        Self { width: width.to_bits(), spacing: spacing.to_bits(), label: label.to_bits() }
    }
}

/// Where each Pages panel thumbnail goes, from prefix sums of the rows' heights: kept per view
/// and worked out again only when the pages' sizes, the thumbnail width, the spacing or the label
/// height change. Each row is the thumbnail (16 pt of frame around the page), one item spacing,
/// the label line, one item spacing and 4 pt, which is what the panel laid out before it kept
/// to the visible rows.
#[derive(Default)]
pub(crate) struct PageRows {
    key: RowsKey,
    /// Each page's width and height (as bits) the rows were worked out for.
    sizes: Vec<[u32; 2]>,
    /// The thumbnails' rects, from the list's top centre.
    local: Vec<Rect>,
    /// The thumbnails' rects on screen, for `origin`.
    placed: Vec<Rect>,
    origin: Option<egui::Pos2>,
    /// From the list's top to the bottom of the last label.
    height: f32,
    /// Rows built last frame because they were dragged, focused (with their neighbours) or showed
    /// their menu: they are built this frame too, wherever they are.
    keep: Vec<usize>,
}

impl PageRows {
    /// Bring the rows up to date for `pages` at `key`, with the list's top centre at `origin`.
    /// An unchanged document, width and position (an idle frame) reuse everything; scrolling
    /// only moves the rects.
    fn update(&mut self, pages: &[pidf_render::PageInfo], key: RowsKey, origin: egui::Pos2) {
        let same = self.key == key && self.sizes.len() == pages.len() && self.sizes.iter().zip(pages).all(|(s, p)| *s == size_bits(p));
        if !same {
            let w = f32::from_bits(key.width);
            let spacing = f32::from_bits(key.spacing);
            let label = f32::from_bits(key.label);
            self.key = key;
            self.sizes = pages.iter().map(size_bits).collect();
            self.local.clear();
            self.local.reserve(pages.len());
            // Summed in f64: thousands of rows in f32 would drift by whole points.
            let mut y = 0.0f64;
            for p in pages {
                let h = thumb_height(w, p);
                self.local.push(Rect::from_min_size(pos2(-(w + 16.0) / 2.0, y as f32), vec2(w + 16.0, h + 16.0)));
                y += f64::from(h + 16.0 + spacing + label + spacing + 4.0);
            }
            self.height = self.local.last().map_or(0.0, |r| r.bottom() + spacing + label);
            self.origin = None;
        }
        if self.origin != Some(origin) {
            use egui::emath::GuiRounding as _;
            self.placed.clear();
            self.placed.extend(self.local.iter().map(|r| r.translate(origin.to_vec2()).round_ui()));
            self.origin = Some(origin);
        }
    }

    /// The rows whose thumbnail or label reaches into `area`, top to bottom.
    fn near(&self, area: Rect) -> std::ops::Range<usize> {
        let label = f32::from_bits(self.key.spacing) + f32::from_bits(self.key.label);
        // Rows run down the panel without overlapping, so tops and bottoms both increase.
        let first = self.placed.partition_point(|r| r.bottom() + label < area.top());
        let end = self.placed.partition_point(|r| r.top() <= area.bottom());
        first..end.max(first)
    }
}

fn size_bits(p: &pidf_render::PageInfo) -> [u32; 2] {
    [p.width.to_bits(), p.height.to_bits()]
}

/// The height of page `p`'s thumbnail at width `w`: in proportion, but finite, never negative and
/// at most [`MAX_ASPECT`] widths, whatever size the file gives the page.
fn thumb_height(w: f32, p: &pidf_render::PageInfo) -> f32 {
    let h = w * p.height / p.width.max(1.0);
    if h.is_finite() { h.clamp(0.0, w * MAX_ASPECT) } else { 0.0 }
}

/// Files dragged in from outside go to the gap under the pointer: remember where the panel is
/// and that gap, for the app to take the drop, and show where the pages would go.
fn file_drop(ui: &mut egui::Ui, t: &Tokens, view: &mut crate::DocView, rows: &[Rect], editable: bool) {
    if !editable {
        return;
    }
    let clip = ui.clip_rect();
    view.pages_panel = Some(clip);
    let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|p| clip.contains(*p));
    view.panel_gap = pointer.filter(|_| view.panel_drag.is_none()).and_then(|p| panel_gap(rows, p.y));
    if pointer.is_none() || ui.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let painter = ui.painter().with_clip_rect(clip);
    painter.rect_stroke(clip.shrink(2.0), CornerRadius::same(6), Stroke::new(2.0, t.accent), egui::StrokeKind::Inside);
    if let (Some(gap), Some(first), Some(last)) = (view.panel_gap, rows.first(), rows.last()) {
        let y = rows.get(gap).map_or(last.bottom() + 2.0, |r| r.top() - 3.0);
        painter.line_segment([pos2(first.left(), y), pos2(first.right(), y)], Stroke::new(3.0, t.accent));
    }
}

/// Queue deleting the selection (or the current page) of a document of `n` pages, unless that
/// would leave no page. The selection goes; the current page stays on the page it showed, or on
/// the page that follows the deleted ones.
fn delete_pages(view: &mut crate::DocView, n: usize) {
    let mut pages = view.target_pages();
    pages.sort_unstable();
    pages.dedup();
    if pages.is_empty() || pages.len() >= n {
        return;
    }
    // Deleted pages before it shift it up; if it was deleted itself, the page after the deleted
    // run lands where it was (or the last page, when the deletion ran to the end).
    let before = pages.iter().filter(|p| **p < view.current).count();
    view.current = view.current.saturating_sub(before).min(n.saturating_sub(pages.len() + 1));
    view.clear_page_selection(None);
    view.pending_edit = Some(pidf_engine::Edit::DeletePages { pages });
}

/// The gap (0 = before the first page, n = after the last) the pointer points at in the Pages
/// panel, whose thumbnails are `rows`, top to bottom.
fn panel_gap(rows: &[Rect], y: f32) -> Option<usize> {
    let (i, r) = rows.iter().enumerate().min_by(|(_, a), (_, b)| (a.center().y - y).abs().total_cmp(&(b.center().y - y).abs()))?;
    Some(if y < r.center().y { i } else { i + 1 })
}

/// Where page `p` goes when `moving` (sorted) move to `to` (counted without them).
fn moved_index(p: usize, moving: &[usize], to: usize) -> usize {
    match moving.iter().position(|m| *m == p) {
        Some(k) => to + k,
        None => {
            let rest = p.saturating_sub(moving.iter().filter(|m| **m < p).count());
            if rest >= to { rest + moving.len() } else { rest }
        }
    }
}

/// While thumbnails are dragged: a bar on the gap they would go to, the page count by the
/// pointer, and scrolling near the panel's edges. On release, queue the move.
fn page_drag(ui: &mut egui::Ui, t: &Tokens, view: &mut crate::DocView, rows: &[Rect], dropped: bool) {
    let Some(mut moving) = view.panel_drag.clone() else { return };
    // A drag that ended while the panel was closed (or elsewhere) leaves nothing to drop.
    if !dropped && !ui.input(|i| i.pointer.primary_down()) {
        view.panel_drag = None;
        return;
    }
    let pointer = ui.input(|i| i.pointer.interact_pos());
    let gap = pointer.and_then(|p| panel_gap(rows, p.y));
    if let (Some(gap), Some(first), Some(last)) = (gap, rows.first(), rows.last()) {
        let y = rows.get(gap).map_or(last.bottom() + 20.0, |r| r.top() - 3.0);
        ui.painter().line_segment([pos2(first.left(), y), pos2(first.right(), y)], Stroke::new(3.0, t.accent));
    }
    if let Some(p) = pointer {
        let n = moving.len();
        let what = if n == 1 { tl!("1 page").to_string() } else { crate::i18n::fmt(tl!("{n} pages"), &[("n", &n.to_string())]) };
        ui.painter().text(p + vec2(14.0, 14.0), Align2::LEFT_TOP, what, theme::medium(12.0), t.accent_text);
        let clip = ui.clip_rect();
        let edge = 40.0;
        if p.y < clip.top() + edge {
            ui.scroll_with_delta(vec2(0.0, 10.0));
        } else if p.y > clip.bottom() - edge {
            ui.scroll_with_delta(vec2(0.0, -10.0));
        }
        ui.ctx().request_repaint();
    }
    if !dropped {
        return;
    }
    view.panel_drag = None;
    let Some(gap) = gap else { return };
    moving.sort_unstable();
    moving.dedup();
    let Some(&first) = moving.first() else { return };
    // `to` counts positions without the moving pages.
    let to = gap.saturating_sub(moving.iter().filter(|x| **x < gap).count());
    let contiguous = moving.windows(2).all(|w| w[1] == w[0] + 1);
    if contiguous && to == first {
        return;
    }
    view.current = moved_index(view.current, &moving, to);
    view.selected = (to..to + moving.len()).collect();
    view.pending_edit = Some(pidf_engine::Edit::MovePages { pages: moving, to });
}

#[cfg(test)]
mod page_moves {
    use super::{moved_index, panel_gap};
    use egui::{Rect, pos2};

    /// Above a thumbnail's middle is the gap before it; below is the gap after it.
    #[test]
    fn the_gap_follows_the_nearest_thumbnail() {
        let rows: Vec<Rect> = (0..3).map(|i| Rect::from_min_max(pos2(0.0, i as f32 * 100.0), pos2(50.0, i as f32 * 100.0 + 90.0))).collect();
        assert_eq!(panel_gap(&rows, -20.0), Some(0));
        assert_eq!(panel_gap(&rows, 30.0), Some(0));
        assert_eq!(panel_gap(&rows, 60.0), Some(1));
        assert_eq!(panel_gap(&rows, 260.0), Some(3));
        assert_eq!(panel_gap(&rows, 900.0), Some(3));
        assert_eq!(panel_gap(&[], 10.0), None);
    }

    /// The current page follows a move, whether it moved or others moved around it.
    #[test]
    fn pages_keep_their_identity_across_a_move() {
        // [0 1 2 3 4], move [1 2] to the end: [0 3 4 1 2].
        let order: Vec<usize> = (0..5).map(|p| moved_index(p, &[1, 2], 3)).collect();
        assert_eq!(order, [0, 3, 4, 1, 2]);
        // Move [3] to the front: [3 0 1 2 4].
        let order: Vec<usize> = (0..5).map(|p| moved_index(p, &[3], 0)).collect();
        assert_eq!(order, [1, 2, 3, 0, 4]);
    }
}

#[cfg(test)]
mod tests;
