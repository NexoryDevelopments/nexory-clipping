use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use nexory_core::{Result, data_dir};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::upload::{UploadConfig, header, token, url};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Input {
    pub key: String,
    pub label: String,
    pub help_text: Option<String>,
}

#[derive(Deserialize)]
struct TemplateFile {
    id: String,
    name: String,
    #[serde(flatten)]
    settings: TemplateSettings,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum TemplateSettings {
    Http {
        field: String,
        #[serde(rename = "responsePath")]
        response_path: String,
        authorization: Option<String>,
        #[serde(default)]
        inputs: Vec<Input>,
    },
    S3 {
        region: String,
        addressing: Addressing,
    },
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Addressing {
    #[default]
    Path,
    VirtualHosted,
}

pub(crate) struct Template {
    id: String,
    custom: bool,
    file: TemplateFile,
    endpoint: url::Url,
    approval: String,
}

#[derive(Serialize)]
pub(crate) struct TemplateView<'a> {
    id: &'a str,
    name: &'a str,
    host: String,
    approval: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    inputs: &'a [Input],
    custom: bool,
}

// Built-in provider IDs that user files must never shadow.
const RESERVED_IDS: &[&str] = &["fivemanage", "r2", "s3", "http", "qbox-cdn"];

pub(crate) fn directory() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("upload"))
}

pub(crate) fn discover(dir: &Path) -> Result<(BTreeMap<String, Template>, Vec<String>)> {
    discover_from(dir, &data_dir()?.join("upload-templates"))
}

fn discover_from(bundled: &Path, user: &Path) -> Result<(BTreeMap<String, Template>, Vec<String>)> {
    let (mut templates, mut errors) = list(bundled)?;
    let (user_templates, user_errors) = list(user)?;
    errors.extend(user_errors);
    for (id, mut template) in user_templates {
        if RESERVED_IDS.contains(&id.as_str()) || templates.contains_key(&id) {
            errors.push(format!(
                "{id}: A custom template cannot reuse a built-in template ID. Rename the file."
            ));
            continue;
        }
        template.id = format!("custom:{id}");
        template.custom = true;
        templates.insert(template.id.clone(), template);
    }
    Ok((templates, errors))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn list(dir: &Path) -> Result<(BTreeMap<String, Template>, Vec<String>)> {
    let mut templates = BTreeMap::new();
    let mut duplicates = BTreeSet::new();
    let mut errors = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((templates, errors));
        }
        Err(error) => return Err(error.into()),
    };
    for entry in entries.take(512).filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("js" | "ts" | "mjs")
        ) || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if !valid_id(id) {
            errors
                .push("A template filename must use lowercase letters, digits or hyphens.".into());
            continue;
        }
        if !duplicates.insert(id.to_owned()) {
            templates.remove(id);
            errors.push(format!("{id}: Duplicate template ID."));
            continue;
        }
        let result = (|| -> Result<Template> {
            let mut source = String::new();
            std::fs::File::open(&path)?
                .take(16_385)
                .read_to_string(&mut source)
                .map_err(|_| "Could not read the template as UTF-8.")?;
            if source.len() > 16_384 {
                return Err("Template is too large.".into());
            }
            Template::parse(id, &source)
        })();
        match result {
            Ok(template) => {
                templates.insert(id.to_owned(), template);
            }
            Err(error) => errors.push(format!("{id}: {error}")),
        }
    }
    Ok((templates, errors))
}

impl Template {
    fn parse(id: &str, source: &str) -> Result<Self> {
        let mut parser = Parser(source.trim_start_matches('\u{feff}'));
        if !parser.take_word("export") || !parser.take_word("default") {
            return Err("Expected one export default object.".into());
        }
        let mut value = parser.value(0)?;
        parser.take(';');
        parser.skip();
        if !parser.0.is_empty() {
            return Err("Unexpected code after the template object.".into());
        }
        let fields = value.as_object_mut().ok_or("Expected a template object.")?;
        let endpoint = fields
            .remove("endpoint")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or("Template endpoint is required.")?;
        if endpoint.contains(['{', '}'])
            || endpoint.to_ascii_lowercase().contains("%7b")
            || endpoint.to_ascii_lowercase().contains("%7d")
        {
            return Err("Placeholders are only allowed in authorization.".into());
        }
        let endpoint = url(&endpoint)?;
        if endpoint.query().is_some() {
            return Err("Template endpoints cannot contain query parameters.".into());
        }
        let file: TemplateFile = serde_json::from_value(value)
            .map_err(|_| "Unexpected template field or invalid field type.")?;
        if file.id != id || !valid_id(id) {
            return Err("Template ID must match its filename.".into());
        }
        if !display_text(&file.name, 80) {
            return Err("Invalid template name.".into());
        }
        let approval = match &file.settings {
            TemplateSettings::Http {
                field,
                response_path,
                authorization,
                inputs,
            } => {
                if !token(field) || response_path.split('.').any(|part| !token(part)) {
                    return Err("Invalid file field or responsePath. Placeholders are only allowed in authorization.".into());
                }
                validate_inputs(authorization.as_deref(), inputs)?;
                format!(
                    "http:{}",
                    crate::upload::fingerprint(&format!(
                        "{endpoint}\n{field}\n{response_path}\n{}",
                        authorization.as_deref().unwrap_or("")
                    ))?
                )
            }
            TemplateSettings::S3 { region, addressing } => {
                if !token(region) {
                    return Err("Invalid S3 region.".into());
                }
                let kind = match addressing {
                    Addressing::Path => "path",
                    Addressing::VirtualHosted => "virtual-hosted",
                };
                format!(
                    "s3:{}",
                    crate::upload::fingerprint(&format!("{endpoint}\n{region}\n{kind}"))?
                )
            }
        };
        Ok(Self {
            id: id.to_owned(),
            custom: false,
            file,
            endpoint,
            approval,
        })
    }

    pub(crate) fn view(&self) -> TemplateView<'_> {
        let (kind, inputs) = match &self.file.settings {
            TemplateSettings::Http { inputs, .. } => ("http", inputs.as_slice()),
            TemplateSettings::S3 { .. } => ("s3", &[][..]),
        };
        TemplateView {
            id: &self.id,
            name: &self.file.name,
            host: match self.endpoint.port() {
                Some(port) => format!("{}:{port}", self.endpoint.host_str().unwrap_or_default()),
                None => self.endpoint.host_str().unwrap_or_default().to_owned(),
            },
            approval: &self.approval,
            kind,
            inputs,
            custom: self.custom,
        }
    }

    pub(crate) fn approval(&self) -> &str {
        &self.approval
    }

    pub(crate) fn is_s3(&self) -> bool {
        matches!(self.file.settings, TemplateSettings::S3 { .. })
    }

    pub(crate) fn resolve(&self, values: &mut BTreeMap<String, String>) -> Result<UploadConfig> {
        if self
            .endpoint
            .host_str()
            .is_some_and(|host| host.trim_end_matches('.').ends_with(".example"))
        {
            return Err(
                "Edit the example endpoint in the template file and reload Cloud uploads.".into(),
            );
        }
        let endpoint = self.endpoint.to_string();
        match &self.file.settings {
            TemplateSettings::Http {
                field,
                response_path,
                authorization,
                inputs,
            } => {
                values.retain(|key, _| inputs.iter().any(|input| input.key == *key));
                let mut output = String::new();
                if let Some(pattern) = authorization {
                    expand(pattern, |part| {
                        match part {
                            Part::Literal(text) => output.push_str(text),
                            Part::Key(key) => {
                                let value = required(values, key)?;
                                if !header(value) {
                                    return Err(format!("Invalid value for {key}.").into());
                                }
                                output.push_str(value);
                            }
                        }
                        Ok(())
                    })?;
                }
                if !header(&output) {
                    return Err("Invalid authorization header.".into());
                }
                Ok(UploadConfig::Http {
                    endpoint,
                    authorization: output,
                    field: field.clone(),
                    response_path: response_path.clone(),
                })
            }
            TemplateSettings::S3 { region, addressing } => {
                values.retain(|key, _| {
                    [
                        "bucket",
                        "access_key",
                        "secret_key",
                        "public_base",
                        "session_token",
                    ]
                    .contains(&key.as_str())
                });
                Ok(UploadConfig::S3 {
                    endpoint,
                    region: region.clone(),
                    addressing: *addressing,
                    bucket: required(values, "bucket")?.into(),
                    access_key: required(values, "access_key")?.into(),
                    secret_key: required(values, "secret_key")?.into(),
                    public_base: required(values, "public_base")?.into(),
                    session_token: values.get("session_token").cloned().unwrap_or_default(),
                })
            }
        }
    }
}

fn display_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text.contains(['{', '}'])
        && !text.chars().any(char::is_control)
}

fn required<'a>(values: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str> {
    values
        .get(key)
        .filter(|value| !value.trim().is_empty())
        .map(String::as_str)
        .ok_or_else(|| format!("Enter a value for {key}.").into())
}

enum Part<'a> {
    Literal(&'a str),
    Key(&'a str),
}

fn expand(mut pattern: &str, mut visit: impl FnMut(Part<'_>) -> Result<()>) -> Result<()> {
    while let Some((literal, rest)) = pattern.split_once('{') {
        if literal.contains('}') {
            return Err("Invalid authorization placeholder.".into());
        }
        let (key, tail) = rest
            .split_once('}')
            .ok_or("Unclosed authorization placeholder.")?;
        if !literal.is_empty() {
            visit(Part::Literal(literal))?;
        }
        visit(Part::Key(key))?;
        pattern = tail;
    }
    if pattern.contains('}') {
        return Err("Invalid authorization placeholder.".into());
    }
    if !pattern.is_empty() {
        visit(Part::Literal(pattern))?;
    }
    Ok(())
}

fn validate_inputs(pattern: Option<&str>, inputs: &[Input]) -> Result<()> {
    if inputs.len() > 8 {
        return Err("Templates can declare at most 8 inputs.".into());
    }
    let mut declared = BTreeSet::new();
    for input in inputs {
        if input.key.is_empty()
            || input.key.len() > 64
            || !input
                .key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || !display_text(&input.label, 100)
            || input
                .help_text
                .as_deref()
                .is_some_and(|text| !display_text(text, 400))
            || !declared.insert(input.key.as_str())
        {
            return Err("Invalid or duplicate template input.".into());
        }
    }
    let mut used = BTreeSet::new();
    if let Some(pattern) = pattern {
        if !header(pattern) {
            return Err("Invalid authorization pattern.".into());
        }
        expand(pattern, |part| {
            match part {
                Part::Key(key) => {
                    let key = declared
                        .get(key)
                        .ok_or("Authorization uses an undeclared input.")?;
                    used.insert(*key);
                }
                // Only allow documented scheme words and separators outside placeholders.
                Part::Literal(text)
                    if text == " "
                        || (used.is_empty()
                            && matches!(text, "Bearer " | "Basic " | "Token " | "ApiKey ")) => {}
                Part::Literal(_) => {
                    return Err("Use placeholders for credential values in authorization.".into());
                }
            }
            Ok(())
        })?;
        if used.is_empty() {
            return Err("Authorization must use a placeholder.".into());
        }
    }
    if used != declared {
        return Err("Every declared input must be used in authorization.".into());
    }
    Ok(())
}

// A small data-only subset of JavaScript object literals. No evaluation or runtime.
struct Parser<'a>(&'a str);

impl<'a> Parser<'a> {
    fn skip(&mut self) {
        loop {
            self.0 = self.0.trim_start();
            if let Some(rest) = self.0.strip_prefix("//") {
                self.0 = rest.find(['\r', '\n']).map_or("", |index| &rest[index..]);
            } else if let Some((_, rest)) = self
                .0
                .strip_prefix("/*")
                .and_then(|rest| rest.split_once("*/"))
            {
                self.0 = rest;
            } else {
                break;
            }
        }
    }

    fn take(&mut self, ch: char) -> bool {
        self.skip();
        if let Some(rest) = self.0.strip_prefix(ch) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn word(&mut self) -> &'a str {
        self.skip();
        let n = self
            .0
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        let (word, rest) = self.0.split_at(n);
        self.0 = rest;
        word
    }

    fn take_word(&mut self, word: &str) -> bool {
        self.word() == word
    }

    fn string(&mut self) -> Result<String> {
        self.skip();
        let quote = self
            .0
            .chars()
            .next()
            .filter(|ch| matches!(ch, '"' | '\''))
            .ok_or("Expected a string.")?;
        let mut escaped = false;
        for (index, ch) in self.0.char_indices().skip(1) {
            if !escaped && ch == quote {
                let (raw, rest) = self.0.split_at(index + 1);
                self.0 = rest;
                if quote == '"' {
                    return serde_json::from_str(raw).map_err(|_| "Invalid string escape.".into());
                }
                let mut json = String::from("\"");
                let mut chars = raw[1..index].chars();
                while let Some(ch) = chars.next() {
                    match ch {
                        '"' => json.push_str("\\\""),
                        '\\' => match chars.next() {
                            Some('\'') => json.push('\''),
                            Some(next) => {
                                json.push('\\');
                                json.push(next);
                            }
                            None => return Err("Invalid string escape.".into()),
                        },
                        _ => json.push(ch),
                    }
                }
                json.push('"');
                return serde_json::from_str(&json).map_err(|_| "Invalid string escape.".into());
            }
            escaped = !escaped && ch == '\\';
        }
        Err("Unclosed string.".into())
    }

    fn value(&mut self, depth: u8) -> Result<Value> {
        if depth > 5 {
            return Err("Template objects are nested too deeply.".into());
        }
        if self.take('{') {
            let mut object = serde_json::Map::new();
            while !self.take('}') {
                self.skip();
                let key = if self.0.starts_with(['"', '\'']) {
                    self.string()?
                } else {
                    self.word().into()
                };
                if key.is_empty() || !self.take(':') {
                    return Err("Expected an object property.".into());
                }
                if object.insert(key, self.value(depth + 1)?).is_some() {
                    return Err("Duplicate object property.".into());
                }
                if !self.take(',') {
                    if !self.take('}') {
                        return Err("Expected a comma or closing brace.".into());
                    }
                    break;
                }
            }
            Ok(Value::Object(object))
        } else if self.take('[') {
            let mut list = Vec::new();
            while !self.take(']') {
                list.push(self.value(depth + 1)?);
                if !self.take(',') {
                    if !self.take(']') {
                        return Err("Expected a comma or closing bracket.".into());
                    }
                    break;
                }
            }
            Ok(Value::Array(list))
        } else {
            Ok(Value::String(self.string()?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_provider_templates_match_the_runtime_schema() {
        let fivemanage =
            Template::parse("fivemanage", include_str!("../../../upload/fivemanage.js")).unwrap();
        let mut values = BTreeMap::from([("apiKey".into(), "fixture".into())]);
        assert!(matches!(fivemanage.resolve(&mut values).unwrap(),
            UploadConfig::Http { authorization, .. } if authorization == "fixture"));

        let s3 = Template::parse("s3", include_str!("../../../upload/s3.js")).unwrap();
        assert!(s3.is_s3());

        for (id, contents) in [
            ("r2", include_str!("../../../upload/r2.js")),
            ("http", include_str!("../../../upload/http.js")),
        ] {
            let template = Template::parse(id, contents).unwrap();
            let error = template.resolve(&mut BTreeMap::new()).err().unwrap();
            assert!(error.to_string().contains("Edit the example endpoint"));
        }
    }

    const HTTP: &str = r#"
        // Community uploader
        export default {
            id: "qbox-cdn", name: 'Qbox CDN', type: "http",
            endpoint: "https://api.qbox.re/v1/file", field: "file",
            responsePath: "data.url", authorization: "Bearer {apiKey}",
            inputs: [{ key: "apiKey", label: "API key", helpText: "Paste your API key" }],
        };
    "#;

    #[test]
    fn substitutes_only_on_rust_side_and_keeps_errors_free_of_secrets() {
        let template = Template::parse("qbox-cdn", HTTP).unwrap();
        let mut values = BTreeMap::from([
            ("apiKey".into(), "test-key".into()),
            ("removed".into(), "old".into()),
        ]);
        let UploadConfig::Http { authorization, .. } = template.resolve(&mut values).unwrap()
        else {
            panic!()
        };
        assert_eq!(authorization, "Bearer test-key");
        assert!(!values.contains_key("removed"));
        for bad in ["test-key\r\nInjected: yes", " test-key", "test-key "] {
            let error = template
                .resolve(&mut BTreeMap::from([("apiKey".into(), bad.into())]))
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("test-key"));
        }
        assert!(
            template
                .resolve(&mut BTreeMap::new())
                .err()
                .unwrap()
                .to_string()
                .contains("apiKey")
        );
    }

    #[test]
    fn rejects_credentials_in_templates_and_rejects_code() {
        for (from, to) in [
            ("v1/file", "{apiKey}"),
            ("v1/file", "v1/file?token=secret"),
            ("field: \"file\"", "field: \"{apiKey}\""),
            ("data.url", "{apiKey}"),
            ("Bearer {apiKey}", "{unknown}"),
            ("Bearer {apiKey}", "Bearer hardcoded-secret"),
            ("Bearer {apiKey}", "Bearer hardcoded {apiKey}"),
            ("label: \"API key\"", "label: \"API key\", secret: true"),
            (
                "label: \"API key\"",
                "label: \"API key\", value: \"hardcoded\"",
            ),
            ("name: 'Qbox CDN'", "name: loadKey()"),
            ("name: 'Qbox CDN'", "name: 'Qbox CDN', secretKey: \"value\""),
            (
                "helpText: \"Paste your API key\"",
                "helpText: \"Paste your API key\" }, { key: \"unused\", label: \"Unused\"",
            ),
        ] {
            assert!(
                Template::parse("qbox-cdn", &HTTP.replace(from, to)).is_err(),
                "{from}"
            );
        }
        assert!(Template::parse("other", HTTP).is_err());
        assert!(Template::parse("qbox-cdn", &format!("{HTTP} run()")).is_err());
    }

    #[test]
    fn s3_template_uses_fixed_fields_and_never_needs_declared_inputs() {
        let source = r#"export default {id:"test", name:"Test", type:"s3", endpoint:"https://s3.example.com", region:"auto", addressing:"virtual-hosted"}"#;
        let template = Template::parse("test", source).unwrap();
        assert!(template.is_s3());
        assert!(Template::parse("test", &source.replace("region:", "inputs:[], region:")).is_err());
        let mut values = BTreeMap::from([
            ("bucket".into(), "bucket".into()),
            ("public_base".into(), "https://public.example.com".into()),
            ("access_key".into(), "access".into()),
            ("secret_key".into(), "secret".into()),
        ]);
        assert!(matches!(
            template.resolve(&mut values).unwrap(),
            UploadConfig::S3 {
                addressing: Addressing::VirtualHosted,
                ..
            }
        ));
    }

    fn user_template(dir: &Path, id: &str) {
        std::fs::write(
            dir.join(format!("{id}.js")),
            format!(r#"export default {{ id: "{id}", name: "User {id}", type: "http", endpoint: "https://user.example.com/upload", field: "file", responsePath: "data.url" }};"#),
        )
        .unwrap();
    }

    #[test]
    fn user_templates_cannot_shadow_built_in_templates() {
        let root = nexory_core::unique_path(&std::env::temp_dir(), "nexory-tpl-shadow", "dir");
        let bundled = root.join("bundled");
        let user = root.join("user");
        std::fs::create_dir_all(&bundled).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(
            bundled.join("partner.js"),
            r#"export default { id: "partner", name: "Bundled", type: "http", endpoint: "https://bundled.example.com/upload", field: "file", responsePath: "data.url" };"#,
        )
        .unwrap();
        let shadows = ["fivemanage", "r2", "s3", "http", "qbox-cdn", "partner"];
        for id in shadows {
            user_template(&user, id);
        }
        let (templates, errors) = discover_from(&bundled, &user).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(errors.len(), shadows.len());
        assert_eq!(templates.len(), 1);
        assert_eq!(templates["partner"].view().host, "bundled.example.com");
        assert!(!templates["partner"].view().custom);
        assert!(templates.keys().all(|id| !id.starts_with("custom:")));
    }

    #[test]
    fn user_templates_load_with_a_custom_prefix() {
        let root = nexory_core::unique_path(&std::env::temp_dir(), "nexory-tpl-custom", "dir");
        let user = root.join("user");
        std::fs::create_dir_all(&user).unwrap();
        user_template(&user, "my-cdn");
        let (templates, errors) = discover_from(&root.join("bundled"), &user).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(errors.is_empty());
        assert!(!templates.contains_key("my-cdn"));
        let view = serde_json::to_value(templates["custom:my-cdn"].view()).unwrap();
        assert_eq!(view["id"], "custom:my-cdn");
        assert_eq!(view["custom"], true);
    }
}
