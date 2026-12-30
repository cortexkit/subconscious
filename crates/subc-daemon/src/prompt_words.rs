//! Select the wording for an OS authentication window, without changing the question elsewhere.

use cortexkit_causes::{CauseList, Phrase, Text, Value};

const ENGLISH: &str = "en";
// Add a language only after its authorization wording has been reviewed.
const ENABLED_LANGUAGES: &[&str] = &[ENGLISH];

/// A checked catalog supplied by the program that embeds the daemon.
pub trait PromptWords: std::fmt::Debug + Send + Sync + 'static {
    /// The catalog's language tag for a system locale, if the catalog knows it.
    fn language(&self, locale: &str) -> Option<&'static str>;

    /// Read an exact phrase. Return `None` if the language, phrase or facts cannot be read as given.
    fn render(
        &self,
        phrase: &Phrase,
        owner: &str,
        language: &str,
        form: PromptForm,
    ) -> Option<String>;
}

/// The role the words play in the operating system's window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptForm {
    /// Continues the system's own sentence on macOS.
    Reason,
    /// A standalone question on Windows and Linux.
    Question,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct NativeWords {
    pub(crate) phrase: Option<Phrase>,
    /// A sentence of the service after a module's phrase.
    pub(crate) note: Option<Phrase>,
    /// The native fallback can name a third-party module first without changing the audit or review.
    pub(crate) fallback: Option<String>,
}

pub(crate) fn service_phrase(code: &str) -> Option<Phrase> {
    service_catalog()?
        .phrases
        .iter()
        .find(|phrase| phrase.code == code)
        .map(|_| Phrase::new(code).with_module("subc"))
}

pub(crate) fn service_catalog() -> Option<&'static CauseList> {
    static CATALOG: std::sync::OnceLock<Option<CauseList>> = std::sync::OnceLock::new();
    CATALOG
        .get_or_init(|| CauseList::parse(crate::CAUSES_JSON).ok())
        .as_ref()
}

/// Verify that the display-only facts reproduce the same English reason on every OS.
pub(crate) fn module_phrase(
    catalog: &dyn PromptWords,
    owner: &str,
    summary: &str,
    raw: &serde_json::Value,
) -> Option<Phrase> {
    if let Ok(Text::Phrase(phrase)) = Text::from_json(raw) {
        if phrase
            .module
            .as_deref()
            .is_none_or(|module| module == owner)
            && phrase.values.values().all(safe_value)
            && catalog
                .render(&phrase, owner, ENGLISH, PromptForm::Reason)
                .is_some_and(|text| straight_quotes(&text) == straight_quotes(summary))
        {
            return Some(phrase.with_module(owner));
        }
    }
    tracing::warn!(target: "subc_daemon::operator_confirm", module_id = owner,
        "operator confirmation words could not be matched to the English summary");
    None
}

/// The catalog writes curly quotes, and a module may write straight ones in the same sentence.
fn straight_quotes(text: &str) -> String {
    text.replace(['“', '”'], "\"").replace(['‘', '’'], "'")
}

fn safe_value(value: &Value) -> bool {
    use icu_properties::{props::DefaultIgnorableCodePoint, CodePointSetData};

    let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    let safe = |text: &str| {
        !text.chars().any(|c| {
            subc_config::safety_line_forbidden(c) || ignorable.contains(c) || c == '\u{2800}'
        })
    };
    match value {
        Value::Thing { id, name } => safe(id) && name.as_deref().is_none_or(safe),
        Value::String(text) | Value::Money { currency: text, .. } => safe(text),
        Value::Names { names: values, .. }
        | Value::Choices {
            choices: values, ..
        } => values.iter().all(|text| safe(text)),
        Value::Quote { text, from } => safe(text) && from.as_deref().is_none_or(safe),
        Value::Integer(_) => true,
        _ => false,
    }
}

pub(crate) fn presence_words(phrase: Option<&Phrase>, owner: &str) -> Option<serde_json::Value> {
    let phrase = phrase?.clone().with_module(owner);
    let bytes = serde_json::to_vec(&phrase).ok()?;
    if bytes.len() > subc_protocol::session::MAX_PRESENCE_WORDS_BYTES {
        tracing::warn!(target: "subc_daemon::operator_confirm", module_id = owner,
            "operator confirmation words exceeded the paired-device limit");
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub(crate) enum WindowText<'a> {
    Legacy(&'a str),
    Catalog(String),
}

/// Put a sentence of the service after a module's question, which may end without a full stop.
pub(crate) fn with_note(question: &str, note: &str) -> String {
    let ended = question
        .trim_end_matches(['"', '\'', '”', '’', ')'])
        .ends_with(['.', '?', '!', '…']);
    format!("{question}{} {note}", if ended { "" } else { "." })
}

pub(crate) fn window_text<'a>(
    catalog: &dyn PromptWords,
    owner: &str,
    words: &NativeWords,
    fallback: &'a str,
) -> WindowText<'a> {
    if words.phrase.is_none() {
        return WindowText::Legacy(fallback);
    };
    let language = enabled_language(catalog, &system_languages(), ENABLED_LANGUAGES);
    render_window(
        catalog,
        owner,
        words,
        fallback,
        language,
        window_form(std::env::consts::OS),
    )
}

fn window_form(os: &str) -> PromptForm {
    if os == "macos" {
        PromptForm::Reason
    } else {
        PromptForm::Question
    }
}

fn render_window<'a>(
    catalog: &dyn PromptWords,
    owner: &str,
    words: &NativeWords,
    fallback: &'a str,
    language: &str,
    form: PromptForm,
) -> WindowText<'a> {
    match words
        .phrase
        .as_ref()
        .and_then(|phrase| catalog.render(phrase, owner, language, form))
        .and_then(|text| {
            let Some(note) = &words.note else {
                return Some(text);
            };
            let note = catalog.render(note, "subc", language, form)?;
            // macOS puts a full stop of its own after the reason.
            let note = match form {
                PromptForm::Reason => note.strip_suffix('.').unwrap_or(&note),
                PromptForm::Question => &note,
            };
            Some(with_note(&text, note))
        })
        .filter(|text| fits_window(text))
    {
        Some(text) => WindowText::Catalog(text),
        None => WindowText::Legacy(fallback),
    }
}

fn enabled_language(
    catalog: &dyn PromptWords,
    locales: &[String],
    enabled: &[&str],
) -> &'static str {
    locales
        .iter()
        .find_map(|locale| catalog.language(locale))
        .filter(|language| enabled.contains(language))
        .unwrap_or(ENGLISH)
}

fn fits_window(text: &str) -> bool {
    // Keep the compact prompt's existing budget. Windows measures its native string in UTF-16.
    let len = if cfg!(windows) {
        text.encode_utf16().count()
    } else {
        text.chars().count()
    };
    (1..=200).contains(&len) && !text.contains('\0') && unchanged_by_window(text)
}

#[cfg(target_os = "linux")]
fn unchanged_by_window(text: &str) -> bool {
    subc_presence::polkit::shown_text(text) == text
}

#[cfg(not(target_os = "linux"))]
fn unchanged_by_window(_: &str) -> bool {
    true
}

#[cfg(any(target_os = "macos", windows))]
fn system_languages() -> Vec<String> {
    subc_presence::system_languages()
}

#[cfg(target_os = "linux")]
fn system_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .into_iter()
        .collect()
}

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
fn system_languages() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug)]
    pub(crate) struct Catalog;

    impl PromptWords for Catalog {
        fn language(&self, locale: &str) -> Option<&'static str> {
            match locale {
                "de-AT" => Some("de"),
                "tr-TR" => Some("tr"),
                "en" => Some("en"),
                _ => None,
            }
        }

        fn render(
            &self,
            phrase: &Phrase,
            _: &str,
            language: &str,
            form: PromptForm,
        ) -> Option<String> {
            match (phrase.code.as_str(), language, form) {
                ("oversize", _, _) => Some("x".repeat(201)),
                ("note_empty", "en", _) => Some("It is empty then.".into()),
                ("ask_pair", "en", _) => Some("Pair “Ada’s phone”?".into()),
                ("ask_reset_cache", "en", PromptForm::Reason) => Some("reset the cache".into()),
                ("ask_reset_cache", "en", PromptForm::Question) => Some("Reset the cache?".into()),
                ("ask_reset_cache", "de", PromptForm::Question) => Some("Den Cache leeren?".into()),
                _ => None,
            }
        }
    }

    fn words(phrase: Option<Phrase>) -> NativeWords {
        NativeWords {
            phrase,
            ..Default::default()
        }
    }

    #[test]
    fn prompt_words_put_the_services_sentence_after_the_modules_question() {
        let mut both = words(Some(Phrase::new("ask_reset_cache")));
        both.note = Some(Phrase::new("note_empty"));
        let show = |words: &NativeWords, form| match render_window(
            &Catalog, "fixture", words, "", "en", form,
        ) {
            WindowText::Catalog(text) => Some(text),
            WindowText::Legacy(_) => None,
        };
        assert_eq!(
            show(&both, PromptForm::Question).unwrap(),
            "Reset the cache? It is empty then."
        );
        assert_eq!(
            show(&both, PromptForm::Reason).unwrap(),
            "reset the cache. It is empty then"
        );
        // A sentence that can't be shown is never left out.
        both.note = Some(Phrase::new("unknown"));
        assert_eq!(show(&both, PromptForm::Question), None);
        both.note = Some(Phrase::new("oversize"));
        assert_eq!(show(&both, PromptForm::Question), None);
        assert_eq!(with_note("Use “Desk.”", "Next."), "Use “Desk.” Next.");
    }

    #[test]
    fn prompt_words_switch_languages_without_enabling_them_in_production() {
        assert_eq!(ENABLED_LANGUAGES, ["en"]);
        let locales = ["zz".into(), "de-AT".into(), "tr-TR".into()];
        let phrase = Phrase::new("ask_reset_cache");
        let show = |os, enabled| {
            render_window(
                &Catalog,
                "fixture",
                &words(Some(phrase.clone())),
                "legacy",
                enabled_language(&Catalog, &locales, enabled),
                window_form(os),
            )
        };
        assert!(
            matches!(show("linux", &["en", "de"]), WindowText::Catalog(text) if text == "Den Cache leeren?")
        );
        assert!(
            matches!(show("windows", &["en", "tr"]), WindowText::Catalog(text) if text == "Reset the cache?")
        );
        assert!(
            matches!(show("macos", ENABLED_LANGUAGES), WindowText::Catalog(text) if text == "reset the cache")
        );
    }

    #[test]
    fn prompt_words_match_only_the_english_reason_and_keep_unusable_words_out() {
        let raw = json!({"code":"ask_reset_cache"});
        let validate = |summary: &str, raw: &serde_json::Value| {
            module_phrase(&Catalog, "fixture", summary, raw)
        };
        assert_eq!(
            validate("reset the cache", &raw).unwrap().module.as_deref(),
            Some("fixture")
        );
        // The catalog's curly quotes and a module's straight ones are the same words.
        assert!(validate("Pair \"Ada's phone\"?", &json!({"code":"ask_pair"})).is_some());
        for summary in ["reset the caches", "Reset the cache?"] {
            assert!(validate(summary, &raw).is_none(), "{summary}");
        }
        for bad in [
            json!("ask_reset_cache"),
            json!({"code":"unknown"}),
            json!({"code":"ask_reset_cache", "module":"subc"}),
            json!({"code":"ask_reset_cache", "values":{"name":"one\ntwo"}}),
            json!({"code":"ask_reset_cache", "values":{"name":"one\u{200b}two"}}),
        ] {
            assert!(validate("reset the cache", &bad).is_none(), "{bad}");
        }
        for phrase in [
            None,
            Some(Phrase::new("unknown")),
            Some(Phrase::new("oversize")),
        ] {
            assert!(matches!(
                render_window(
                    &Catalog,
                    "fixture",
                    &words(phrase),
                    "legacy",
                    "en",
                    PromptForm::Question
                ),
                WindowText::Legacy("legacy")
            ));
        }
    }

    #[test]
    fn prompt_words_paired_payload_has_a_daemon_supplied_owner_and_a_byte_limit() {
        let phrase = Phrase::new("ask_reset_cache").with_module("claimed");
        let words = presence_words(Some(&phrase), "fixture").unwrap();
        assert_eq!(words, json!({"code":"ask_reset_cache", "module":"fixture"}));
        let framed = serde_json::to_vec(
            &phrase
                .clone()
                .with_module("fixture")
                .with_value("name", Value::name("")),
        )
        .unwrap()
        .len();
        let budget = subc_protocol::session::MAX_PRESENCE_WORDS_BYTES - framed;
        let sized = |n| {
            phrase
                .clone()
                .with_value("name", Value::name("x".repeat(n)))
        };
        assert!(presence_words(Some(&sized(budget)), "fixture").is_some());
        assert!(presence_words(Some(&sized(budget + 1)), "fixture").is_none());
    }
}
