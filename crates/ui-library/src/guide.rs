//! The replay guide: a step-by-step walkthrough of the library and settings pages.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, WindowExt as _, v_flex};
use gpui_kit::{
    AnyElement, App, AppContext as _, IntoElement, ParentElement as _, Styled as _, Window, div, px,
};
use nexory_service::LaunchCheck;
use nexory_ui_shared::{Route, t, t_with};

use crate::{service, shell_state};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Clips,
    Screenshots,
    Settings,
}

/// `(page shown behind the guide, title key)` per step.
const STEPS: [(Page, &str); 10] = [
    (Page::Clips, "clips"),
    (Page::Screenshots, "screenshots_and_snips"),
    (Page::Settings, "settings"),
    (Page::Settings, "capture"),
    (Page::Settings, "replay"),
    (Page::Settings, "files"),
    (Page::Settings, "shortcuts"),
    (Page::Settings, "settings_audio"),
    (Page::Settings, "upload_settings"),
    (Page::Clips, "keep_nexory_handy"),
];

/// `(setting, check, description)` toggles on the last step.
const LAUNCH_CHECKS: [(&str, LaunchCheck, &str); 2] = [
    (
        "check_for_updates",
        LaunchCheck::CheckForUpdates,
        "update_check_description",
    ),
    (
        "refresh_discord_catalog",
        LaunchCheck::RefreshDiscordCatalog,
        "refresh_discord_catalog_description",
    ),
];

fn show_page(page: Page, cx: &mut App) {
    let route = match page {
        Page::Clips => Route::Clips,
        Page::Screenshots => Route::Screenshots,
        Page::Settings => Route::Settings {
            focus_storage: false,
        },
    };
    shell_state(cx).update(cx, |state, cx| {
        if state.route != route {
            state.route = route;
            cx.notify();
        }
    });
}

/// The paragraphs of step `step`, with the user's shortcuts filled in.
fn body(step: usize, hotkeys: &[String; 4], cx: &App) -> Vec<String> {
    let shortcut = |ix: usize, fallback: &str| {
        Some(hotkeys[ix].clone())
            .filter(|key| !key.is_empty())
            .unwrap_or_else(|| t(cx, fallback))
    };
    let joined = |parts: &[&str]| {
        parts
            .iter()
            .map(|key| t(cx, key))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match step {
        0 => vec![
            t(cx, "play_trim_or_copy_your_saved_replays_and"),
            t(cx, "guide_clip_filters"),
            t_with(
                cx,
                "guide_replay_shortcut",
                &[("shortcut", &shortcut(0, "your_replay_shortcut"))],
            ),
        ],
        1 => vec![
            t(cx, "find_and_copy_your_screenshots_and_snips_here"),
            t(cx, "guide_picture_filters"),
            t_with(
                cx,
                "guide_screenshot_shortcuts",
                &[
                    ("screenshot", &shortcut(1, "your_screenshot_shortcut")),
                    ("snip", &shortcut(2, "your_snip_shortcut")),
                ],
            ),
        ],
        2 => vec![
            t(cx, "choose_what_nexory_captures_how_much_replay_it"),
            format!(
                "{} ? {} {} {}",
                t(cx, "hover_over_a"),
                t(cx, "for_help_with_a_setting_select"),
                t(cx, "save_settings"),
                t(cx, "to_apply_your_changes")
            ),
        ],
        3 => vec![t(cx, "guide_capture_preset")],
        4 => vec![
            joined(&[
                "clip_length",
                "controls_how_much_footage_you_save",
                "buffer_length",
                "controls_how_much_footage_nexory_keeps_available",
            ]),
            t(cx, "the_buffer_follows_clip_length_by_default_unlock"),
        ],
        5 => vec![
            t(
                cx,
                "choose_your_output_folder_screenshot_format_and_whether",
            ),
            joined(&[
                "when_changing_folders_select",
                "move_all_saved_media",
                "to_bring_your_library_with_you",
            ]),
        ],
        6 => vec![
            t(cx, "click_a_shortcut_and_press_the_keys_you"),
            t(cx, "guide_feature_toggles"),
            t_with(
                cx,
                "guide_record_shortcut",
                &[("shortcut", &shortcut(3, "your_recording_shortcut"))],
            ),
        ],
        7 => vec![t(cx, "guide_audio_controls")],
        8 => vec![t(cx, "guide_cloud_uploads")],
        _ => vec![t(cx, "nexory_stays_in_the_system_tray_when_you")],
    }
}

/// The launch-check toggles on the last step.
fn launch_checks(
    saving: Rc<Cell<bool>>,
    error: Rc<RefCell<Option<String>>>,
    cx: &App,
) -> AnyElement {
    let config = service(cx).settings();
    let muted = cx.theme().muted_foreground;
    v_flex()
        .gap_3()
        .children(LAUNCH_CHECKS.map(|(setting, check, description)| {
            let checked = match check {
                LaunchCheck::CheckForUpdates => config.check_for_updates,
                LaunchCheck::RefreshDiscordCatalog => config.refresh_discord_catalog,
            };
            let (saving, error) = (saving.clone(), error.clone());
            v_flex()
                .gap_0p5()
                .child(
                    Checkbox::new(setting)
                        .label(t(cx, setting))
                        .checked(checked)
                        .disabled(saving.get())
                        .on_click(move |checked, window, cx| {
                            let enabled = *checked;
                            let service = service(cx);
                            saving.set(true);
                            error.replace(None);
                            let task = cx.background_spawn(async move {
                                service.set_launch_check(check, enabled)
                            });
                            let (saving, error) = (saving.clone(), error.clone());
                            window
                                .spawn(cx, async move |cx| {
                                    let result = task.await;
                                    saving.set(false);
                                    error.replace(result.err().map(|error| error.to_string()));
                                    let _ = cx.update(|window, _| window.refresh());
                                })
                                .detach();
                            window.refresh();
                        }),
                )
                .child(
                    div()
                        .pl_6()
                        .text_xs()
                        .text_color(muted)
                        .child(t(cx, description)),
                )
        }))
        .children(
            error
                .borrow()
                .clone()
                .map(|error| div().text_sm().text_color(cx.theme().danger).child(error)),
        )
        .into_any_element()
}

/// Opens the replay guide on its first step, showing the clips page behind it.
pub fn open_guide_dialog(window: &mut Window, cx: &mut App) {
    let step = Rc::new(Cell::new(0));
    let saving = Rc::new(Cell::new(false));
    let error = Rc::new(RefCell::new(None));
    let hotkeys = service(cx).settings().hotkeys;
    show_page(STEPS[0].0, cx);
    window.open_dialog(cx, move |dialog, _, cx| {
        let current = step.get();
        let last = current == STEPS.len() - 1;
        let go = |target: usize| {
            let step = step.clone();
            move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                step.set(target);
                show_page(STEPS[target].0, cx);
                window.refresh();
            }
        };
        let paragraphs = body(current, &hotkeys, cx);
        let counter = format!("{} {} / {}", t(cx, "app_guide"), current + 1, STEPS.len());
        dialog
            .w(px(440.))
            .title(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(counter),
                    )
                    .child(t(cx, STEPS[current].1)),
            )
            .child(
                v_flex()
                    .h(px(224.))
                    .gap_2()
                    .text_sm()
                    .children(paragraphs)
                    .children(last.then(|| launch_checks(saving.clone(), error.clone(), cx))),
            )
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .children((current > 0).then(|| {
                        Button::new("guide-back")
                            .label(t(cx, "back"))
                            .on_click(go(current - 1))
                    }))
                    .child(if last {
                        Button::new("guide-done")
                            .primary()
                            .min_w(px(72.))
                            .label(t(cx, "done"))
                            .on_click(|_, window, cx| window.close_dialog(cx))
                            .into_any_element()
                    } else {
                        Button::new("guide-next")
                            .primary()
                            .min_w(px(72.))
                            .label(t(cx, "next"))
                            .on_click(go(current + 1))
                            .into_any_element()
                    }),
            )
    });
}
