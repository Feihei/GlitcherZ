//! F-062: the `egui::EmbeddedView` contract the plugin-editor host rides on
//! (`spec/embedded-view.md` §7).
//!
//! Two properties matter to `plugin_window.rs`, and both are egui-side, so
//! they are pinned here rather than behind a real plugin:
//!
//! - a placed view shows up in `PlatformOutput::embedded_views` with the rect
//!   it was laid out at, already clipped by its `Ui`'s clip rect — the host
//!   moves the native container to `visible` and nowhere else;
//! - a view that is not placed this pass (collapsed header, tab away, scrolled
//!   out) is missing from the list — absence is the hide signal, the host does
//!   not need its own visibility rules.

use eframe::egui;

const SCREEN: egui::Vec2 = egui::vec2(600.0, 400.0);

fn raw_input(t: f64) -> egui::RawInput {
    let mut viewports = egui::ViewportIdMap::default();
    viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        },
    );
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
        viewports,
        time: Some(t),
        ..Default::default()
    }
}

fn views(id: egui::Id, out: &egui::FullOutput) -> Vec<egui::EmbeddedViewOutput> {
    out.platform_output
        .embedded_views
        .iter()
        .filter(|view| view.id == id)
        .cloned()
        .collect()
}

#[test]
fn a_placed_view_reports_its_layout_rect() {
    let id = egui::Id::unique(("test_embedded_view", 1));
    let ctx = egui::Context::default();
    let mut placed = None;

    let mut out = ctx.run_ui(raw_input(0.0), |root| {
        egui::CentralPanel::default().show(root, |ui| {
            let resp = ui.add(
                egui::EmbeddedView::new(id)
                    .above()
                    .size(egui::vec2(120.0, 80.0)),
            );
            placed = Some(resp.rect);
        });
    });
    out.textures_delta.clear();

    let placed = placed.expect("the view must be laid out");
    let reported = views(id, &out);
    assert_eq!(reported.len(), 1, "the placed view must be reported once");
    let view = &reported[0];
    assert_eq!(view.side, egui::EmbeddedViewPlacement::Above);
    assert!(
        (view.visible.min - placed.min).length() <= 1.0
            && (view.visible.size() - egui::vec2(120.0, 80.0)).length() <= 1.0,
        "unclipped view should report its layout rect, got {:?} for {placed:?}",
        view.visible
    );
}

#[test]
fn a_clipped_view_reports_only_the_visible_part() {
    let id = egui::Id::unique(("test_embedded_view", 2));
    let ctx = egui::Context::default();

    let mut out = ctx.run_ui(raw_input(0.0), |root| {
        egui::CentralPanel::default().show(root, |ui| {
            // A 200 pt tall view under a 40 pt clip: the native container must
            // shrink to the visible strip instead of spilling over the UI.
            let top_left = ui.min_rect().min;
            ui.set_clip_rect(egui::Rect::from_min_size(top_left, egui::vec2(300.0, 40.0)));
            ui.add(
                egui::EmbeddedView::new(id)
                    .above()
                    .size(egui::vec2(200.0, 200.0)),
            );
        });
    });
    out.textures_delta.clear();

    let reported = views(id, &out);
    assert_eq!(reported.len(), 1);
    let visible = reported[0].visible;
    assert!(
        (visible.height() - 40.0).abs() <= 1.0,
        "visible height should be clipped to ~40 pt, got {}",
        visible.height()
    );
    assert!(
        (visible.width() - 200.0).abs() <= 1.0,
        "width is inside the clip, should stay 200 pt, got {}",
        visible.width()
    );
}

#[test]
fn reports_arrive_after_the_pass_not_mid_pass() {
    // `embedded_views` is filled in `end_pass`, so `Context::output` read from
    // inside `ui()` sees the in-progress (empty) output — the reason the host
    // applies geometry in `App::output_hook` instead.
    let id = egui::Id::unique(("test_embedded_view", 4));
    let ctx = egui::Context::default();
    let mut mid_pass = None;

    let mut out = ctx.run_ui(raw_input(0.0), |root| {
        egui::CentralPanel::default().show(root, |ui| {
            ui.add(
                egui::EmbeddedView::new(id)
                    .above()
                    .size(egui::vec2(120.0, 80.0)),
            );
        });
        mid_pass = Some(ctx.output(|out| out.embedded_views.len()));
    });
    out.textures_delta.clear();

    assert_eq!(mid_pass, Some(0), "mid-pass output is still accumulating");
    assert_eq!(
        views(id, &out).len(),
        1,
        "the finished pass reports the view — this is what `output_hook` reads"
    );
}

#[test]
fn a_view_that_is_not_placed_disappears_from_the_list() {
    let id = egui::Id::unique(("test_embedded_view", 3));
    let ctx = egui::Context::default();
    let mut open = true;

    let mut first = ctx.run_ui(raw_input(0.0), |root| {
        egui::CentralPanel::default().show(root, |ui| {
            if open {
                ui.add(
                    egui::EmbeddedView::new(id)
                        .above()
                        .size(egui::vec2(120.0, 80.0)),
                );
            }
        });
    });
    first.textures_delta.clear();
    assert_eq!(views(id, &first).len(), 1, "open: the view is reported");

    open = false;
    let mut second = ctx.run_ui(raw_input(0.1), |root| {
        egui::CentralPanel::default().show(root, |ui| {
            if open {
                ui.add(
                    egui::EmbeddedView::new(id)
                        .above()
                        .size(egui::vec2(120.0, 80.0)),
                );
            }
        });
    });
    second.textures_delta.clear();
    assert!(
        views(id, &second).is_empty(),
        "closed: the view must be absent, which is how the host learns to hide"
    );
}
