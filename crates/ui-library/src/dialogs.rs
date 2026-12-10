//! Library dialogs: edit details, delete, and upload review and result.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, WindowExt as _, v_flex};
use gpui_kit::{
    App, AppContext as _, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use nexory_core::FileRevision;
use nexory_ui_shared::{t, t_with, toast};

use crate::service;

/// `delete_files` accepts at most this many files per call.
const DELETE_BATCH: usize = 128;
const MAX_DETAIL_CHARS: usize = 120;

/// Receives the files that could not be deleted.
type OnDeleted = dyn Fn(Vec<String>, &mut Window, &mut App);

/// A local file the delete dialog removes.
#[derive(Clone)]
pub(crate) struct DeleteItem {
    pub file: String,
    pub title: String,
    pub size: u64,
    pub revision: String,
    pub generation: u64,
    /// Uploaded clips stay in the library as cloud-only cards.
    pub uploaded: bool,
}

/// A titled file list for review dialogs.
fn file_list(items: impl IntoIterator<Item = (String, String)>, cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .id("review-files")
        .max_h(px(220.))
        .overflow_y_scroll()
        .gap_1()
        .children(items.into_iter().map(|(title, detail)| {
            v_flex()
                .min_w_0()
                .child(div().truncate().child(title))
                .child(div().truncate().text_xs().text_color(muted).child(detail))
        }))
}

/// Asks before deleting `items`, deletes them in the background, then reports the files that
/// could not be deleted to `on_done`.
pub(crate) fn open_delete_dialog(
    items: Vec<DeleteItem>,
    on_done: impl Fn(Vec<String>, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    if items.is_empty() {
        return;
    }
    let items: Rc<[DeleteItem]> = items.into();
    let on_done = Rc::new(on_done);
    let all_uploaded = items.iter().all(|item| item.uploaded);
    let title = if all_uploaded {
        t(cx, "remove_local_copy")
    } else if let [item] = &*items {
        t_with(cx, "delete_item", &[("title", &item.title)])
    } else {
        t_with(cx, "delete_many", &[("count", &items.len().to_string())])
    };
    let description = if items.iter().any(|item| item.uploaded) {
        t(cx, "remove_local_copy_help")
    } else if items.len() == 1 {
        t(cx, "this_permanently_removes_the_file_from_disk")
    } else {
        t(cx, "delete_many_warning")
    };
    let confirm = t(
        cx,
        if all_uploaded {
            "remove_local_copy"
        } else {
            "delete_permanently"
        },
    );
    let rows: Vec<_> = items
        .iter()
        .map(|item| {
            let detail = if item.uploaded {
                t(cx, "remove_local_copy")
            } else {
                item.file.clone()
            };
            (item.title.clone(), detail)
        })
        .collect();
    window.open_alert_dialog(cx, move |alert, _, cx| {
        let items = items.clone();
        let on_done = on_done.clone();
        alert
            .title(title.clone())
            .description(description.clone())
            .child(file_list(rows.clone(), cx))
            .confirm()
            .ok_text(confirm.clone())
            .ok_variant(ButtonVariant::Danger)
            .cancel_text(t(cx, "cancel"))
            .on_ok(move |_, window, cx| {
                delete(items.clone(), on_done.clone(), window, cx);
                true
            })
    });
}

fn delete(items: Rc<[DeleteItem]>, on_done: Rc<OnDeleted>, window: &mut Window, cx: &mut App) {
    let service = service(cx);
    let batches: Vec<(Vec<FileRevision>, u64)> = items
        .chunks(DELETE_BATCH)
        .map(|batch| {
            let files = batch
                .iter()
                .map(|item| FileRevision {
                    file: item.file.clone(),
                    size: item.size,
                    revision: item.revision.clone(),
                })
                .collect();
            (files, batch[0].generation)
        })
        .collect();
    let task = cx.background_spawn(async move {
        let mut failed = Vec::new();
        for (files, generation) in batches {
            match service.delete_files(&files, generation) {
                Ok(rejected) => failed.extend(rejected),
                Err(error) => return Err((error.to_string(), failed)),
            }
        }
        Ok(failed)
    });
    window
        .spawn(cx, async move |cx| {
            let result = task.await;
            let _ = cx.update(|window, cx| {
                let failed = match result {
                    Ok(failed) => {
                        if !failed.is_empty() {
                            let count = failed.len().to_string();
                            window.push_notification(
                                toast(t_with(cx, "delete_failed", &[("count", &count)])),
                                cx,
                            );
                        }
                        failed
                    }
                    Err((error, failed)) => {
                        window.push_notification(toast(error), cx);
                        failed
                    }
                };
                on_done(failed, window, cx);
            });
        })
        .detach();
}

/// Edits a card's title and game tag, then calls `on_saved`.
pub(crate) fn open_edit_dialog(
    file: String,
    title: String,
    game: String,
    on_saved: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let limit = |value: &str, _: &mut App| value.chars().count() <= MAX_DETAIL_CHARS;
    let (untitled, optional) = (t(cx, "untitled"), t(cx, "optional"));
    let title_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(untitled)
            .default_value(title)
            .validate(limit)
    });
    let game_input = cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(optional)
            .default_value(game)
            .validate(limit)
    });
    let on_saved = Rc::new(on_saved);
    let file: SharedString = file.into();
    window.open_dialog(cx, move |dialog, _, cx| {
        let label = |key: &str| div().text_sm().font_medium().child(t(cx, key));
        let (title_input, game_input, file, on_saved) = (
            title_input.clone(),
            game_input.clone(),
            file.clone(),
            on_saved.clone(),
        );
        dialog
            .title(t(cx, "edit_details"))
            .w(px(420.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(label("title"))
                            .child(Input::new(&title_input)),
                    )
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(label("game_tag"))
                            .child(Input::new(&game_input)),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .child(
                        DialogClose::new().child(Button::new("edit-cancel").label(t(cx, "cancel"))),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("edit-save").primary().label(t(cx, "save"))),
                    ),
            )
            .on_ok(move |_, window, cx| {
                let title = title_input.read(cx).value().to_string();
                let game = game_input.read(cx).value().to_string();
                let service = service(cx);
                let file = file.to_string();
                let task = cx.background_spawn(async move { service.edit(&file, title, game) });
                let on_saved = on_saved.clone();
                window
                    .spawn(cx, async move |cx| {
                        let result = task.await;
                        let _ = cx.update(|window, cx| match result {
                            Ok(()) => on_saved(window, cx),
                            Err(error) => window.push_notification(toast(error.to_string()), cx),
                        });
                    })
                    .detach();
                true
            })
    });
}

/// Lists the clips about to be uploaded; `on_upload` starts the upload.
pub(crate) fn open_upload_review(
    items: Vec<(String, String)>,
    on_upload: impl Fn(&mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let on_upload = Rc::new(on_upload);
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_upload = on_upload.clone();
        dialog
            .title(t(cx, "review_upload"))
            .w(px(460.))
            .child(file_list(items.clone(), cx))
            .footer(
                DialogFooter::new()
                    .gap_2()
                    .child(
                        DialogClose::new()
                            .child(Button::new("upload-cancel").label(t(cx, "cancel"))),
                    )
                    .child(
                        DialogAction::new()
                            .child(Button::new("upload-start").primary().label(t(cx, "upload"))),
                    ),
            )
            .on_ok(move |_, window, cx| {
                on_upload(window, cx);
                true
            })
    });
}

/// Shows an upload warning, with the returned link when there is one.
pub(crate) fn open_upload_result(
    url: Option<String>,
    warning: String,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        let copy = url.clone().map(|url| {
            Button::new("upload-copy-link")
                .primary()
                .label(t(cx, "upload_copy_link"))
                .on_click(move |_, window, cx| {
                    let message = match service(cx).copy_returned_link(&url) {
                        Ok(()) => t(cx, "upload_link_copied"),
                        Err(error) => error.to_string(),
                    };
                    window.push_notification(toast(message), cx);
                })
        });
        dialog
            .title(t(cx, "upload_result"))
            .w(px(460.))
            .child(
                v_flex().gap_2().child(warning.clone()).children(
                    url.clone()
                        .map(|url| div().text_sm().text_color(muted).truncate().child(url)),
                ),
            )
            .footer(
                DialogFooter::new().gap_2().children(copy).child(
                    DialogClose::new().child(Button::new("upload-done").label(t(cx, "done"))),
                ),
            )
    });
}
