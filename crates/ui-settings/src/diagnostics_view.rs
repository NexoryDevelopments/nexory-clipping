//! The Logs page: recorded issues, the live capture state, and the redacted support bundle.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::Button;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _,
};
use nexory_core::Result;
use nexory_service::AppService;
use nexory_service::diagnostics::{self, Entry};
use nexory_ui_shared::format::format_relative_time;
use nexory_ui_shared::{NexoryService, t, t_with};

use crate::{child_id, is_compact, muted, page_column, shell_state};

/// How long copy and export confirmations stay up.
const COPIED_FOR: Duration = Duration::from_millis(1600);
const EXPORTED_FOR: Duration = Duration::from_secs(4);

/// Reads the recorded issues. Blocking; runs on a background thread.
pub type DiagnosticsLoader = Arc<dyn Fn() -> Result<Vec<Entry>> + Send + Sync>;

enum Entries {
    Loading,
    Loaded(Vec<Entry>),
    Failed,
}

/// The Logs page.
pub struct DiagnosticsView {
    service: Option<Arc<AppService>>,
    load: DiagnosticsLoader,
    entries: Entries,
    request: u64,
    /// The `diagnostics_revision` last loaded.
    revision: u64,
    copied: Option<bool>,
    exporting: bool,
    exported: Option<String>,
    reset: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl DiagnosticsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_loader(Arc::new(diagnostics::list), window, cx)
    }

    /// A page reading issues through `load` instead of the diagnostics file.
    pub fn with_loader(
        load: DiagnosticsLoader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = shell_state(cx);
        let subscriptions = vec![cx.observe_in(&state, window, |this, state, _, cx| {
            let revision = state.read(cx).diagnostics_revision;
            if revision != this.revision {
                this.revision = revision;
                this.reload(cx);
            }
        })];
        let mut view = Self {
            service: cx
                .try_global::<NexoryService>()
                .map(|service| service.0.clone()),
            load,
            entries: Entries::Loading,
            request: 0,
            revision: state.read(cx).diagnostics_revision,
            copied: None,
            exporting: false,
            exported: None,
            reset: None,
            _subscriptions: subscriptions,
        };
        view.reload(cx);
        view
    }

    /// Reads the issues again, keeping the current list until the new one arrives.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        let load = self.load.clone();
        let task = cx.background_spawn(async move { load() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.request == request {
                    this.entries = result.map_or(Entries::Failed, Entries::Loaded);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn entries(&self) -> &[Entry] {
        match &self.entries {
            Entries::Loaded(entries) => entries,
            _ => &[],
        }
    }

    /// Clears a confirmation after `after`.
    fn reset_after(&mut self, after: Duration, cx: &mut Context<Self>) {
        self.reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            let _ = this.update(cx, |this, cx| {
                this.copied = None;
                this.exported = None;
                cx.notify();
            });
        }));
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self
            .entries()
            .iter()
            .map(|entry| {
                let code = entry.code();
                let count = if entry.count() > 1 {
                    format!(" ×{}", entry.count())
                } else {
                    String::new()
                };
                format!(
                    "{} · {}{count}\n{}",
                    entry.time(),
                    t(cx, &format!("diagnostic_title_{code}")),
                    t(cx, &format!("diagnostic_{code}"))
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let copied = self
            .service
            .as_ref()
            .is_some_and(|service| service.copy_diagnostics(&text).is_ok());
        self.copied = Some(copied);
        if copied {
            self.reset_after(COPIED_FOR, cx);
        }
        cx.notify();
    }

    fn export(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.service.clone() else {
            self.exported = Some(t(cx, "diagnostics_export_failed"));
            cx.notify();
            return;
        };
        self.exporting = true;
        self.exported = None;
        cx.notify();
        let task = cx.background_spawn(async move { service.export_diagnostics_bundle() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.exporting = false;
                this.exported = Some(match result {
                    Ok(file) => {
                        this.reset_after(EXPORTED_FOR, cx);
                        t_with(cx, "diagnostics_exported", &[("file", &file)])
                    }
                    Err(_) => t(cx, "diagnostics_export_failed"),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn render_capture(&self, cx: &App) -> impl IntoElement {
        let state = shell_state(cx).read(cx);
        let theme = cx.theme();
        let message = state.capture.as_ref().map_or_else(
            || t(cx, "waiting_for_game"),
            |status| status.message.clone(),
        );
        let problem = state
            .capture
            .as_ref()
            .and_then(|status| status.last_problem.clone())
            .filter(|problem| *problem != message);
        h_flex()
            .id("capture-summary")
            .gap_3()
            .p_3()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .text_sm()
            .child(div().size_2().rounded_full().bg(if problem.is_some() {
                theme.warning
            } else {
                theme.success
            }))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().font_semibold().child(t(cx, "capture_status")))
                    .child(message)
                    .when_some(problem, |summary, problem| {
                        summary.child(muted(
                            t_with(cx, "capture_last_problem", &[("problem", &problem)]),
                            cx,
                        ))
                    }),
            )
    }

    fn render_entries(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let frame = || {
            v_flex()
                .w_full()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.group_box)
                .overflow_hidden()
        };
        match &self.entries {
            Entries::Loading => div()
                .id("diagnostics-loading")
                .role(Role::Status)
                .test_support()
                .child(muted(t(cx, "diagnostics_loading"), cx))
                .into_any_element(),
            Entries::Failed => h_flex()
                .id("diagnostics-failed")
                .role(Role::Status)
                .test_support()
                .gap_3()
                .text_sm()
                .child(t(cx, "diagnostics_load_failed"))
                .child(
                    Button::new("diagnostics-retry")
                        .small()
                        .outline()
                        .label(t(cx, "retry"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.entries = Entries::Loading;
                            this.reload(cx);
                            cx.notify();
                        })),
                )
                .into_any_element(),
            Entries::Loaded(entries) if entries.is_empty() => frame()
                .id("diagnostics-empty")
                .role(Role::Status)
                .test_support()
                .child(
                    h_flex()
                        .gap_2p5()
                        .p_4()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::CircleCheck))
                        .child(t(cx, "diagnostics_empty")),
                )
                .into_any_element(),
            Entries::Loaded(entries) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let just_now = t(cx, "just_now");
                frame()
                    .id("diagnostics-list")
                    .test_support()
                    .children(entries.iter().enumerate().map(|(position, entry)| {
                        let code = entry.code();
                        let when = format_relative_time(
                            Duration::from_secs(now.saturating_sub(entry.time())),
                            &just_now,
                        );
                        let count = entry.count();
                        // Issues are keyed by code and time; the list never reorders in place.
                        let key = format!("{code}-{}", entry.time());
                        h_flex()
                            .id(child_id("diagnostic", key))
                            .test_support()
                            .items_start()
                            .gap_3()
                            .px_3p5()
                            .py_3()
                            .when(position > 0, |row| {
                                row.border_t_1().border_color(theme.border)
                            })
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .text_sm()
                                    .child(
                                        div()
                                            .font_semibold()
                                            .child(t(cx, &format!("diagnostic_title_{code}"))),
                                    )
                                    .child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child(t(cx, &format!("diagnostic_{code}"))),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .items_end()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(when)
                                    .when(count > 1, |meta| {
                                        meta.child(
                                            div()
                                                .px_1p5()
                                                .rounded(theme.radius)
                                                .border_1()
                                                .border_color(theme.border)
                                                .child(format!("×{count}")),
                                        )
                                    }),
                            )
                    }))
                    .into_any_element()
            }
        }
    }
}

impl Render for DiagnosticsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = is_compact(window);
        let empty = self.entries().is_empty();
        let copied = self.copied == Some(true);
        let feedback = self
            .exported
            .clone()
            .or_else(|| (self.copied == Some(false)).then(|| t(cx, "diagnostics_copy_failed")));
        div()
            .id("diagnostics")
            .size_full()
            .overflow_y_scroll()
            .child(
                page_column(compact)
                    .py_6()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_2xl()
                                    .font_semibold()
                                    .child(t(cx, "diagnostics")),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        Button::new("export-diagnostics")
                                            .small()
                                            .outline()
                                            .label(t(cx, "export_diagnostics_bundle"))
                                            .tooltip(t(cx, "diagnostics_export_hint"))
                                            .loading(self.exporting)
                                            .disabled(self.exporting)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.export(cx)),
                                            ),
                                    )
                                    .child(
                                        Button::new("copy-diagnostics")
                                            .small()
                                            .outline()
                                            .icon(if copied {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .label(t(cx, "copy_diagnostics"))
                                            .disabled(empty)
                                            .on_click(cx.listener(|this, _, _, cx| this.copy(cx))),
                                    ),
                            ),
                    )
                    .when_some(feedback, |page, message| {
                        page.child(
                            div()
                                .id("diagnostics-feedback")
                                .role(Role::Status)
                                .test_support()
                                .aria_label(message.clone())
                                .child(muted(message, cx)),
                        )
                    })
                    .child(self.render_capture(cx))
                    .child(self.render_entries(cx)),
            )
    }
}
