//! The language every page starts with: `OBSCURA_LANG`, or `en-US`.

use std::sync::OnceLock;

pub const FALLBACK_LOCALE: &str = "en-US";

/// A BCP 47 tag such as `pt-BR`. Anything else is ignored, so a stray value
/// never reaches a request header.
fn valid_locale(value: &str) -> Option<&str> {
    let value = value.trim();
    let mut parts = value.split('-');
    let language = parts.next()?;
    let ok = (2..=3).contains(&language.len())
        && language.bytes().all(|byte| byte.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
    ok.then_some(value)
}

/// The `Accept-Language` Chrome sends for a single preferred language.
fn accept_language_for(locale: &str) -> String {
    match locale.split_once('-') {
        Some(("en", _)) => format!("{locale},en;q=0.9"),
        Some((language, _)) => format!("{locale},{language};q=0.9,en-US;q=0.8,en;q=0.7"),
        None if locale == "en" => "en".to_string(),
        None => format!("{locale},en-US;q=0.9,en;q=0.8"),
    }
}

pub fn default_locale() -> &'static str {
    static LOCALE: OnceLock<String> = OnceLock::new();
    LOCALE.get_or_init(|| {
        std::env::var("OBSCURA_LANG")
            .ok()
            .and_then(|value| valid_locale(&value).map(str::to_string))
            .unwrap_or_else(|| FALLBACK_LOCALE.to_string())
    })
}

pub fn default_accept_language() -> String {
    accept_language_for(default_locale())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_language_tags_are_accepted() {
        assert_eq!(valid_locale(" pt-BR "), Some("pt-BR"));
        assert_eq!(valid_locale("zh-Hans-CN"), Some("zh-Hans-CN"));
        for value in ["", "p", "pt_BR", "pt-BR\r\nX: 1", "pt-", "en;q=1"] {
            assert_eq!(valid_locale(value), None, "{value:?}");
        }
    }

    #[test]
    fn accept_language_keeps_english_as_the_last_choice() {
        assert_eq!(accept_language_for("en-US"), "en-US,en;q=0.9");
        assert_eq!(accept_language_for("pt-BR"), "pt-BR,pt;q=0.9,en-US;q=0.8,en;q=0.7");
        assert_eq!(accept_language_for("ja"), "ja,en-US;q=0.9,en;q=0.8");
    }
}
