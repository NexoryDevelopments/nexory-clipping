//! UI integration tests: the shell's page routing and the Logs page in a headless window.

use std::sync::{Arc, Mutex};

use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AppContext as _, Bounds, ElementId, Entity, TestAppContext, WindowBounds, WindowOptions, px,
    size,
};
use nexory_service::AppEvent;
use nexory_service::diagnostics::Entry;
use nexory_ui_settings::DiagnosticsView;
use nexory_ui_shared::i18n::Language;
use nexory_ui_shared::{AppShellState, Route, ShellState, apply_graphite_theme};

fn player(file: &str) -> Route {
    Route::Player {
        file: file.into(),
        open_trim: false,
    }
}

#[gpui_kit::test]
fn routes_return_to_the_library_tab_they_left(cx: &mut TestAppContext) {
    let state: Entity<AppShellState> = cx.new(|_| AppShellState::default());
    state.update(cx, |state, _| {
        assert_eq!(state.route, Route::Clips);
        assert_eq!(state.back_route(), None);

        state.navigate(player("Game/clip.mp4"));
        assert_eq!(state.back_route(), Some(Route::Clips));
        state.navigate(state.back_route().unwrap());
        assert_eq!(state.route, Route::Clips);

        state.navigate(Route::Screenshots);
        state.navigate(player("Game/shot.webp"));
        assert_eq!(state.back_route(), Some(Route::Screenshots));

        // Settings and Logs are top-level pages: Esc does not leave them, and visiting them
        // keeps the remembered library tab.
        state.navigate(Route::Settings {
            focus_storage: false,
        });
        assert_eq!(state.back_route(), None);
        state.navigate(Route::Diagnostics);
        assert_eq!(state.back_route(), None);
        assert_eq!(state.library_tab, Route::Screenshots);

        // A blocked save opens storage cleanup, which steps back to Clips.
        state.apply(&AppEvent::StorageBlocked(1_000));
        assert_eq!(
            state.route,
            Route::Storage {
                blocked_bytes: Some(1_000)
            }
        );
        assert_eq!(state.back_route(), Some(Route::Clips));
    });
}

fn entries(json: serde_json::Value) -> Vec<Entry> {
    serde_json::from_value(json).expect("valid diagnostics entries")
}

fn row_id(key: &str) -> ElementId {
    ElementId::NamedChild(
        Arc::new(ElementId::Name("diagnostic".into())),
        key.to_owned().into(),
    )
}

#[gpui_kit::test]
fn the_logs_page_loads_retries_and_follows_diagnostics_changes(cx: &mut TestAppContext) {
    // What the next load returns; `None` fails it.
    let next: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let state = cx.update(|cx| {
        gpui_kit::init(cx);
        apply_graphite_theme(cx);
        cx.set_global(Language::default());
        let state = cx.new(|_| AppShellState::default());
        cx.set_global(ShellState(state.clone()));
        state
    });
    let loader = {
        let next = next.clone();
        Arc::new(move || match next.lock().unwrap().clone() {
            Some(json) => Ok(entries(json)),
            None => Err("unreadable".into()),
        })
    };
    let (window, _view) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(900.), px(640.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| DiagnosticsView::with_loader(loader, window, cx)),
        )
        .expect("open test window")
    });
    cx.run_until_parked();

    // A failed load offers Retry; nothing can be copied yet.
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("diagnostics-failed").visible());
        assert_eq!(window.find("copy-diagnostics").disabled(), Some(true));
    })
    .unwrap();

    *next.lock().unwrap() = Some(serde_json::json!([
        { "time": 1_700_000_100, "issue": "capture", "count": 3 },
        { "time": 1_700_000_000, "issue": "hotkeys" },
    ]));
    cx.update_window(window, |_, window, cx| {
        window.click("diagnostics-retry", cx)
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("diagnostics-failed").is_none());
        let capture = window.find(row_id("capture-1700000100"));
        let hotkeys = window.find(row_id("hotkeys-1700000000"));
        assert!(capture.visible() && hotkeys.visible());
        assert!(capture.bounds().bottom() <= hotkeys.bounds().top());
        assert_ne!(window.find("copy-diagnostics").disabled(), Some(true));

        // Without the service the bundle cannot be written; the page says so.
        window.click("export-diagnostics", cx);
        assert_eq!(
            window.find("diagnostics-feedback").label(),
            Some("Could not export the bundle.")
        );
    })
    .unwrap();

    // The service clears the log: the page reloads on the revision bump alone.
    *next.lock().unwrap() = Some(serde_json::json!([]));
    state.update(cx, |state, cx| {
        state.apply(&AppEvent::DiagnosticsChanged);
        cx.notify();
    });
    cx.run_until_parked();

    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("diagnostics-empty").visible());
        assert!(window.try_find("diagnostics-list").is_none());
        assert_eq!(window.find("copy-diagnostics").disabled(), Some(true));
        // The export stays available with no issues recorded.
        assert_ne!(window.find("export-diagnostics").disabled(), Some(true));
    })
    .unwrap();
}
