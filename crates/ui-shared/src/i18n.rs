//! Localized interface text: the bundled English and Swedish packs, plus packs from the
//! installation's `languages/` folder, which add locales or replace bundled ones.

use std::collections::{BTreeMap, HashMap};

use gpui_kit::{App, Global, SharedString};
use nexory_service::LanguagePack;

const EN: &str = include_str!("../../../assets/languages/EN.json");
const SV: &str = include_str!("../../../assets/languages/SV.json");

#[derive(serde::Deserialize)]
struct PackFile {
    messages: BTreeMap<String, String>,
}

enum PackSource {
    /// Bundled JSON parsed lazily on first selection to keep idle RAM low.
    Bundled(&'static str),
    Loaded(BTreeMap<String, SharedString>),
}

struct Pack {
    name: String,
    source: PackSource,
}

impl Pack {
    fn messages(&mut self) -> &BTreeMap<String, SharedString> {
        if let PackSource::Bundled(json) = self.source {
            self.source = PackSource::Loaded(bundled_messages(json));
        }
        match &self.source {
            PackSource::Loaded(messages) => messages,
            PackSource::Bundled(_) => unreachable!(),
        }
    }
}

/// The loaded packs and the active locale. Installed as a GPUI global.
pub struct Language {
    packs: BTreeMap<String, Pack>,
    /// Pre-merged active locale + English fallback for O(1), zero-allocation lookups.
    resolved: HashMap<String, SharedString>,
    locale: String,
}

impl Global for Language {}

impl Default for Language {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl Language {
    /// The bundled packs, with `installed` packs added on top. English stays active until
    /// [`Language::apply`] picks a preference.
    pub fn new(installed: Vec<LanguagePack>) -> Self {
        let mut packs = BTreeMap::new();
        packs.insert(
            "sv".to_string(),
            Pack {
                name: "Svenska".to_owned(),
                source: PackSource::Bundled(SV),
            },
        );
        for pack in installed {
            if let Some(locale) = canonical(&pack.locale).filter(|locale| locale != "auto") {
                packs.insert(
                    locale,
                    Pack {
                        name: pack.name,
                        source: PackSource::Loaded(
                            pack.messages
                                .into_iter()
                                .map(|(k, v)| (k, SharedString::from(v)))
                                .collect(),
                        ),
                    },
                );
            }
        }
        packs.entry("en".into()).or_insert_with(|| Pack {
            name: "English".to_owned(),
            source: PackSource::Bundled(EN),
        });
        let mut language = Self {
            packs,
            resolved: HashMap::new(),
            locale: "en".into(),
        };
        language.rebuild_resolved();
        language
    }

    fn rebuild_resolved(&mut self) {
        self.resolved.clear();
        if let Some(en) = self.packs.get_mut("en") {
            let messages = en.messages();
            self.resolved.reserve(messages.len());
            for (k, v) in messages {
                self.resolved.insert(k.clone(), v.clone());
            }
        }
        if self.locale != "en"
            && let Some(active) = self.packs.get_mut(&self.locale)
        {
            for (k, v) in active.messages() {
                self.resolved.insert(k.clone(), v.clone());
            }
        }
    }

    /// Activates `preference` (a locale or `"auto"`). `auto` follows `system`, the user's
    /// preferred locales in order. Unknown locales fall back to English.
    pub fn apply(&mut self, preference: &str, system: &[String]) {
        let locale = if preference.is_empty() || preference == "auto" {
            system.iter().find_map(|preferred| {
                let exact = canonical(preferred)?;
                let base = exact.split('-').next()?.to_string();
                [exact, base.clone()]
                    .into_iter()
                    .chain(self.packs.keys().cloned())
                    .find(|candidate| {
                        self.packs.contains_key(candidate)
                            && candidate.split('-').next() == Some(base.as_str())
                    })
            })
        } else {
            canonical(preference)
        };
        let next = locale
            .filter(|locale| self.packs.contains_key(locale))
            .unwrap_or_else(|| "en".into());
        if next != self.locale || self.resolved.is_empty() {
            self.locale = next;
            self.rebuild_resolved();
        }
    }

    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// `(locale, display name)` for every pack, sorted by name.
    pub fn options(&self) -> Vec<(String, String)> {
        let mut options: Vec<_> = self
            .packs
            .iter()
            .map(|(locale, pack)| (locale.clone(), pack.name.clone()))
            .collect();
        options.sort_by(|a, b| a.1.cmp(&b.1));
        options
    }

    /// The message for `key` in the active locale, then English, then the key itself, with
    /// each `{name}` replaced from `values`. Unknown placeholders are kept.
    pub fn t(&self, key: &str, values: &[(&str, &str)]) -> String {
        let message = self.resolved.get(key).map_or(key, |shared| shared.as_ref());
        if values.is_empty() {
            message.to_owned()
        } else {
            interpolate(message, values)
        }
    }

    /// Zero-allocation shared translation lookup for static keys without placeholders.
    pub fn t_shared(&self, key: &str) -> SharedString {
        self.resolved
            .get(key)
            .cloned()
            .unwrap_or_else(|| SharedString::from(key.to_owned()))
    }
}

/// Translates `key` with the global [`Language`].
pub fn t(cx: &App, key: &str) -> String {
    cx.global::<Language>().t(key, &[])
}

/// Zero-allocation translation lookup returning a [`SharedString`].
pub fn ts(cx: &App, key: &str) -> SharedString {
    cx.global::<Language>().t_shared(key)
}

/// Translates `key` with the global [`Language`], filling `{name}` placeholders.
pub fn t_with(cx: &App, key: &str, values: &[(&str, &str)]) -> String {
    cx.global::<Language>().t(key, values)
}

fn bundled_messages(json: &str) -> BTreeMap<String, SharedString> {
    let file: PackFile = serde_json::from_str(json).expect("bundled language pack is valid JSON");
    file.messages
        .into_iter()
        .map(|(k, v)| (k, SharedString::from(v)))
        .collect()
}

fn interpolate(message: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let name_len = after
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        let name = &after[..name_len];
        match values.iter().find(|(key, _)| *key == name) {
            Some((_, value)) if !name.is_empty() && after[name_len..].starts_with('}') => {
                out.push_str(value);
                rest = &after[name_len + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Lower-case BCP 47 form (`sv_SE.UTF-8` → `sv-se`), or `None` if it is not a locale tag.
fn canonical(locale: &str) -> Option<String> {
    let tag = locale.split(['.', '@']).next()?.replace('_', "-");
    let valid = !tag.is_empty()
        && tag.split('-').all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        });
    valid.then(|| tag.to_ascii_lowercase())
}

/// The user's preferred UI locales: the Windows display language, then `LANG`.
pub fn system_locales() -> Vec<String> {
    use windows::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};

    let mut locales = Vec::new();
    let mut name = [0u16; 85];
    // SAFETY: `name` is a writable buffer whose length is passed with it.
    let len =
        unsafe { LCIDToLocaleName(u32::from(GetUserDefaultUILanguage()), Some(&mut name), 0) };
    if len > 1 {
        locales.push(String::from_utf16_lossy(&name[..len as usize - 1]));
    }
    if let Ok(lang) = std::env::var("LANG") {
        locales.push(lang);
    }
    locales
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(json: &str) -> Vec<String> {
        bundled_messages(json).into_keys().collect()
    }

    #[test]
    fn bundled_packs_have_identical_keys() {
        let (english, swedish) = (keys(EN), keys(SV));
        assert_eq!(english.len(), 461);
        assert_eq!(english, swedish);
    }

    #[test]
    fn placeholders_are_filled_and_unknown_ones_kept() {
        let language = Language::default();
        assert_eq!(
            language.t("delete_many", &[("count", "3")]),
            "Delete 3 items?"
        );
        assert_eq!(language.t("delete_many", &[]), "Delete {count} items?");
        assert_eq!(interpolate("{a}{b} {", &[("a", "1")]), "1{b} {");
        assert_eq!(interpolate("{}", &[("", "x")]), "{}");
    }

    #[test]
    fn missing_keys_fall_back_to_english_then_the_key() {
        let mut language = Language::new(vec![LanguagePack {
            locale: "de".into(),
            name: "Deutsch".into(),
            messages: BTreeMap::from([("save".into(), "Speichern".into())]),
        }]);
        language.apply("de", &[]);
        assert_eq!(language.locale(), "de");
        assert_eq!(language.t("save", &[]), "Speichern");
        assert_eq!(language.t("cancel", &[]), "Cancel");
        assert_eq!(language.t("no_such_key", &[]), "no_such_key");
    }

    #[test]
    fn auto_matches_the_system_locale_by_language() {
        let mut language = Language::default();
        language.apply("auto", &["sv-FI".into()]);
        assert_eq!(language.locale(), "sv");
        assert_eq!(language.t("save", &[]), "Spara");
        language.apply("auto", &["fr-FR".into(), "sv_SE.UTF-8".into()]);
        assert_eq!(language.locale(), "sv");
        language.apply("auto", &["fr-FR".into()]);
        assert_eq!(language.locale(), "en");
        language.apply("xx", &[]);
        assert_eq!(language.locale(), "en");
        assert!(
            language
                .options()
                .iter()
                .any(|(locale, name)| locale == "sv" && name == "Svenska")
        );
    }
}
