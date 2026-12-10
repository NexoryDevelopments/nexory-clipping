//! Cloud uploads: the provider, its fields and the upload settings file. Saved secrets never
//! reach this view; their fields show a masked placeholder and accept a replacement or a clear.

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div, prelude::FluentBuilder as _, px,
};
use nexory_service::AppService;
use nexory_service::diagnostics::Issue;
use nexory_ui_shared::{t, t_with};
use serde_json::{Map, Value, json};

use crate::{card, child_id, label, muted, row, select_slot, service};

type Options = Vec<SharedString>;
/// Called once a save finishes, with whether it succeeded.
pub(crate) type SaveDone = Box<dyn FnOnce(bool, &mut Window, &mut App)>;

const BUNDLED: [&str; 5] = ["fivemanage", "r2", "s3", "http", "qbox-cdn"];
const SECRETS: [&str; 5] = [
    "token",
    "access_key",
    "secret_key",
    "session_token",
    "authorization",
];
const OPTIONAL_SECRETS: [&str; 2] = ["authorization", "session_token"];
const FIXED_S3_FIELDS: [&str; 5] = [
    "bucket",
    "access_key",
    "secret_key",
    "public_base",
    "session_token",
];

/// The fields a built-in provider asks for.
fn provider_fields(provider: &str) -> &'static [&'static str] {
    match provider {
        "fivemanage" => &["token"],
        "r2" => &[
            "account_id",
            "bucket",
            "access_key",
            "secret_key",
            "public_base",
        ],
        "s3" => &[
            "endpoint",
            "bucket",
            "region",
            "access_key",
            "secret_key",
            "session_token",
            "public_base",
        ],
        "http" => &["endpoint", "authorization", "field", "response_path"],
        _ => &[],
    }
}

/// The `provider` or `template:<id>` choice a stored upload config stands for.
pub(crate) fn provider_id(config: &Value) -> String {
    let provider = config["provider"].as_str().unwrap_or("disabled");
    if provider == "template" {
        format!(
            "template:{}",
            config["template"].as_str().unwrap_or_default()
        )
    } else {
        provider.to_owned()
    }
}

/// A fresh config for a built-in provider, with the original page's defaults.
pub(crate) fn blank_config(provider: &str) -> Value {
    let mut config = Map::new();
    config.insert("provider".into(), provider.into());
    for field in provider_fields(provider) {
        let default = match *field {
            "field" => "file",
            "response_path" => "data.url",
            "region" => "us-east-1",
            _ => "",
        };
        config.insert((*field).into(), default.into());
    }
    Value::Object(config)
}

#[derive(Clone, PartialEq)]
enum Status {
    Idle,
    Loading,
    Ready,
    Failed,
}

/// One input of the selected provider.
struct Field {
    key: String,
    label: String,
    help: Option<String>,
    masked: bool,
    input: Entity<InputState>,
}

pub(crate) struct UploadSection {
    service: Arc<AppService>,
    status: Status,
    busy: bool,
    message: Option<(String, bool)>,
    config: Value,
    saved_config: Value,
    saved_keys: Vec<String>,
    saved_provider: String,
    cleared: Vec<String>,
    templates: Vec<Value>,
    errors: Vec<String>,
    path: String,
    directory: String,
    provider: Entity<SelectState<Options>>,
    providers: Vec<String>,
    fields: Vec<Field>,
    field_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl UploadSection {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let provider = cx.new(|cx| SelectState::new(Options::new(), None, window, cx));
        let subscriptions = vec![cx.subscribe_in(
            &provider,
            window,
            |this, select, event: &SelectEvent<Options>, window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                let choice = select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| this.providers.get(index.row).cloned());
                if let Some(choice) = choice {
                    this.select(&choice, window, cx);
                }
            },
        )];
        Self {
            service: service(cx),
            status: Status::Idle,
            busy: false,
            message: None,
            config: blank_config("disabled"),
            saved_config: blank_config("disabled"),
            saved_keys: Vec::new(),
            saved_provider: "disabled".into(),
            cleared: Vec::new(),
            templates: Vec::new(),
            errors: Vec::new(),
            path: String::new(),
            directory: String::new(),
            provider,
            providers: Vec::new(),
            fields: Vec::new(),
            field_subscriptions: Vec::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.status == Status::Ready
            && (!self.cleared.is_empty() || self.config != self.saved_config)
    }

    /// Loads the settings file the first time the section opens.
    pub(crate) fn ensure_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status == Status::Idle {
            self.load(window, cx);
        }
    }

    /// Drops unsaved edits.
    pub(crate) fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status == Status::Ready {
            self.cleared.clear();
            self.config = self.saved_config.clone();
            self.rebuild(window, cx);
        }
    }

    fn template(&self) -> Option<&Value> {
        let id = provider_id(&self.config);
        let id = id.strip_prefix("template:")?;
        self.templates
            .iter()
            .find(|template| template["id"] == id && id != "qbox-cdn")
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status = Status::Loading;
        self.message = None;
        self.request(None, window, cx, |_, _| {});
    }

    /// Runs a load (`save: None`) or a save, then applies the returned settings view.
    fn request(
        &mut self,
        save: Option<(Value, Vec<String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(bool, &mut Context<Self>) + 'static,
    ) {
        self.busy = true;
        cx.notify();
        let service = self.service.clone();
        let task = cx.background_spawn(async move {
            let view = match save {
                Some((config, clear)) => service.logged(Issue::Upload, || {
                    service.save_upload_settings(config, &clear)
                }),
                None => service.upload_settings(),
            };
            view.and_then(|view| {
                let config = view.config_json()?;
                Ok((config, view))
            })
            .map_err(|error| error.to_string())
        });
        let saving = self.status == Status::Ready;
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                let ok = match result {
                    Ok((config, view)) => {
                        this.apply(config, view, window, cx);
                        if saving {
                            this.message = Some((t(cx, "upload_settings_saved"), false));
                        }
                        true
                    }
                    Err(error) => {
                        if !saving {
                            this.status = Status::Failed;
                        }
                        this.message = Some((error, true));
                        false
                    }
                };
                done(ok, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply(
        &mut self,
        config: Value,
        view: nexory_service::upload::UploadSettingsView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cleared.clear();
        self.config = config;
        self.saved_config = self.config.clone();
        self.saved_keys = view.saved;
        self.saved_provider = provider_id(&self.config);
        self.errors = view.errors;
        self.templates = view.templates.as_array().cloned().unwrap_or_default();
        self.path = view.path.to_string_lossy().into_owned();
        self.directory = view.directory.to_string_lossy().into_owned();
        self.status = Status::Ready;
        self.rebuild(window, cx);
    }

    /// Rebuilds the provider list and the field inputs from the current config.
    fn rebuild(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = provider_id(&self.config);
        let mut providers = vec![
            ("disabled".to_owned(), t(cx, "upload_disabled")),
            ("fivemanage".to_owned(), "Fivemanage".to_owned()),
            ("r2".to_owned(), "Cloudflare R2".to_owned()),
            ("s3".to_owned(), t(cx, "upload_s3")),
            ("http".to_owned(), t(cx, "upload_http")),
        ];
        for template in &self.templates {
            let id = template["id"].as_str().unwrap_or_default();
            let value = format!("template:{id}");
            if id == "qbox-cdn" || (BUNDLED.contains(&id) && value != current) {
                continue;
            }
            let kind = if template["custom"].as_bool().unwrap_or(false) {
                "upload_custom_template"
            } else {
                "upload_community"
            };
            let name = template["name"].as_str().unwrap_or(id);
            providers.push((value, format!("{name} ({})", t(cx, kind))));
        }
        if !providers.iter().any(|(value, _)| *value == current) {
            let label = if current == "template:qbox-cdn" {
                t(cx, "upload_legacy_provider")
            } else {
                let id = current.trim_start_matches("template:");
                t_with(cx, "upload_missing_template", &[("id", id)])
            };
            providers.push((current.clone(), label));
        }
        let index = providers.iter().position(|(value, _)| *value == current);
        let labels: Options = providers
            .iter()
            .map(|(_, label)| label.clone().into())
            .collect();
        self.providers = providers.into_iter().map(|(value, _)| value).collect();
        self.provider.update(cx, |select, cx| {
            select.set_items(labels, window, cx);
            select.set_selected_index(index.map(IndexPath::new), window, cx);
        });
        self.rebuild_fields(window, cx);
    }

    fn rebuild_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let template = self.template().cloned();
        let specs: Vec<(String, String, Option<String>, bool)> = match &template {
            Some(template) if template["type"] == "http" => template["inputs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|input| {
                    (
                        input["key"].as_str().unwrap_or_default().to_owned(),
                        input["label"].as_str().unwrap_or_default().to_owned(),
                        input["helpText"].as_str().map(str::to_owned),
                        true,
                    )
                })
                .collect(),
            Some(_) => FIXED_S3_FIELDS
                .iter()
                .map(|key| field_spec(key, cx))
                .collect(),
            None => provider_fields(self.config["provider"].as_str().unwrap_or_default())
                .iter()
                .map(|key| field_spec(key, cx))
                .collect(),
        };
        let same_provider = provider_id(&self.config) == self.saved_provider;
        self.field_subscriptions.clear();
        self.fields = specs
            .into_iter()
            .map(|(key, label, help, masked)| {
                let typed = self.value(&key);
                let placeholder = if self.cleared.contains(&key) {
                    t(cx, "upload_cleared_value")
                } else if same_provider && self.saved_keys.contains(&key) {
                    t(cx, "upload_saved_value")
                } else {
                    String::new()
                };
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .masked(masked)
                        .default_value(typed)
                });
                let field = key.clone();
                self.field_subscriptions.push(cx.subscribe(
                    &input,
                    move |this, input, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().to_string();
                            this.update_field(&field, value);
                            cx.notify();
                        }
                    },
                ));
                Field {
                    key,
                    label,
                    help,
                    masked,
                    input,
                }
            })
            .collect();
        cx.notify();
    }

    /// The fields object: the config itself, or a template's `values`.
    fn model(&self) -> &Value {
        if self.config["provider"] == "template" {
            &self.config["values"]
        } else {
            &self.config
        }
    }

    fn value(&self, key: &str) -> String {
        self.model()[key].as_str().unwrap_or_default().to_owned()
    }

    fn update_field(&mut self, key: &str, value: String) {
        if !value.is_empty() {
            self.cleared.retain(|cleared| cleared != key);
        }
        let model = if self.config["provider"] == "template" {
            if !self.config["values"].is_object() {
                self.config["values"] = json!({});
            }
            &mut self.config["values"]
        } else {
            &mut self.config
        };
        model[key] = value.into();
    }

    fn clear_field(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.update_field(key, String::new());
        if !self.cleared.iter().any(|cleared| cleared == key) {
            self.cleared.push(key.to_owned());
        }
        self.rebuild_fields(window, cx);
    }

    fn select(&mut self, choice: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || choice == provider_id(&self.config) {
            return;
        }
        self.cleared.clear();
        self.message = None;
        if choice == self.saved_provider {
            self.config = self.saved_config.clone();
        } else if let Some(id) = choice.strip_prefix("template:") {
            let Some(template) = self.templates.iter().find(|template| template["id"] == id) else {
                return;
            };
            self.config = json!({
                "provider": "template",
                "template": id,
                "values": {},
                "approval": template["approval"],
            });
        } else {
            self.config = blank_config(choice);
        }
        self.rebuild_fields(window, cx);
    }

    /// Saves the edited settings, then calls `done` with whether they saved.
    pub(crate) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>, done: SaveDone) {
        let is_template = self.config["provider"] == "template";
        if self.busy || self.status != Status::Ready || (is_template && self.template().is_none()) {
            done(false, window, cx);
            return;
        }
        let mut config = self.config.clone();
        if let Some(template) = self.template() {
            config["approval"] = template["approval"].clone();
        }
        let window_handle = window.window_handle();
        self.request(
            Some((config, self.cleared.clone())),
            window,
            cx,
            move |ok, cx| {
                cx.defer(move |cx| {
                    let _ = window_handle.update(cx, |_, window, cx| done(ok, window, cx));
                });
            },
        );
    }

    /// Saves the Disabled provider; also recovers from a settings file that failed to load.
    fn disable(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.status = Status::Ready;
        self.request(
            Some((blank_config("disabled"), Vec::new())),
            window,
            cx,
            |_, _| {},
        );
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_dirty() {
            self.load(window, cx);
            return;
        }
        let view = cx.entity().downgrade();
        let (title, description, reload, cancel) = (
            t(cx, "upload_reload"),
            t(cx, "discard_upload_settings"),
            t(cx, "upload_reload"),
            t(cx, "cancel"),
        );
        window.open_alert_dialog(cx, move |alert, _, _| {
            let view = view.clone();
            alert
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(reload.clone())
                .ok_variant(ButtonVariant::Danger)
                .cancel_text(cancel.clone())
                .on_ok(move |_, window, cx| {
                    let _ = view.update(cx, |this, cx| this.load(window, cx));
                    true
                })
        });
    }

    fn render_fields(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let same_provider = provider_id(&self.config) == self.saved_provider;
        let http_template = self
            .template()
            .is_some_and(|template| template["type"] == "http");
        v_flex().children(self.fields.iter().map(|field| {
            let saved = same_provider && self.saved_keys.contains(&field.key);
            let clearing = self.cleared.contains(&field.key);
            let can_clear = saved
                && !clearing
                && !http_template
                && OPTIONAL_SECRETS.contains(&field.key.as_str());
            let has_value = !field.input.read(cx).value().is_empty();
            let key = field.key.clone();
            row(
                label(field.label.clone(), field.help.clone(), cx),
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div().w(px(260.)).max_w_full().flex_none().child(
                            Input::new(&field.input)
                                .small()
                                .when(field.masked && has_value, |input| input.mask_toggle())
                                .disabled(self.busy),
                        ),
                    )
                    .when(can_clear, |control| {
                        control.child(
                            Button::new(child_id("upload-clear", key.clone()))
                                .small()
                                .outline()
                                .label(t(cx, "upload_clear"))
                                .tooltip(t_with(
                                    cx,
                                    "upload_clear_field",
                                    &[("label", &field.label)],
                                ))
                                .disabled(self.busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.clear_field(&key, window, cx)
                                })),
                        )
                    }),
                cx,
            )
        }))
    }
}

fn field_spec(key: &str, cx: &App) -> (String, String, Option<String>, bool) {
    (
        key.to_owned(),
        t(cx, &format!("upload_{key}")),
        None,
        SECRETS.contains(&key),
    )
}

impl Render for UploadSection {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (danger, muted_color, border) = (theme.danger, theme.muted_foreground, theme.border);
        let ready = self.status == Status::Ready;
        let current = provider_id(&self.config);
        let docs = ["fivemanage", "r2"]
            .into_iter()
            .find(|id| current == *id || current == format!("template:{id}"));
        let template = self.template().cloned();
        let missing_template = self.config["provider"] == "template" && template.is_none();
        let changed_template = template.as_ref().filter(|template| {
            current == self.saved_provider && self.config["approval"] != template["approval"]
        });
        card(t(cx, "upload_settings"), cx)
            .child(
                div()
                    .px_4()
                    .py_2p5()
                    .border_t_1()
                    .border_color(border)
                    .child(muted(t(cx, "upload_settings_help"), cx)),
            )
            .when(self.status == Status::Loading, |card| {
                card.child(div().px_4().pb_3().child(muted(t(cx, "scanning"), cx)))
            })
            .when(ready, |card| {
                card.child(row(
                    label(t(cx, "upload_provider"), None, cx),
                    select_slot(
                        240.,
                        Select::new(&self.provider).small().disabled(self.busy),
                    ),
                    cx,
                ))
                .when_some(template.clone(), |card, template| {
                    let custom = template["custom"].as_bool().unwrap_or(false);
                    let host = template["host"].as_str().unwrap_or_default().to_owned();
                    card.child(row(
                        h_flex().gap_2().child(if custom {
                            Tag::info().small().child(format!("custom: {host}"))
                        } else {
                            Tag::secondary().small().child(t(cx, "upload_community"))
                        }),
                        div().text_sm().child(host),
                        cx,
                    ))
                })
                .when(changed_template.is_some(), |card| {
                    card.child(
                        div()
                            .px_4()
                            .pb_2p5()
                            .child(muted(t(cx, "upload_template_changed"), cx)),
                    )
                })
                .child(self.render_fields(cx))
            })
            .child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_2p5()
                    .border_t_1()
                    .border_color(border)
                    .children(
                        self.errors
                            .iter()
                            .map(|error| div().text_xs().text_color(danger).child(error.clone())),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when_some(docs, |bar, provider| {
                                bar.child(
                                    Button::new("upload-docs")
                                        .small()
                                        .outline()
                                        .label(t(cx, "upload_setup_guide"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if let Err(error) =
                                                this.service.open_upload_docs(provider)
                                            {
                                                this.message = Some((error.to_string(), true));
                                                cx.notify();
                                            }
                                        })),
                                )
                            })
                            .child(
                                Button::new("upload-reload")
                                    .small()
                                    .outline()
                                    .label(t(cx, "upload_reload"))
                                    .disabled(self.busy)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.reload(window, cx)),
                                    ),
                            )
                            .child(
                                Button::new("upload-disable")
                                    .small()
                                    .outline()
                                    .label(t(cx, "upload_reset_disabled"))
                                    .disabled(self.busy)
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.disable(window, cx)),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(
                                Button::new("upload-save")
                                    .small()
                                    .primary()
                                    .label(t(cx, "upload_settings_save"))
                                    .loading(self.busy && ready)
                                    .disabled(self.busy || !ready || missing_template)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save(window, cx, Box::new(|_, _, _| {}))
                                    })),
                            ),
                    )
                    .when_some(self.message.clone(), |footer, (message, failed)| {
                        footer.child(
                            div()
                                .text_xs()
                                .text_color(if failed { danger } else { muted_color })
                                .child(message),
                        )
                    })
                    .when(
                        !self.path.is_empty() || !self.directory.is_empty(),
                        |footer| {
                            footer
                                .child(muted(t(cx, "upload_file_locations"), cx))
                                .when(!self.path.is_empty(), |footer| {
                                    footer.child(muted(
                                        format!("{} · {}", t(cx, "upload_config_file"), self.path),
                                        cx,
                                    ))
                                })
                                .when(!self.directory.is_empty(), |footer| {
                                    footer.child(muted(
                                        format!(
                                            "{} · {}",
                                            t(cx, "upload_template_folder"),
                                            self.directory
                                        ),
                                        cx,
                                    ))
                                })
                        },
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_name_templates() {
        assert_eq!(provider_id(&json!({ "provider": "r2" })), "r2");
        assert_eq!(
            provider_id(&json!({ "provider": "template", "template": "acme" })),
            "template:acme"
        );
        assert_eq!(provider_id(&json!({})), "disabled");
    }

    #[test]
    fn blank_configs_carry_the_original_defaults() {
        let http = blank_config("http");
        assert_eq!(http["field"], "file");
        assert_eq!(http["response_path"], "data.url");
        assert_eq!(http["endpoint"], "");
        assert_eq!(blank_config("s3")["region"], "us-east-1");
        assert_eq!(blank_config("disabled"), json!({ "provider": "disabled" }));
    }
}
