//! The Pages panel on long documents builds only the thumbnails near its visible area, and still
//! follows the current page, takes drops and moves dragged pages anywhere in the document.

use super::{LAY_OUT_WHOLE, MARGIN, PageRows, RowsKey};
use crate::{PiDFApp, RightPanel};
use egui::accesskit::Role;
use egui::{Rect, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};

/// `pages` blank letter pages with the Pages panel open.
fn long_document(pages: usize) -> Harness<'static, PiDFApp> {
    let mut h = Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |_cc| {
        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        let bytes = app.session.create_blank(612.0, 792.0, pages).unwrap();
        app.open_bytes("long.pdf", None, bytes.as_ref().clone()).unwrap();
        app.right = Some(RightPanel::Pages);
        app
    });
    h.run_steps(4);
    h
}

/// The visible part of the Pages panel.
fn panel(h: &Harness<'static, PiDFApp>) -> Rect {
    h.state().views[0].pages_panel.expect("the Pages panel is shown and takes dropped files")
}

/// The Pages panel's thumbnails that exist as widgets: (page index, rect on screen).
fn built(h: &Harness<'static, PiDFApp>) -> Vec<(usize, Rect)> {
    let panel = panel(h);
    let mut thumbs: Vec<(usize, Rect)> = h
        .query_all_by_role(Role::Button)
        .filter_map(|n| {
            let page = n.accesskit_node().label()?.strip_prefix("Page ")?.parse::<usize>().ok()?.checked_sub(1)?;
            let r = n.rect();
            panel.x_range().contains(r.center().x).then_some((page, r))
        })
        .collect();
    thumbs.sort_by_key(|(page, _)| *page);
    thumbs
}

fn thumb(h: &Harness<'static, PiDFApp>, page: usize) -> Rect {
    built(h).into_iter().find(|(p, _)| *p == page).map(|(_, r)| r).unwrap_or_else(|| panic!("page {} has a thumbnail", page + 1))
}

/// Go to `page` in the document; the panel follows it.
fn go_to(h: &mut Harness<'static, PiDFApp>, page: usize) {
    h.state_mut().views[0].goto = Some((page, 0.0));
    // Well past egui's longest scroll animation (about 0.3 s).
    h.run_steps(40);
    assert_eq!(h.state().views[0].current, page);
}

#[test]
fn a_long_document_builds_only_the_thumbnails_near_the_visible_panel() {
    let mut h = long_document(2_000);
    let check = |h: &Harness<'static, PiDFApp>| {
        let panel = panel(h);
        let thumbs = built(h);
        // About four letter pages fit the panel; with the prefetch margin above and below, a
        // handful more. Before the panel kept to its visible rows it built all 2,000.
        assert!((2..=12).contains(&thumbs.len()), "{} thumbnails built: {:?}", thumbs.len(), thumbs.iter().map(|t| t.0).collect::<Vec<_>>());
        for (page, r) in &thumbs {
            assert!(r.intersects(panel.expand(MARGIN + 30.0)), "page {} is built far from the panel: {r:?} vs {panel:?}", page + 1);
        }
        // Consecutive pages, as the panel shows them.
        assert!(thumbs.windows(2).all(|w| w[1].0 == w[0].0 + 1), "{thumbs:?}");
        thumbs
    };
    assert_eq!(check(&h).first().map(|t| t.0), Some(0));
    go_to(&mut h, 1_200);
    let thumbs = check(&h);
    assert!(thumbs.iter().any(|t| t.0 == 1_200));
}

#[test]
fn a_short_document_builds_every_thumbnail() {
    let h = long_document(LAY_OUT_WHOLE);
    assert_eq!(built(&h).len(), LAY_OUT_WHOLE, "every page stays in the accessibility tree");
}

#[test]
fn the_current_page_far_down_a_long_document_scrolls_into_view() {
    let mut h = long_document(2_000);
    go_to(&mut h, 1_700);
    let panel = panel(&h);
    let r = thumb(&h, 1_700);
    assert!(panel.contains_rect(r), "page 1701's thumbnail {r:?} shows in the panel {panel:?}");
    // And back up, past everything built on the way down.
    go_to(&mut h, 3);
    assert!(panel.contains_rect(thumb(&h, 3)));
}

#[test]
fn files_dropped_far_down_a_long_document_go_to_the_gap_under_the_pointer() {
    let mut h = long_document(2_000);
    go_to(&mut h, 1_000);
    // The top quarter of page 1001's thumbnail is the gap before it, the bottom quarter the one
    // after it: the rows the gap is worked out from are where the thumbnails are drawn.
    let r = thumb(&h, 1_000);
    h.hover_at(r.center() - vec2(0.0, r.height() * 0.25));
    h.run_steps(2);
    assert_eq!(h.state().views[0].panel_gap, Some(1_000));
    h.hover_at(r.center() + vec2(0.0, r.height() * 0.25));
    h.run_steps(2);
    assert_eq!(h.state().views[0].panel_gap, Some(1_001));
}

#[test]
fn a_thumbnail_dragged_past_the_top_of_a_long_document_scrolls_there_and_moves() {
    let mut h = long_document(2_000);
    go_to(&mut h, 1_000);
    let start = panel(&h).expand(MARGIN + 30.0);
    let first_near = built(&h).into_iter().filter(|(_, r)| r.intersects(start)).map(|t| t.0).min().expect("thumbnails");
    let from = thumb(&h, 1_000).center();
    h.hover_at(from);
    h.run_steps(1);
    h.drag_at(from);
    h.run_steps(1);
    h.hover_at(from - vec2(0.0, 30.0));
    h.run_steps(2);
    assert_eq!(h.state().views[0].panel_drag, Some(vec![1_000]));
    // Hold the pointer by the panel's top edge: the panel scrolls up, 10 points a frame, far past
    // the thumbnails built when the drag began, the dragged one among them.
    let top = panel(&h).top() + 10.0;
    h.hover_at(pos2(from.x, top));
    h.run_steps(250);
    assert!(h.state().views[0].panel_drag.is_some(), "the drag outlives its thumbnail scrolling away");
    // The dragged thumbnail is now well outside the rows built for the view, and still built.
    let away = thumb(&h, 1_000);
    assert!(away.top() > panel(&h).bottom() + MARGIN + 30.0, "page 1001 scrolled away: {away:?} vs {:?}", panel(&h));
    let target = built(&h).into_iter().find(|(_, r)| r.top() > top + 60.0).expect("a thumbnail below the edge");
    assert!(target.0 + 3 < first_near, "page {} was far from the view when the drag began (from page {})", target.0 + 1, first_near + 1);
    // Drop it on the top half of that thumbnail: page 1001 goes before it.
    let to = target.1.center() - vec2(0.0, target.1.height() * 0.25);
    h.hover_at(to);
    h.run_steps(2);
    h.drop_at(to);
    h.run_steps(4);
    let view = &h.state().views[0];
    assert!(view.panel_drag.is_none());
    assert_eq!(view.selected.iter().copied().collect::<Vec<_>>(), vec![target.0], "the moved page lands at the gap and stays selected");
    assert_eq!(h.state().session.get(view.id).unwrap().can_undo(), Some("Move page"));
}

fn page(width: f32, height: f32) -> pidf_render::PageInfo {
    pidf_render::PageInfo { width, height, label: String::new(), crop: [0.0, 0.0, width, height], rotation: 0 }
}

#[test]
fn rows_stay_finite_and_ordered_whatever_the_page_sizes() {
    let pages = [
        page(612.0, 792.0),
        page(0.0, 0.0),
        page(f32::NAN, 100.0),
        page(100.0, f32::NAN),
        page(100.0, -5.0),
        page(1.0, f32::MAX),
        page(f32::INFINITY, f32::INFINITY),
        page(792.0, 612.0),
    ];
    let mut rows = PageRows::default();
    rows.update(&pages, RowsKey::new(150.0, 4.0, 15.0), pos2(500.0, 100.0));
    assert_eq!(rows.placed.len(), pages.len());
    for w in rows.placed.windows(2) {
        assert!(w[0].is_finite() && w[1].is_finite(), "{w:?}");
        assert!(w[1].top() >= w[0].bottom() + 4.0 + 15.0 + 4.0 + 4.0 - 0.1, "rows don't overlap: {w:?}");
    }
    // A letter page: 150 wide, in proportion, plus its frame, centred on the origin.
    let first = rows.placed[0];
    assert_eq!((first.width(), first.top(), first.center().x), (166.0, 100.0, 500.0));
    assert!((first.height() - (150.0 * 792.0 / 612.0 + 16.0)).abs() < 0.05);
    // A sliver of a page is at most a hundred widths tall.
    assert!(rows.placed[5].height() <= 150.0 * 100.0 + 16.0);
    assert!((rows.height - (rows.placed[7].bottom() + 4.0 + 15.0 - 100.0)).abs() < 0.05);
    // The visible range found by bisection is the one a scan finds.
    for area in [Rect::from_min_max(pos2(0.0, 300.0), pos2(900.0, 700.0)), Rect::from_min_max(pos2(0.0, -50.0), pos2(900.0, 120.0))] {
        let scan: Vec<usize> = rows
            .placed
            .iter()
            .enumerate()
            .filter(|(_, r)| r.bottom() + 4.0 + 15.0 >= area.top() && r.top() <= area.bottom())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(rows.near(area).collect::<Vec<_>>(), scan);
    }
    assert!(rows.near(Rect::from_min_max(pos2(0.0, 1e9), pos2(900.0, 2e9))).is_empty());
}

#[test]
fn no_pages_make_no_rows() {
    let mut rows = PageRows::default();
    rows.update(&[], RowsKey::new(150.0, 4.0, 15.0), pos2(0.0, 0.0));
    assert!(rows.placed.is_empty());
    assert_eq!(rows.height, 0.0);
    assert!(rows.near(Rect::EVERYTHING).is_empty());
}

#[test]
fn an_idle_frame_reuses_the_rows_and_scrolling_only_moves_them() {
    let pages: Vec<_> = (0..1_000).map(|i| page(612.0, 792.0 + i as f32)).collect();
    let mut rows = PageRows::default();
    let key = RowsKey::new(150.0, 4.0, 15.0);
    rows.update(&pages, key, pos2(10.0, 20.0));
    let local = rows.local.as_ptr();
    let placed = rows.placed.clone();
    // Same pages, width and place: nothing is worked out again.
    rows.placed.clear();
    rows.update(&pages, key, pos2(10.0, 20.0));
    assert!(rows.placed.is_empty(), "an idle frame rebuilt the rows");
    // Scrolled: the same rows, moved.
    rows.update(&pages, key, pos2(10.0, -480.0));
    assert_eq!(rows.local.as_ptr(), local);
    let top = |rows: &[Rect], i: usize| rows.get(i).map_or(f32::NAN, |r| r.top());
    let near = |a: f32, b: f32| (a - b).abs() < 0.05;
    assert!(near(top(&rows.placed, 3), top(&placed, 3) - 500.0));
    // A page that changes size moves the rows after it.
    let mut taller = pages.clone();
    taller[2].height += 612.0;
    rows.update(&taller, key, pos2(10.0, -480.0));
    assert!(near(top(&rows.placed, 1), top(&placed, 1) - 500.0));
    assert!(near(top(&rows.placed, 3), top(&placed, 3) - 500.0 + 150.0), "{} vs {}", top(&rows.placed, 3), top(&placed, 3));
}
