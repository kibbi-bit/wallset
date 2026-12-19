use super::{AppWindow, WallpaperKind};
use i_slint_backend_testing::{ElementHandle, init_no_event_loop};
use slint::{ComponentHandle, LogicalSize};

const MODES: [WallpaperKind; 4] = [
    WallpaperKind::Current,
    WallpaperKind::Picture,
    WallpaperKind::Color,
    WallpaperKind::Slideshow,
];

fn open() -> AppWindow {
    init_no_event_loop();
    let app = AppWindow::new().unwrap();
    app.show().unwrap();
    // Deliver the preferred size as a resize event on the headless backend.
    app.window().set_size(app.window().size());
    app
}

fn element(app: &AppWindow, id: &str) -> ElementHandle {
    ElementHandle::find_by_element_id(app, id)
        .next()
        .unwrap_or_else(|| panic!("missing {id}"))
}

#[test]
fn footer_fits_at_opening_size() {
    let app = open();
    for mode in MODES {
        app.set_draft_kind(mode);
        let footer = element(&app, "AppWindow::footer");
        let bottom = footer.absolute_position().y + footer.size().height;
        assert!(
            bottom > 0. && bottom <= app.window().size().height as f32,
            "{mode:?}: footer ends at {bottom}"
        );
    }
}

#[test]
fn opening_height_respects_the_available_work_area() {
    init_no_event_loop();
    let app = AppWindow::new().unwrap();
    app.set_available_height(600.);
    app.set_draft_kind(WallpaperKind::Slideshow);
    app.show().unwrap();
    let size = app.window().size();
    assert_eq!(size.height, 600);
    app.window().set_size(size);
    slint::platform::update_timers_and_animations();
    let footer = element(&app, "AppWindow::footer");
    assert!(footer.absolute_position().y + footer.size().height <= 600.);
}

#[test]
fn short_windows_keep_controls_and_footer_in_view() {
    let app = open();
    let regular_top = element(&app, "AppWindow::footer").absolute_position().y;
    for height in [480., 540., 600., 640., 683., 684., 720.] {
        app.window().set_size(LogicalSize::new(720., height));
        slint::platform::update_timers_and_animations();
        for mode in MODES {
            app.set_draft_kind(mode);
            let footer = element(&app, "AppWindow::footer");
            let top = footer.absolute_position().y;
            assert!(
                top + footer.size().height <= height,
                "{mode:?} footer at {height}"
            );
            for kind in ["Button", "LineEdit", "ComboBox"] {
                for control in ElementHandle::find_by_element_type_name(&app, kind) {
                    let y = control.absolute_position().y;
                    assert!(
                        y >= 0. && y + control.size().height <= top,
                        "{mode:?} {kind} at {height}"
                    );
                }
            }
        }
    }
    assert_eq!(
        element(&app, "AppWindow::footer").absolute_position().y,
        regular_top
    );
}

#[test]
fn settings_fill_available_width_in_every_mode() {
    let app = open();
    let panel_width = || element(&app, "AppWindow::settings").size().width;
    let initial = panel_width();
    let size = app.window().size().to_logical(1.);
    for extra in [0., 300.] {
        app.window()
            .set_size(LogicalSize::new(size.width + extra, size.height));
        for mode in MODES {
            app.set_draft_kind(mode);
            assert_eq!(panel_width(), initial + extra, "{mode:?}");
        }
    }
}

fn check_resize(kinds: &[&str], extra: LogicalSize, dimension: fn(LogicalSize) -> f32) {
    let app = open();
    let size = app.window().size().to_logical(1.);
    for mode in MODES {
        app.set_draft_kind(mode);
        for &kind in kinds {
            if kind == "LineEdit" && mode == WallpaperKind::Current {
                continue;
            }
            let sizes = || {
                ElementHandle::find_by_element_type_name(&app, kind)
                    .map(|control| dimension(control.size()))
                    .collect::<Vec<_>>()
            };
            app.window().set_size(size);
            let normal = sizes();
            assert!(!normal.is_empty(), "{mode:?} missing {kind}");
            app.window().set_size(LogicalSize::new(
                size.width + extra.width,
                size.height + extra.height,
            ));
            assert_eq!(normal, sizes(), "{mode:?} {kind}");
        }
    }
}

#[test]
fn buttons_keep_their_width() {
    check_resize(&["Button"], LogicalSize::new(340., 0.), |s| s.width);
}

#[test]
fn controls_keep_their_height() {
    check_resize(
        &["LineEdit", "ComboBox", "Button"],
        LogicalSize::new(0., 240.),
        |s| s.height,
    );
}
