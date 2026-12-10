use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use nexory_core::{Result, atomic_write, data_dir};
use serde::{Deserialize, Serialize};
use url::Url;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::Security::Cryptography::*;
use windows::Win32::System::SystemInformation::GetSystemTime;
use windows::core::{HSTRING, PCWSTR, w};

use crate::catalog::Internet;
use crate::upload_template::{self, Addressing};
use std::collections::BTreeMap;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(tag = "provider", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UploadConfig {
    #[default]
    Disabled,
    Fivemanage {
        token: String,
    },
    R2 {
        account_id: String,
        bucket: String,
        access_key: String,
        secret_key: String,
        public_base: String,
    },
    S3 {
        endpoint: String,
        bucket: String,
        region: String,
        access_key: String,
        secret_key: String,
        public_base: String,
        #[serde(default)]
        session_token: String,
        #[serde(default)]
        addressing: Addressing,
    },
    Http {
        endpoint: String,
        #[serde(default)]
        authorization: String,
        field: String,
        response_path: String,
    },
    Template {
        template: String,
        #[serde(default)]
        values: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        approval: String,
    },
}

enum Destination<'a> {
    S3 {
        url: Url,
        share: Url,
        region: &'a str,
        access: &'a str,
        secret: &'a str,
        session_token: &'a str,
    },
    Multipart {
        url: Url,
        authorization: &'a str,
        field: &'a str,
        response_path: &'a str,
    },
}

pub(crate) fn config_path() -> Result<std::path::PathBuf> {
    Ok(data_dir()?.join("uploads.json"))
}

pub(crate) fn load() -> Result<UploadConfig> {
    load_from(&config_path()?)
}

static SAVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn load_from(path: &Path) -> Result<UploadConfig> {
    let (bytes, mut config) = read_stored(path)?;
    // S3 template bucket/public_base stay readable, matching what save_to writes.
    let changed = config.transform_secrets(true, protect_plaintext)?;
    if changed && let Err(error) = migrate_plaintext(path, &bytes, &config) {
        // Best effort: a read-only file still loads, its secrets just stay plaintext.
        eprintln!("Could not encrypt plaintext credentials in uploads.json: {error}");
    }
    decrypt(config)
}

fn read_stored(path: &Path) -> Result<(Vec<u8>, UploadConfig)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), UploadConfig::Disabled));
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(32 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 32 * 1024 {
        return Err("uploads.json is too large".into());
    }
    let config = serde_json::from_slice(&bytes)
        .map_err(|_| "Invalid uploads.json. Check provider fields and types.")?;
    Ok((bytes, config))
}

fn decrypt(mut config: UploadConfig) -> Result<UploadConfig> {
    config.transform_secrets(false, unprotect_secret)?;
    Ok(config)
}

fn protect_plaintext(stored: &str) -> Result<String> {
    if stored.starts_with("dpapi:") {
        return Ok(stored.to_owned());
    }
    protect_secret(stored)
}

fn migrate_plaintext(path: &Path, read: &[u8], protected: &UploadConfig) -> Result<()> {
    let _save = crate::lock::lock_unpoisoned(&SAVE);
    // A concurrent save already replaced the plaintext file; never overwrite it.
    if std::fs::read(path)? != read {
        return Ok(());
    }
    let bytes = serde_json::to_vec_pretty(protected)?;
    if bytes.len() > 32 * 1024 {
        return Err("Encrypted upload settings would be too large".into());
    }
    atomic_write(path, &bytes)
}

pub(crate) fn save(config: UploadConfig, clear: &[String]) -> Result<()> {
    let _save = crate::lock::lock_unpoisoned(&SAVE);
    save_to(&config_path()?, config, clear)
}

fn save_to(path: &Path, mut config: UploadConfig, clear: &[String]) -> Result<()> {
    if !matches!(config, UploadConfig::Disabled) {
        let saved = decrypt(read_stored(path)?.1)?;
        config.keep_credentials(&saved, clear);
    }
    let resolved = config.resolve()?;
    if !matches!(resolved, UploadConfig::Disabled) {
        resolved.destination("clip.mp4")?;
    }
    config.transform_secrets(matches!(resolved, UploadConfig::S3 { .. }), protect_secret)?;
    let bytes = serde_json::to_vec_pretty(&config)?;
    if bytes.len() > 32 * 1024 {
        return Err("Upload settings are too large".into());
    }
    atomic_write(path, &bytes)
}

#[derive(Default)]
struct DpapiOutput(CRYPT_INTEGER_BLOB);

impl DpapiOutput {
    // Call only after DPAPI succeeds and initializes the output blob.
    unsafe fn bytes(&self) -> &[u8] {
        if self.0.cbData == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for DpapiOutput {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            unsafe { LocalFree(Some(HLOCAL(self.0.pbData.cast()))) };
        }
    }
}

fn dpapi_input(bytes: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(bytes.len()).map_err(|_| "Upload credential is too large")?,
        pbData: bytes.as_ptr().cast_mut(),
    })
}

fn protect_secret(plain: &str) -> Result<String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let input = dpapi_input(plain.as_bytes())?;
    let mut output = DpapiOutput::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        )
        .map_err(|_| "Could not protect an upload credential with Windows DPAPI")?;
        Ok(format!("dpapi:{}", hex(output.bytes())))
    }
}

fn unprotect_secret(stored: &str) -> Result<String> {
    let Some(encoded) = stored.strip_prefix("dpapi:") else {
        return Ok(stored.to_owned());
    };
    let invalid = "Invalid protected upload credential in uploads.json";
    let bytes = encoded.as_bytes();
    if bytes.is_empty() || bytes.len() % 2 != 0 || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid.into());
    }
    let ciphertext = (0..encoded.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&encoded[i..i + 2], 16))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|_| invalid)?;
    let input = dpapi_input(&ciphertext)?;
    let mut output = DpapiOutput::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output.0,
        )
        .map_err(|_| "Could not decrypt a protected upload credential with Windows DPAPI")?;
        Ok(std::str::from_utf8(output.bytes())
            .map_err(|_| invalid)?
            .to_owned())
    }
}

pub(crate) fn url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| "Enter a valid HTTPS URL")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("Use an HTTPS URL without embedded credentials or a fragment".into());
    }
    Ok(url)
}

fn endpoint_url(value: &str) -> Result<Url> {
    // Plain-HTTP loopback exists only for the in-process mock upload servers in tests.
    #[cfg(test)]
    if let Ok(parsed) = Url::parse(value)
        && parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]"))
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.fragment().is_none()
    {
        return Ok(parsed);
    }
    validate_production_endpoint(value)
}

/// HTTPS only, and never a loopback, private, link-local or unspecified literal host.
fn validate_production_endpoint(value: &str) -> Result<Url> {
    use std::net::IpAddr;
    let url = url(value)?;
    let host = url.host_str().unwrap_or_default();
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    let internal = match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => internal_v4(ip),
        Ok(IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback()
                || ip.is_unspecified()
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(internal_v4)
        }
        Err(_) => name == "localhost" || name.ends_with(".localhost"),
    };
    if internal {
        return Err("Upload endpoints cannot use local or private network addresses".into());
    }
    Ok(url)
}

fn internal_v4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || octets[0] == 0
        || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
}

fn same_origin(left: &str, right: &str) -> bool {
    let (Ok(left), Ok(right)) = (endpoint_url(left), endpoint_url(right)) else {
        return false;
    };
    left.scheme() == right.scheme()
        && left
            .host_str()
            .zip(right.host_str())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && left.port_or_known_default() == right.port_or_known_default()
}

fn effective_s3_origin(
    endpoint: &str,
    bucket: &str,
    addressing: Addressing,
) -> Option<(String, String, u16)> {
    let mut url = endpoint_url(endpoint).ok()?;
    if matches!(addressing, Addressing::VirtualHosted) {
        if !token(bucket) || matches!(bucket, "." | "..") {
            return None;
        }
        let host = url.domain()?.to_owned();
        url.set_host(Some(&format!("{bucket}.{host}"))).ok()?;
    }
    Some((
        url.scheme().to_owned(),
        url.host_str()?.to_ascii_lowercase(),
        url.port_or_known_default()?,
    ))
}

fn same_s3_origin(
    endpoint: &str,
    bucket: &str,
    addressing: Addressing,
    old_endpoint: &str,
    old_bucket: &str,
    old_addressing: Addressing,
) -> bool {
    effective_s3_origin(endpoint, bucket, addressing)
        .zip(effective_s3_origin(
            old_endpoint,
            old_bucket,
            old_addressing,
        ))
        .is_some_and(|(left, right)| left == right)
}

pub(crate) fn token(input: &str) -> bool {
    !input.is_empty()
        && input
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn header(input: &str) -> bool {
    input.trim() == input && input.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

impl UploadConfig {
    fn transform_secrets(
        &mut self,
        keep_s3_template_public: bool,
        transform: fn(&str) -> Result<String>,
    ) -> Result<bool> {
        let mut changed = false;
        let mut update = |value: &mut String| -> Result<()> {
            let next = transform(value)?;
            if next != *value {
                *value = next;
                changed = true;
            }
            Ok(())
        };
        match self {
            Self::Disabled => {}
            Self::Fivemanage { token } => update(token)?,
            Self::Http { authorization, .. } => update(authorization)?,
            Self::R2 {
                access_key,
                secret_key,
                ..
            }
            | Self::S3 {
                access_key,
                secret_key,
                ..
            } => {
                update(access_key)?;
                update(secret_key)?;
                if let Self::S3 { session_token, .. } = self {
                    update(session_token)?;
                }
            }
            Self::Template { values, .. } => {
                for (key, value) in values {
                    if !(keep_s3_template_public
                        && matches!(key.as_str(), "bucket" | "public_base"))
                    {
                        update(value)?;
                    }
                }
            }
        }
        Ok(changed)
    }

    #[cfg(test)]
    fn credential(&self, provider: &str, key: &str) -> Option<&str> {
        match (self, provider, key) {
            (Self::Fivemanage { token }, "fivemanage", "token") => Some(token),
            (Self::Http { authorization, .. }, "http", "authorization") => Some(authorization),
            (Self::R2 { access_key, .. }, "r2", "access_key")
            | (Self::S3 { access_key, .. }, "s3", "access_key") => Some(access_key),
            (Self::R2 { secret_key, .. }, "r2", "secret_key")
            | (Self::S3 { secret_key, .. }, "s3", "secret_key") => Some(secret_key),
            (Self::S3 { session_token, .. }, "s3", "session_token") => Some(session_token),
            (
                Self::Template {
                    template, values, ..
                },
                id,
                key,
            ) if id.strip_prefix("template:") == Some(template.as_str()) => {
                values.get(key).map(String::as_str)
            }
            _ => None,
        }
    }

    fn keep_credentials(&mut self, saved: &Self, clear: &[String]) {
        let cleared = |key: &str| clear.iter().any(|item| item == key);
        let keep = |key: &str, value: &mut String, old: &str| {
            if value.is_empty() && !cleared(key) {
                value.push_str(old);
            }
        };
        match (self, saved) {
            (Self::Fivemanage { token }, Self::Fivemanage { token: old }) => {
                keep("token", token, old);
            }
            (
                Self::Http {
                    endpoint,
                    authorization,
                    ..
                },
                Self::Http {
                    endpoint: old_endpoint,
                    authorization: old,
                    ..
                },
            ) if same_origin(endpoint, old_endpoint) => {
                keep("authorization", authorization, old);
            }
            (
                Self::R2 {
                    account_id,
                    access_key,
                    secret_key,
                    ..
                },
                Self::R2 {
                    account_id: old_account_id,
                    access_key: access,
                    secret_key: secret,
                    ..
                },
            ) if account_id == old_account_id => {
                keep("access_key", access_key, access);
                keep("secret_key", secret_key, secret);
            }
            (
                Self::S3 {
                    endpoint,
                    bucket,
                    access_key,
                    secret_key,
                    session_token,
                    addressing,
                    ..
                },
                Self::S3 {
                    endpoint: old_endpoint,
                    bucket: old_bucket,
                    access_key: access,
                    secret_key: secret,
                    session_token: session,
                    addressing: old_addressing,
                    ..
                },
            ) if same_s3_origin(
                endpoint,
                bucket,
                *addressing,
                old_endpoint,
                old_bucket,
                *old_addressing,
            ) =>
            {
                keep("access_key", access_key, access);
                keep("secret_key", secret_key, secret);
                keep("session_token", session_token, session);
            }
            (
                Self::Template {
                    template,
                    values,
                    approval,
                },
                Self::Template {
                    template: old,
                    values: old_values,
                    approval: old_approval,
                },
            ) if template == old
                && !old_approval.is_empty()
                && approval == old_approval
                && (!approval.starts_with("s3:")
                    || values
                        .get("bucket")
                        .is_some_and(|b| !b.is_empty() && old_values.get("bucket") == Some(b))) =>
            {
                let is_s3 = approval.starts_with("s3:");
                for (key, value) in old_values {
                    if cleared(key) || (is_s3 && matches!(key.as_str(), "bucket" | "public_base")) {
                        continue;
                    }
                    keep(key, values.entry(key.clone()).or_default(), value);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn settings_view(
        mut self,
        templates: &BTreeMap<String, upload_template::Template>,
    ) -> (Self, Vec<String>) {
        let mut present = Vec::new();
        let mut mask = |key: &str, value: &mut String| {
            if !value.is_empty() {
                present.push(key.into());
            }
            value.clear();
        };
        match &mut self {
            Self::Disabled => {}
            Self::Fivemanage { token } => mask("token", token),
            Self::Http { authorization, .. } => mask("authorization", authorization),
            Self::R2 {
                access_key,
                secret_key,
                ..
            } => {
                mask("access_key", access_key);
                mask("secret_key", secret_key);
            }
            Self::S3 {
                access_key,
                secret_key,
                session_token,
                ..
            } => {
                mask("access_key", access_key);
                mask("secret_key", secret_key);
                mask("session_token", session_token);
            }
            Self::Template {
                template,
                values,
                approval,
            } => {
                let s3 = templates.get(template).is_some_and(|definition| {
                    definition.is_s3() && definition.approval() == approval
                });
                values.retain(|key, value| {
                    if s3 && matches!(key.as_str(), "bucket" | "public_base") {
                        true
                    } else {
                        mask(key, value);
                        false
                    }
                });
            }
        }
        (self, present)
    }

    pub(crate) fn resolve(&mut self) -> Result<Self> {
        let Self::Template {
            template,
            values,
            approval,
        } = self
        else {
            return Ok(self.clone());
        };
        let (templates, _) = upload_template::discover(&upload_template::directory()?)?;
        let definition = templates.get(template).ok_or(
            if templates.contains_key(&format!("custom:{template}")) {
                "Custom upload templates are now listed separately. Select yours again in Cloud uploads."
            } else {
                "Upload template is missing or invalid. Open Cloud uploads to check it."
            },
        )?;
        if definition.approval() != approval {
            return Err("Review the upload template’s destination in Cloud uploads and save before using it.".into());
        }
        definition.resolve(values)
    }

    fn destination(&self, key: &str) -> Result<Destination<'_>> {
        let (endpoint, bucket, region, access, secret, public, session_token, addressing) =
            match self {
                Self::Disabled => {
                    return Err("Choose an upload provider in Settings → Cloud uploads".into());
                }
                Self::Fivemanage { token } => {
                    if token.is_empty() || !header(token) {
                        return Err("Enter a valid media API token".into());
                    }
                    return Ok(Destination::Multipart {
                        url: url("https://api.fivemanage.com/api/v3/file")?,
                        authorization: token,
                        field: "file",
                        response_path: "data.url",
                    });
                }
                Self::Http {
                    endpoint,
                    authorization,
                    field,
                    response_path,
                } => {
                    if !token(field)
                        || !header(authorization)
                        || response_path.split('.').any(|part| !token(part))
                    {
                        return Err(
                            "Check the file field, authorization value and response path".into(),
                        );
                    }
                    return Ok(Destination::Multipart {
                        url: endpoint_url(endpoint)?,
                        authorization,
                        field,
                        response_path,
                    });
                }
                Self::R2 {
                    account_id,
                    bucket,
                    access_key,
                    secret_key,
                    public_base,
                } => {
                    if account_id.len() != 32 || !account_id.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Err("Enter the 32-character Cloudflare account ID".into());
                    }
                    (
                        format!("https://{account_id}.r2.cloudflarestorage.com"),
                        bucket,
                        "auto",
                        access_key,
                        secret_key,
                        public_base,
                        "",
                        Addressing::Path,
                    )
                }
                Self::S3 {
                    endpoint,
                    bucket,
                    region,
                    access_key,
                    secret_key,
                    public_base,
                    session_token,
                    addressing,
                } => (
                    endpoint.clone(),
                    bucket,
                    region.as_str(),
                    access_key,
                    secret_key,
                    public_base,
                    session_token.as_str(),
                    *addressing,
                ),
                Self::Template { .. } => return Err("Resolve the upload template first.".into()),
            };
        if !token(bucket)
            || matches!(bucket.as_str(), "." | "..")
            || !token(region)
            || !token(access)
            || secret.is_empty()
            || !header(secret)
            || !header(session_token)
        {
            return Err("Check the bucket, region and S3 credentials".into());
        }
        let mut endpoint = endpoint_url(&endpoint)?;
        let mut share = url(public)?;
        if endpoint.query().is_some() || share.query().is_some() {
            return Err("S3 endpoint and public base URLs must have no query string".into());
        }
        if !endpoint
            .path()
            .split('/')
            .all(|part| part.is_empty() || token(part))
        {
            return Err(
                "Use an S3 endpoint path with letters, digits, dots, hyphens or underscores".into(),
            );
        }
        if matches!(addressing, Addressing::VirtualHosted) {
            let host = endpoint
                .domain()
                .ok_or("Virtual-hosted S3 requires a DNS endpoint.")?;
            endpoint
                .set_host(Some(&format!("{bucket}.{host}")))
                .map_err(|_| "Invalid S3 bucket host.")?;
        }
        let mut path = endpoint
            .path_segments_mut()
            .map_err(|_| "Invalid S3 endpoint")?;
        path.pop_if_empty();
        if matches!(addressing, Addressing::Path) {
            path.push(bucket);
        }
        path.push(key);
        drop(path);
        share
            .path_segments_mut()
            .map_err(|_| "Invalid public base URL")?
            .pop_if_empty()
            .push(key);
        Ok(Destination::S3 {
            url: endpoint,
            share,
            region,
            access,
            secret,
            session_token,
        })
    }
}

pub(crate) fn settings_view() -> Result<UploadSettingsView> {
    let directory = upload_template::directory()?;
    let (templates, errors) = upload_template::discover(&directory)?;
    let (config, saved) = load()?.settings_view(&templates);
    Ok(UploadSettingsView {
        config,
        saved,
        directory,
        errors,
        path: config_path()?,
        templates: serde_json::to_value(
            templates
                .values()
                .map(|template| template.view())
                .collect::<Vec<_>>(),
        )?,
    })
}

#[derive(Serialize)]
pub struct UploadSettingsView {
    config: UploadConfig,
    pub saved: Vec<String>,
    pub directory: std::path::PathBuf,
    pub path: std::path::PathBuf,
    pub errors: Vec<String>,
    pub templates: serde_json::Value,
}

impl UploadSettingsView {
    pub fn config_json(&self) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(&self.config)
    }
}

pub(crate) fn fingerprint(text: &str) -> Result<String> {
    Ok(hex(&digest(None, text.as_bytes())?))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn digest(key: Option<&[u8]>, input: &[u8]) -> Result<[u8; 32]> {
    let mut out = [0; 32];
    let alg = if key.is_some() {
        BCRYPT_HMAC_SHA256_ALG_HANDLE
    } else {
        BCRYPT_SHA256_ALG_HANDLE
    };
    unsafe {
        BCryptHash(alg, key, input, &mut out).ok()?;
    }
    Ok(out)
}

fn s3_headers(
    url: &Url,
    region: &str,
    access: &str,
    secret: &str,
    session_token: &str,
    date: &str,
) -> Result<String> {
    let host = url.host_str().ok_or("Upload URL has no host")?;
    let host = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let mut names = String::from("host;x-amz-content-sha256;x-amz-date");
    let mut headers =
        format!("host:{host}\nx-amz-content-sha256:UNSIGNED-PAYLOAD\nx-amz-date:{date}\n");
    let mut token_header = String::new();
    if !session_token.is_empty() {
        names.push_str(";x-amz-security-token");
        headers.push_str(&format!("x-amz-security-token:{session_token}\n"));
        token_header = format!("x-amz-security-token: {session_token}\r\n");
    }
    let canonical = format!(
        "PUT\n{}\n\n{headers}\n{names}\nUNSIGNED-PAYLOAD",
        url.path()
    );
    let day = &date[..8];
    let scope = format!("{day}/{region}/s3/aws4_request");
    let input = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&digest(None, canonical.as_bytes())?)
    );
    let mut key = digest(Some(format!("AWS4{secret}").as_bytes()), day.as_bytes())?;
    for part in [region, "s3", "aws4_request"] {
        key = digest(Some(&key), part.as_bytes())?;
    }
    let signature = hex(&digest(Some(&key), input.as_bytes())?);
    Ok(format!(
        "Content-Type: video/mp4\r\nHost: {host}\r\nx-amz-content-sha256: UNSIGNED-PAYLOAD\r\nx-amz-date: {date}\r\n{token_header}Authorization: AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={names}, Signature={signature}\r\n"
    ))
}

pub(crate) fn send(
    config: &UploadConfig,
    file: File,
    revision: &str,
    canceled: &AtomicBool,
) -> Result<UploadOutcome> {
    let stable = hex(&digest(None, revision.as_bytes())?);
    let key = format!("nexory-{stable}.mp4");
    match config.destination(&key)? {
        Destination::S3 {
            url,
            share,
            region,
            access,
            secret,
            session_token,
        } => {
            let t = unsafe { GetSystemTime() };
            let date = format!(
                "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
                t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
            );
            let headers = s3_headers(&url, region, access, secret, session_token, &date)?;
            Ok(
                match request(&url, "PUT", &headers, file, None, canceled)? {
                    Response::Accepted(_) => UploadOutcome::Linked(share.into()),
                    Response::Unknown(error) => UploadOutcome::Unknown(error),
                },
            )
        }
        Destination::Multipart {
            url: endpoint,
            authorization,
            field,
            response_path,
        } => {
            let mut id = [0; 16];
            unsafe {
                BCryptGenRandom(None, &mut id, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok()?;
            }
            let id = hex(&id);
            let stable = hex(&digest(None, format!("{endpoint}\0{revision}").as_bytes())?);
            let mut headers = format!(
                "Content-Type: multipart/form-data; boundary={id}\r\nIdempotency-Key: {stable}\r\n"
            );
            if !authorization.is_empty() {
                headers.push_str(&format!("Authorization: {authorization}\r\n"));
            }
            let before = format!(
                "--{id}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"nexory-{stable}.mp4\"\r\nContent-Type: video/mp4\r\n\r\n"
            );
            let body = request(
                &endpoint,
                "POST",
                &headers,
                file,
                Some((&before, &format!("\r\n--{id}--\r\n"))),
                canceled,
            )?;
            let body = match body {
                Response::Accepted(body) => body,
                Response::Unknown(error) => return Ok(UploadOutcome::Unknown(error)),
            };
            let parsed = body.and_then(|body| response_link(&body, response_path));
            Ok(match parsed {
                Ok(link) => UploadOutcome::Linked(link),
                Err(error) => UploadOutcome::AcceptedWithoutLink(error.to_string()),
            })
        }
    }
}

pub(crate) enum UploadOutcome {
    Linked(String),
    AcceptedWithoutLink(String),
    Unknown(String),
}

enum Response {
    Accepted(Result<Vec<u8>>),
    Unknown(String),
}

fn response_link(body: &[u8], path: &str) -> Result<String> {
    let parsed: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "Upload response was not valid JSON.")?;
    let link = path.split('.').try_fold(&parsed, |node, key| {
        node.get(key)
            .ok_or("The response is missing the configured link")
    })?;
    Ok(url(link.as_str().ok_or("The response link is not a string")?)?.into())
}

fn request(
    url: &Url,
    method: &str,
    headers: &str,
    file: File,
    multipart: Option<(&str, &str)>,
    canceled: &AtomicBool,
) -> Result<Response> {
    let started = Instant::now();
    let check = || -> Result<()> {
        if canceled.load(Relaxed) {
            Err("Upload canceled".into())
        } else if started.elapsed() >= Duration::from_secs(30 * 60) {
            Err("Upload timed out".into())
        } else {
            Ok(())
        }
    };
    check()?;
    let (before, after) = multipart.unwrap_or(("", ""));
    let size = file.metadata()?.len();
    if size == 0 {
        return Err("The clip is empty".into());
    }
    let length = u32::try_from(size + before.len() as u64 + after.len() as u64)
        .map_err(|_| "This uploader supports files under 4 GiB")?;
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let host = url.host_str().ok_or("Missing host")?;
    let port = url.port_or_known_default().ok_or("Missing port")?;
    let flags = WINHTTP_FLAG_ESCAPE_DISABLE
        | if url.scheme() == "https" {
            WINHTTP_FLAG_SECURE
        } else {
            WINHTTP_OPEN_REQUEST_FLAGS(0)
        };
    unsafe {
        let session = Internet::new(WinHttpOpen(
            w!("Nexory Clipping"),
            if url.scheme() == "http" {
                WINHTTP_ACCESS_TYPE_NO_PROXY
            } else {
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
            },
            None,
            None,
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 10_000, 15_000, 30_000, 30_000)?;
        let connection = Internet::new(WinHttpConnect(session.0, &HSTRING::from(host), port, 0))?;
        let request = Internet::new(WinHttpOpenRequest(
            connection.0,
            &HSTRING::from(method),
            &HSTRING::from(path),
            None,
            None,
            std::ptr::null(),
            flags,
        ))?;
        let disabled =
            WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(&disabled.to_ne_bytes()),
        )?;
        WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_RECEIVE_RESPONSE_TIMEOUT,
            Some(&30_000u32.to_ne_bytes()),
        )?;
        let headers: Vec<u16> = headers.encode_utf16().collect();
        check()?;
        WinHttpSendRequest(request.0, Some(&headers), None, 0, length, 0)?;
        let mut stream = before
            .as_bytes()
            .chain(file.take(size))
            .chain(after.as_bytes());
        let mut chunk = vec![0; 64 * 1024];
        let mut body_started = false;
        let status = (|| -> Result<u32> {
            let mut remaining = length as usize;
            while remaining > 0 {
                check()?;
                let count = remaining.min(chunk.len());
                stream.read_exact(&mut chunk[..count])?;
                check()?;
                let mut written = 0;
                // An interrupted write can send bytes even when WinHTTP returns an error.
                body_started = true;
                WinHttpWriteData(
                    request.0,
                    Some(chunk.as_ptr().cast()),
                    count as u32,
                    &mut written,
                )?;
                if written as usize != count {
                    return Err("Upload was interrupted".into());
                }
                remaining -= count;
            }
            check()?;
            WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
            let mut status = 0u32;
            let mut length = 4;
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                None,
                Some((&raw mut status).cast()),
                &mut length,
                std::ptr::null_mut(),
            )?;
            Ok(status)
        })();
        let status = match status {
            Ok(status) => status,
            Err(error) if body_started => return Ok(Response::Unknown(error.to_string())),
            Err(error) => return Err(error),
        };
        if matches!(status, 408 | 409 | 500..=599) {
            return Ok(Response::Unknown(format!(
                "Upload server returned HTTP {status}"
            )));
        }
        if !(200..300).contains(&status) {
            return Err(format!("Upload server returned HTTP {status}").into());
        }
        let mut body = Vec::new();
        if multipart.is_some() {
            loop {
                if let Err(error) = check() {
                    return Ok(Response::Accepted(Err(error)));
                }
                let mut read = 0;
                if let Err(error) = WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read,
                ) {
                    return Ok(Response::Accepted(Err(error.into())));
                }
                if read == 0 {
                    break;
                }
                if body.len() + read as usize > 1024 * 1024
                    || started.elapsed() > Duration::from_secs(30 * 60)
                {
                    return Ok(Response::Accepted(Err(
                        "Upload response exceeded its limit".into(),
                    )));
                }
                body.extend_from_slice(&chunk[..read as usize]);
            }
        }
        Ok(Response::Accepted(Ok(body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_round_trips_utf8_and_empty_credentials() {
        let plaintext = "upload-secret-å雪";
        let protected = protect_secret(plaintext).unwrap();
        let encoded = protected.strip_prefix("dpapi:").unwrap();
        assert!(!encoded.is_empty());
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        );
        assert_eq!(unprotect_secret(&protected).unwrap(), plaintext);
        assert_eq!(protect_secret("").unwrap(), "");
        assert_eq!(unprotect_secret("").unwrap(), "");
    }

    #[test]
    fn upload_file_protects_credentials_and_preserves_them_on_resave() {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-upload-dpapi", "json");
        let config: UploadConfig = serde_json::from_str(
            r#"{"provider":"s3","endpoint":"https://s3.example.test","bucket":"clips","region":"auto","access_key":"fixture-access","secret_key":"fixture-secret","session_token":"fixture-session","public_base":"https://public.example.test"}"#,
        )
        .unwrap();
        save_to(&path, config.clone(), &[]).unwrap();
        let mut settings = serde_json::to_value(&config).unwrap();
        for key in ["access_key", "secret_key", "session_token"] {
            settings[key] = "".into();
        }
        save_to(&path, serde_json::from_value(settings).unwrap(), &[]).unwrap();
        let raw = std::fs::read_to_string(&path);
        let loaded = load_from(&path);
        std::fs::remove_file(&path).unwrap();
        let raw = raw.unwrap();
        let stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
        for key in ["access_key", "secret_key", "session_token"] {
            assert!(stored[key].as_str().unwrap().starts_with("dpapi:"));
            assert!(!raw.contains(config.credential("s3", key).unwrap()));
        }
        assert_eq!(
            serde_json::to_value(loaded.unwrap()).unwrap(),
            serde_json::to_value(config).unwrap()
        );
    }

    #[test]
    fn manually_entered_plaintext_is_encrypted_on_first_load() {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-upload-manual", "json");
        std::fs::write(
            &path,
            r#"{"provider":"s3","endpoint":"https://s3.example.test","bucket":"clips","region":"auto","access_key":"manual-access","secret_key":"dpapi:00","public_base":"https://public.example.test"}"#.replace("dpapi:00", "manual-secret"),
        )
        .unwrap();
        let loaded = load_from(&path);
        let raw = std::fs::read_to_string(&path);
        let reloaded = load_from(&path);
        std::fs::remove_file(&path).unwrap();
        let (loaded, raw, reloaded) = (loaded.unwrap(), raw.unwrap(), reloaded.unwrap());
        assert_eq!(loaded.credential("s3", "access_key"), Some("manual-access"));
        assert_eq!(loaded.credential("s3", "secret_key"), Some("manual-secret"));
        assert!(!raw.contains("manual-access") && !raw.contains("manual-secret"));
        let stored: serde_json::Value = serde_json::from_str(&raw).unwrap();
        for key in ["access_key", "secret_key"] {
            let value = stored[key].as_str().unwrap();
            assert!(value.starts_with("dpapi:"));
            assert_eq!(
                unprotect_secret(value).unwrap(),
                loaded.credential("s3", key).unwrap()
            );
        }
        assert_eq!(stored["bucket"], "clips");
        assert_eq!(
            serde_json::to_value(reloaded).unwrap(),
            serde_json::to_value(loaded).unwrap()
        );
    }

    #[test]
    fn corrupt_dpapi_credentials_return_errors_without_echoing_input() {
        for stored in ["dpapi:", "dpapi:f", "dpapi:ff雪", "dpapi:abcdef0123"] {
            let error = unprotect_secret(stored).unwrap_err().to_string();
            assert!(error.contains("upload credential"));
            assert!(!error.contains(stored));
        }
    }

    #[test]
    fn template_protection_leaves_only_s3_destination_values_readable() {
        for is_s3 in [true, false] {
            let mut config = UploadConfig::Template {
                template: "fixture".into(),
                values: BTreeMap::from([
                    ("bucket".into(), "fixture-bucket".into()),
                    ("public_base".into(), "https://public.example.test".into()),
                    ("api_key".into(), "fixture-key".into()),
                ]),
                approval: String::new(),
            };
            let original = serde_json::to_value(&config).unwrap();
            config.transform_secrets(is_s3, protect_secret).unwrap();
            let stored = serde_json::to_value(&config).unwrap();
            assert!(
                stored["values"]["api_key"]
                    .as_str()
                    .unwrap()
                    .starts_with("dpapi:")
            );
            for key in ["bucket", "public_base"] {
                assert_eq!(stored["values"][key] == original["values"][key], is_s3);
            }
            config.transform_secrets(false, unprotect_secret).unwrap();
            assert_eq!(serde_json::to_value(config).unwrap(), original);
        }
    }

    #[test]
    fn dropped_upload_response_is_unknown_and_retry_uses_same_identity() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = format!("http://{}/upload", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut attempts = Vec::new();
            for _ in 0..2 {
                let deadline = Instant::now() + Duration::from_secs(5);
                listener.set_nonblocking(true).unwrap();
                let (stream, _) = loop {
                    match listener.accept() {
                        Ok(socket) => break socket,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("Mock upload never connected: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut wire = BufReader::new(stream);
                let mut key = None;
                let mut length = 0;
                let mut expect_continue = false;
                loop {
                    let mut line = String::new();
                    assert_ne!(wire.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    let Some((name, value)) = line.split_once(':') else {
                        continue;
                    };
                    match name.to_ascii_lowercase().as_str() {
                        "idempotency-key" => key = Some(value.trim().to_owned()),
                        "content-length" => length = value.trim().parse().unwrap(),
                        "expect" => {
                            expect_continue = value.trim().eq_ignore_ascii_case("100-continue")
                        }
                        _ => {}
                    }
                }
                if expect_continue {
                    wire.get_mut()
                        .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                        .unwrap();
                }
                let mut body = vec![0; length];
                wire.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let filename = body
                    .split_once("filename=\"")
                    .unwrap()
                    .1
                    .split('"')
                    .next()
                    .unwrap();
                assert!(body.contains("test-clip-payload"));
                attempts.push((key.unwrap(), filename.to_owned()));
                // Store the body locally, then disconnect without sending a response.
            }
            attempts
        });
        let clip =
            std::env::temp_dir().join(format!("nexory-upload-test-{}.mp4", std::process::id()));
        std::fs::write(&clip, b"test-clip-payload").unwrap();
        let config = UploadConfig::Http {
            endpoint,
            authorization: String::new(),
            field: "file".into(),
            response_path: "url".into(),
        };
        let canceled = AtomicBool::new(true);
        let canceled_before_post =
            send(&config, File::open(&clip).unwrap(), "same-clip", &canceled);
        assert_eq!(
            canceled_before_post.err().unwrap().to_string(),
            "Upload canceled"
        );
        canceled.store(false, Relaxed);
        let results: Vec<_> = (0..2)
            .map(|_| send(&config, File::open(&clip).unwrap(), "same-clip", &canceled))
            .collect();
        std::fs::remove_file(&clip).unwrap();
        for result in results {
            match result {
                Ok(UploadOutcome::Unknown(_)) => {}
                Ok(UploadOutcome::Linked(_) | UploadOutcome::AcceptedWithoutLink(_)) => {
                    panic!("Mock upload unexpectedly received a response");
                }
                Err(error) => panic!("Upload never reached the ambiguous state: {error}"),
            }
        }
        let attempts = server.join().unwrap();
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(attempts[0].0.len(), 64);
    }

    #[test]
    fn settings_payload_contains_only_credential_presence() {
        let cases = [
            r#"{"provider":"fivemanage","token":"sensitive-token"}"#,
            r#"{"provider":"http","endpoint":"https://example.test","authorization":"sensitive-auth","field":"file","response_path":"data.url"}"#,
            r#"{"provider":"r2","account_id":"abc","bucket":"clips","access_key":"sensitive-access","secret_key":"sensitive-secret","public_base":"https://example.test"}"#,
            r#"{"provider":"s3","endpoint":"https://example.test","bucket":"clips","region":"auto","access_key":"sensitive-access","secret_key":"sensitive-secret","session_token":"sensitive-session","public_base":"https://example.test"}"#,
            r#"{"provider":"template","template":"qbox-cdn","approval":"http:fixture-approval","values":{"apiKey":"sensitive-key","bucket":"sensitive-key-with-s3-name"}}"#,
        ];
        for raw in cases {
            let persisted: UploadConfig = serde_json::from_str(raw).unwrap();
            let (mut view, saved) = persisted.clone().settings_view(&BTreeMap::new());
            assert!(!saved.is_empty());
            assert!(!serde_json::to_string(&view).unwrap().contains("sensitive-"));
            view.keep_credentials(&persisted, &[]);
            assert_eq!(
                serde_json::to_value(view).unwrap(),
                serde_json::to_value(persisted).unwrap()
            );
        }
    }

    #[test]
    fn changing_destination_identity_drops_saved_secrets() {
        let saved_http = UploadConfig::Http {
            endpoint: "https://a.example.test/upload".into(),
            authorization: "Bearer secret".into(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        let mut same_origin_http = UploadConfig::Http {
            endpoint: "https://a.example.test:443/v2/upload".into(),
            authorization: String::new(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        same_origin_http.keep_credentials(&saved_http, &[]);
        assert_eq!(
            same_origin_http.credential("http", "authorization"),
            Some("Bearer secret")
        );

        let mut moved_http = UploadConfig::Http {
            endpoint: "https://b.example.test/upload".into(),
            authorization: String::new(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        moved_http.keep_credentials(&saved_http, &[]);
        assert_eq!(moved_http.credential("http", "authorization"), Some(""));

        let saved_s3 = UploadConfig::S3 {
            endpoint: "https://s3-a.example.test".into(),
            bucket: "clips".into(),
            region: "auto".into(),
            access_key: "acc".into(),
            secret_key: "sec".into(),
            public_base: "https://cdn.example.test".into(),
            session_token: "tok".into(),
            addressing: Addressing::Path,
        };
        let mut moved_s3 = UploadConfig::S3 {
            endpoint: "https://s3-b.example.test".into(),
            bucket: "clips".into(),
            region: "auto".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
            session_token: String::new(),
            addressing: Addressing::Path,
        };
        moved_s3.keep_credentials(&saved_s3, &[]);
        assert_eq!(moved_s3.credential("s3", "access_key"), Some(""));
        assert_eq!(moved_s3.credential("s3", "secret_key"), Some(""));
        assert_eq!(moved_s3.credential("s3", "session_token"), Some(""));

        let saved_r2 = UploadConfig::R2 {
            account_id: "0123456789abcdef0123456789abcdef".into(),
            bucket: "clips".into(),
            access_key: "acc".into(),
            secret_key: "sec".into(),
            public_base: "https://cdn.example.test".into(),
        };
        let mut moved_r2 = UploadConfig::R2 {
            account_id: "fedcba9876543210fedcba9876543210".into(),
            bucket: "clips".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
        };
        moved_r2.keep_credentials(&saved_r2, &[]);
        assert_eq!(moved_r2.credential("r2", "access_key"), Some(""));
        assert_eq!(moved_r2.credential("r2", "secret_key"), Some(""));

        // Virtual-hosted S3: changing bucket or switching Path <-> VirtualHosted drops secrets.
        let saved_vh_s3 = UploadConfig::S3 {
            endpoint: "https://s3.example.test".into(),
            bucket: "bucket-a".into(),
            region: "auto".into(),
            access_key: "acc".into(),
            secret_key: "sec".into(),
            public_base: "https://cdn.example.test".into(),
            session_token: "tok".into(),
            addressing: Addressing::VirtualHosted,
        };
        let mut moved_vh_bucket = UploadConfig::S3 {
            endpoint: "https://s3.example.test".into(),
            bucket: "bucket-b".into(),
            region: "auto".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
            session_token: String::new(),
            addressing: Addressing::VirtualHosted,
        };
        moved_vh_bucket.keep_credentials(&saved_vh_s3, &[]);
        assert_eq!(moved_vh_bucket.credential("s3", "access_key"), Some(""));
        assert_eq!(moved_vh_bucket.credential("s3", "secret_key"), Some(""));
        assert_eq!(moved_vh_bucket.credential("s3", "session_token"), Some(""));

        let mut switched_to_path = UploadConfig::S3 {
            endpoint: "https://s3.example.test".into(),
            bucket: "bucket-a".into(),
            region: "auto".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
            session_token: String::new(),
            addressing: Addressing::Path,
        };
        switched_to_path.keep_credentials(&saved_vh_s3, &[]);
        assert_eq!(switched_to_path.credential("s3", "access_key"), Some(""));
        assert_eq!(switched_to_path.credential("s3", "secret_key"), Some(""));
        assert_eq!(switched_to_path.credential("s3", "session_token"), Some(""));

        let mut switched_to_vh = UploadConfig::S3 {
            endpoint: "https://s3-a.example.test".into(),
            bucket: "clips".into(),
            region: "auto".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
            session_token: String::new(),
            addressing: Addressing::VirtualHosted,
        };
        switched_to_vh.keep_credentials(&saved_s3, &[]);
        assert_eq!(switched_to_vh.credential("s3", "access_key"), Some(""));
        assert_eq!(switched_to_vh.credential("s3", "secret_key"), Some(""));
        assert_eq!(switched_to_vh.credential("s3", "session_token"), Some(""));

        // Template: changed or empty approval drops all saved secrets.
        let saved_http_tpl = UploadConfig::Template {
            template: "custom-http".into(),
            values: BTreeMap::from([("apiKey".into(), "secret-key".into())]),
            approval: "http:hash-a".into(),
        };
        let mut changed_approval_tpl = UploadConfig::Template {
            template: "custom-http".into(),
            values: BTreeMap::new(),
            approval: "http:hash-b".into(),
        };
        changed_approval_tpl.keep_credentials(&saved_http_tpl, &[]);
        assert_eq!(
            changed_approval_tpl.credential("template:custom-http", "apiKey"),
            None
        );

        let saved_empty_approval_tpl = UploadConfig::Template {
            template: "custom-http".into(),
            values: BTreeMap::from([("apiKey".into(), "secret-key".into())]),
            approval: String::new(),
        };
        let mut next_empty_approval_tpl = UploadConfig::Template {
            template: "custom-http".into(),
            values: BTreeMap::new(),
            approval: String::new(),
        };
        next_empty_approval_tpl.keep_credentials(&saved_empty_approval_tpl, &[]);
        assert_eq!(
            next_empty_approval_tpl.credential("template:custom-http", "apiKey"),
            None
        );

        // S3 template: changing bucket drops all saved secrets even with matching approval.
        let saved_s3_tpl = UploadConfig::Template {
            template: "my-s3".into(),
            values: BTreeMap::from([
                ("bucket".into(), "bucket-a".into()),
                ("access_key".into(), "acc".into()),
                ("secret_key".into(), "sec".into()),
                ("session_token".into(), "tok".into()),
            ]),
            approval: "s3:samehash".into(),
        };
        let mut changed_bucket_s3_tpl = UploadConfig::Template {
            template: "my-s3".into(),
            values: BTreeMap::from([("bucket".into(), "bucket-b".into())]),
            approval: "s3:samehash".into(),
        };
        changed_bucket_s3_tpl.keep_credentials(&saved_s3_tpl, &[]);
        assert_eq!(
            changed_bucket_s3_tpl.credential("template:my-s3", "access_key"),
            None
        );
        assert_eq!(
            changed_bucket_s3_tpl.credential("template:my-s3", "secret_key"),
            None
        );
        assert_eq!(
            changed_bucket_s3_tpl.credential("template:my-s3", "session_token"),
            None
        );
    }

    #[test]
    fn clear_list_clears_optional_secrets_and_never_restores_s3_template_public_fields() {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-upload-clear", "json");
        let saved_http = UploadConfig::Http {
            endpoint: "https://a.example.test/upload".into(),
            authorization: "Bearer secret".into(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        save_to(&path, saved_http, &[]).unwrap();
        let cleared_http = UploadConfig::Http {
            endpoint: "https://a.example.test/upload".into(),
            authorization: String::new(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        save_to(&path, cleared_http, &["authorization".into()]).unwrap();
        assert_eq!(
            load_from(&path)
                .unwrap()
                .credential("http", "authorization"),
            Some("")
        );

        let saved_s3 = UploadConfig::S3 {
            endpoint: "https://s3.example.test".into(),
            bucket: "clips".into(),
            region: "auto".into(),
            access_key: "acc".into(),
            secret_key: "sec".into(),
            public_base: "https://cdn.example.test".into(),
            session_token: "tok".into(),
            addressing: Addressing::Path,
        };
        save_to(&path, saved_s3, &[]).unwrap();
        let cleared_s3 = UploadConfig::S3 {
            endpoint: "https://s3.example.test".into(),
            bucket: "clips".into(),
            region: "auto".into(),
            access_key: String::new(),
            secret_key: String::new(),
            public_base: "https://cdn.example.test".into(),
            session_token: String::new(),
            addressing: Addressing::Path,
        };
        save_to(&path, cleared_s3, &["session_token".into()]).unwrap();
        let loaded_s3 = load_from(&path).unwrap();
        assert_eq!(loaded_s3.credential("s3", "access_key"), Some("acc"));
        assert_eq!(loaded_s3.credential("s3", "secret_key"), Some("sec"));
        assert_eq!(loaded_s3.credential("s3", "session_token"), Some(""));
        std::fs::remove_file(&path).unwrap();

        let saved_tpl = UploadConfig::Template {
            template: "my-s3".into(),
            values: BTreeMap::from([
                ("bucket".into(), "clips".into()),
                ("public_base".into(), "https://old.example.test".into()),
                ("access_key".into(), "acc".into()),
                ("session_token".into(), "tok".into()),
            ]),
            approval: "s3:samehash".into(),
        };
        let mut next_tpl = UploadConfig::Template {
            template: "my-s3".into(),
            values: BTreeMap::from([("bucket".into(), "clips".into())]),
            approval: "s3:samehash".into(),
        };
        next_tpl.keep_credentials(&saved_tpl, &["session_token".into()]);
        assert_eq!(
            next_tpl.credential("template:my-s3", "access_key"),
            Some("acc")
        );
        assert_eq!(next_tpl.credential("template:my-s3", "session_token"), None);
        assert_eq!(
            next_tpl.credential("template:my-s3", "bucket"),
            Some("clips")
        );
        assert_eq!(next_tpl.credential("template:my-s3", "public_base"), None);
    }

    #[test]
    fn corrupt_upload_file_fails_save_unless_disabling_or_missing() {
        let path = nexory_core::unique_path(&std::env::temp_dir(), "nexory-upload-corrupt", "json");
        let http = UploadConfig::Http {
            endpoint: "https://a.example.test/upload".into(),
            authorization: String::new(),
            field: "file".into(),
            response_path: "data.url".into(),
        };
        // NotFound succeeds.
        save_to(&path, http.clone(), &[]).unwrap();

        // Corrupt JSON fails save_to and preserves file contents.
        std::fs::write(&path, b"{corrupt json").unwrap();
        assert!(save_to(&path, http, &[]).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{corrupt json");

        // Saving Disabled succeeds even when uploads.json is corrupt.
        save_to(&path, UploadConfig::Disabled, &[]).unwrap();
        assert!(matches!(load_from(&path).unwrap(), UploadConfig::Disabled));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn explicit_reveal_only_returns_the_requested_provider_field() {
        let config = UploadConfig::Fivemanage {
            token: "fixture".into(),
        };
        assert_eq!(config.credential("fivemanage", "token"), Some("fixture"));
        assert_eq!(config.credential("r2", "token"), None);
        assert_eq!(config.credential("fivemanage", "secret_key"), None);
    }

    #[test]
    fn virtual_hosted_s3_signs_against_the_bucket_host() {
        let config: UploadConfig = serde_json::from_str(r#"{"provider":"s3","endpoint":"https://s3.example.test","bucket":"clips","region":"auto","access_key":"access","secret_key":"secret","public_base":"https://public.example.test","addressing":"virtual-hosted"}"#).unwrap();
        let Destination::S3 { url, share, .. } = config.destination("clip.mp4").unwrap() else {
            panic!()
        };
        assert_eq!(url.as_str(), "https://clips.s3.example.test/clip.mp4");
        assert_eq!(share.as_str(), "https://public.example.test/clip.mp4");
    }

    #[test]
    fn accepted_response_can_be_reported_without_a_usable_link() {
        assert!(response_link(br#"{"ok":true}"#, "data.url").is_err());
        assert!(response_link(br#"{"data":{"url":"file:///clip.mp4"}}"#, "data.url").is_err());
        assert_eq!(
            response_link(
                br#"{"data":{"url":"https://example.test/clip.mp4"}}"#,
                "data.url"
            )
            .unwrap(),
            "https://example.test/clip.mp4"
        );
    }

    #[test]
    fn signs_s3_put_with_a_nondefault_port() {
        let headers = s3_headers(
            &url("https://bucket.example.com:444/clips/test.mp4").unwrap(),
            "auto",
            "example-access",
            "example-secret",
            "",
            "20261113T120000Z",
        )
        .unwrap();
        assert!(headers.contains("Host: bucket.example.com:444\r\n"));
        assert!(headers.ends_with(
            "Signature=efda28360c41848166ae819ac53bb034465d0653eb2d8019378deba7bf3d437a\r\n"
        ));
    }

    #[test]
    fn production_endpoints_reject_local_and_private_hosts() {
        for bad in [
            "http://127.0.0.1/upload",
            "http://[::1]/upload",
            "https://127.0.0.1/upload",
            "https://127.1.2.3/upload",
            "https://[::1]/upload",
            "https://[::ffff:10.0.0.1]/upload",
            "https://169.254.169.254/latest",
            "https://10.0.0.1/upload",
            "https://172.16.4.2/upload",
            "https://192.168.1.10/upload",
            "https://0.0.0.0/upload",
            "https://[::]/upload",
            "https://[fd00::1]/upload",
            "https://[fe80::1]/upload",
            "https://localhost/upload",
            "https://LOCALHOST./upload",
            "https://app.localhost/upload",
            "https://0x7f000001/upload",
        ] {
            assert!(validate_production_endpoint(bad).is_err(), "{bad}");
        }
        for good in [
            "https://uploads.example.com/api/upload",
            "https://172.32.0.1/upload",
            "https://8.8.8.8/upload",
        ] {
            assert!(validate_production_endpoint(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn rejects_insecure_endpoints_and_injected_headers() {
        assert!(url("http://example.com/upload").is_err());
        assert!(url("https://user@example.com/upload").is_err());
        assert!(!header("Bearer example\r\nAnother: header"));
    }
}
