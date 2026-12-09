//! Locale negotiation and message catalogs shared by the web, desktop and
//! mobile entry points.
//!
//! The supported-locale list, default locale, system-language sentinel,
//! native language names and the negotiation algorithm mirror upstream T3
//! Code (`apps/web/gt.config.json`,
//! `packages/client-runtime/src/locales.ts`,
//! `apps/web/src/i18n/locales.ts`, `apps/mobile/src/i18n/locales.ts`).
//! Message templates in `assets/i18n/*.json` are adapted from the upstream
//! MIT catalogs; see `assets/i18n/UPSTREAM-NOTICE.txt` and
//! `assets/i18n/provenance.json`. Keys prefixed `local.` are
//! Workbench-authored for strings with no upstream counterpart.
//!
//! This module is deliberately self-contained (std + serde_json only) so
//! the standalone mobile crate can include the same file with
//! `#[path = "../../src/i18n.rs"]` instead of depending on the server crate.
//!
//! Persistence is the callers' job and differs by entry point (see
//! `settings_ui`, the desktop binary and the mobile app): the browser
//! keeps a `workbench_language` cookie and mirrors the choice into the
//! existing server-settings store (`server.updateSettings`), native
//! clients keep a device-local override and mirror to the same store when
//! connected. Resolution order is: device-local explicit setting, then
//! the stored server `language`, then system negotiation
//! (`Accept-Language` on the web, host locales natively), then English.
//! One divergence from upstream: an *absent* setting is treated as
//! `"system"` here (negotiate the host), whereas upstream's persisted
//! client-settings default is the explicit `"en"`. The WS merged-settings
//! default still reports `"en"` (see `ws::default_server_settings`).
//!
//! Not ported: GT plural/select/tag message shapes (only plain strings and
//! simple `{variable}` templates were converted). A reduced deterministic
//! stand-in for `Intl.DateTimeFormat`/`Intl.NumberFormat` lives in
//! [`format_datetime`], [`format_date`], [`format_time`] and
//! [`format_number`]: it covers the supported locale list with the right
//! field order, 12/24-hour convention and grouping/decimal separators, but
//! is not full ICU (no CLDR pattern data, month-name inflection, relative
//! time, calendars other than Gregorian, or locale-specific digit systems).

use std::{collections::HashMap, sync::OnceLock};

/// Upstream `defaultLocale` (`apps/web/gt.config.json`).
pub const DEFAULT_LOCALE: &str = "en";
/// Upstream `SYSTEM_LANGUAGE` sentinel ("follow the host").
pub const SYSTEM_LANGUAGE: &str = "system";
/// Upstream supported locales: default first, then `gt.config.json` order.
pub const SUPPORTED_LOCALES: &[&str] = &[
    "en", "de", "es", "fr", "ja", "ko", "pl", "pt-BR", "ru", "sv", "zh",
];

/// Exact-match membership in [`SUPPORTED_LOCALES`] (upstream uses
/// case-sensitive `includes` for the saved setting).
pub fn is_supported(locale: &str) -> bool {
    SUPPORTED_LOCALES.contains(&locale)
}

/// Shown in their own language so a user can find theirs from any UI
/// language (upstream `nativeLanguageName`).
pub fn native_language_name(locale: &str) -> String {
    match locale {
        "en" => "English",
        "de" => "Deutsch",
        "es" => "Español",
        "fr" => "Français",
        "ja" => "日本語",
        "ko" => "한국어",
        "pl" => "Polski",
        "pt-BR" => "Português (Brasil)",
        "ru" => "Русский",
        "sv" => "Svenska",
        "zh" => "中文（简体）",
        other => return other.to_string(),
    }
    .to_string()
}

fn is_traditional_chinese(normalized: &str) -> bool {
    // Mirrors /^zh-(hant|tw|hk|mo)\b/ : the subtag must end at a word boundary.
    for prefix in ["zh-hant", "zh-tw", "zh-hk", "zh-mo"] {
        if let Some(rest) = normalized.strip_prefix(prefix) {
            let boundary = rest
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
            if boundary {
                return true;
            }
        }
    }
    false
}

fn match_supported_locale<'a>(tag: &str, supported: &[&'a str]) -> Option<&'a str> {
    let normalized = tag.trim().to_ascii_lowercase().replace('_', "-");
    if normalized.is_empty() {
        return None;
    }
    let language = normalized.split('-').next().unwrap_or_default();
    // BCP 47 extensions (`-u-nu-latn`, `-x-…`) start at a single-character subtag.
    let base = match normalized
        .match_indices('-')
        .find(|(index, _)| {
            let rest = &normalized[index + 1..];
            let subtag_len = rest.find('-').unwrap_or(rest.len());
            subtag_len == 1
        }) {
        Some((index, _)) => &normalized[..index],
        None => &normalized[..],
    };
    let exact = supported.iter().copied().find(|locale| {
        let candidate = locale.to_ascii_lowercase();
        candidate == normalized || candidate == base
    });
    // Our `zh` is Simplified, so Traditional tags only match an exact locale.
    if exact.is_some() || is_traditional_chinese(&normalized) {
        return exact;
    }
    supported
        .iter()
        .copied()
        .find(|locale| locale.to_ascii_lowercase() == language)
}

/// Upstream `resolveLocaleSelection`: saved setting to catalog locale,
/// keeping the matching system tag for regional formats.
pub fn resolve_locale_selection(
    language: &str,
    system_locales: &[impl AsRef<str>],
) -> (&'static str, String) {
    if is_supported(language) {
        let catalog = SUPPORTED_LOCALES
            .iter()
            .copied()
            .find(|locale| *locale == language)
            .unwrap_or(DEFAULT_LOCALE);
        return (catalog, language.to_string());
    }
    for tag in system_locales {
        if let Some(match_) = match_supported_locale(tag.as_ref(), SUPPORTED_LOCALES) {
            return (match_, tag.as_ref().trim().replace('_', "-"));
        }
    }
    (DEFAULT_LOCALE, DEFAULT_LOCALE.to_string())
}

/// Upstream `resolveLocale`: catalog locale only.
pub fn resolve_locale(language: &str, system_locales: &[impl AsRef<str>]) -> &'static str {
    resolve_locale_selection(language, system_locales).0
}

/// Upstream `resolveWebLocaleSelection` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebLocaleSelection {
    pub catalog_locale: &'static str,
    pub formatting_locale: Option<String>,
}

/// Port of `apps/web/src/i18n/locales.ts`: system locales (desktop OS list)
/// win over the browser list when non-empty; `"system"` and regional
/// English format with the host locale (`formatting_locale: None`).
pub fn resolve_web_locale_selection(
    language: &str,
    browser_locales: &[impl AsRef<str>],
    system_locales: &[impl AsRef<str>],
) -> WebLocaleSelection {
    let catalog_locale = if system_locales.is_empty() {
        resolve_locale(language, browser_locales)
    } else {
        resolve_locale(language, system_locales)
    };
    let keep_english_region = language == DEFAULT_LOCALE
        && browser_locales
            .first()
            .is_some_and(|tag| {
                let tag = tag.as_ref().trim();
                tag.len() == 2 && tag.eq_ignore_ascii_case("en")
                    || tag.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("en-"))
            });
    let formatting_locale = if language == catalog_locale && !keep_english_region {
        Some(language.to_string())
    } else {
        None
    };
    WebLocaleSelection {
        catalog_locale,
        formatting_locale,
    }
}

/// Parse an `Accept-Language` header into tags ordered by descending
/// q-weight (stable for ties). `*` and malformed entries are dropped.
pub fn parse_accept_language(header: &str) -> Vec<String> {
    let mut weighted: Vec<(usize, f64, String)> = Vec::new();
    for (index, part) in header.split(',').enumerate() {
        let mut pieces = part.split(';');
        let tag = pieces.next().unwrap_or_default().trim();
        if tag.is_empty() || tag == "*" {
            continue;
        }
        let mut quality = 1.0f64;
        let mut valid = true;
        for param in pieces {
            let param = param.trim();
            if let Some(value) = param.strip_prefix("q=").or_else(|| param.strip_prefix("Q=")) {
                match value.trim().parse::<f64>() {
                    Ok(q) if (0.0..=1.0).contains(&q) => quality = q,
                    _ => valid = false,
                }
            }
        }
        if valid && quality > 0.0 {
            weighted.push((index, quality, tag.to_string()));
        }
    }
    weighted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
    weighted.into_iter().map(|(_, _, tag)| tag).collect()
}

/// Resolve a saved setting against host/browser locales. An absent setting
/// is treated as `"system"` (see module docs for the upstream divergence).
pub fn resolve_setting(
    setting: Option<&str>,
    system_locales: &[impl AsRef<str>],
) -> &'static str {
    resolve_locale(setting.unwrap_or(SYSTEM_LANGUAGE), system_locales)
}

/// Web request resolution: saved setting over `Accept-Language` tags.
pub fn resolve_request(setting: Option<&str>, accept_language: Option<&str>) -> &'static str {
    let tags = accept_language.map(parse_accept_language).unwrap_or_default();
    resolve_setting(setting, &tags)
}

/// Parse a POSIX locale list (`LANGUAGE` style, `:`-separated), stripping
/// `.encoding` and `@modifier` suffixes.
pub fn parse_locale_list(value: &str) -> Vec<String> {
    value
        .split(':')
        .map(|part| {
            let part = part.trim();
            let cut = part.find(['.', '@']).unwrap_or(part.len());
            part[..cut].trim().to_string()
        })
        .filter(|part| !part.is_empty() && part != "C" && part != "POSIX")
        .collect()
}

/// Host locales from `LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, `LANG` (in that
/// priority order, de-duplicated). Native clients have no eframe locale
/// API; on platforms where these are unset this returns an empty list and
/// resolution falls back to English.
pub fn host_locales_from_env() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name) {
            for tag in parse_locale_list(&value) {
                if !out.contains(&tag) {
                    out.push(tag);
                }
            }
        }
    }
    out
}

const CATALOG_EN: &str = include_str!("../assets/i18n/en.json");
const CATALOG_DE: &str = include_str!("../assets/i18n/de.json");
const CATALOG_ES: &str = include_str!("../assets/i18n/es.json");
const CATALOG_FR: &str = include_str!("../assets/i18n/fr.json");
const CATALOG_JA: &str = include_str!("../assets/i18n/ja.json");
const CATALOG_KO: &str = include_str!("../assets/i18n/ko.json");
const CATALOG_PL: &str = include_str!("../assets/i18n/pl.json");
const CATALOG_PT_BR: &str = include_str!("../assets/i18n/pt-BR.json");
const CATALOG_RU: &str = include_str!("../assets/i18n/ru.json");
const CATALOG_SV: &str = include_str!("../assets/i18n/sv.json");
const CATALOG_ZH: &str = include_str!("../assets/i18n/zh.json");

fn catalogs() -> &'static HashMap<String, HashMap<String, String>> {
    static CATALOGS: OnceLock<HashMap<String, HashMap<String, String>>> = OnceLock::new();
    CATALOGS.get_or_init(|| {
        let mut map = HashMap::new();
        for (locale, text) in [
            ("en", CATALOG_EN),
            ("de", CATALOG_DE),
            ("es", CATALOG_ES),
            ("fr", CATALOG_FR),
            ("ja", CATALOG_JA),
            ("ko", CATALOG_KO),
            ("pl", CATALOG_PL),
            ("pt-BR", CATALOG_PT_BR),
            ("ru", CATALOG_RU),
            ("sv", CATALOG_SV),
            ("zh", CATALOG_ZH),
        ] {
            let parsed: HashMap<String, String> = serde_json::from_str(text).unwrap_or_default();
            map.insert(locale.to_string(), parsed);
        }
        map
    })
}

/// Message template for `id` in `locale`: catalog fallback chain is the
/// requested locale, then English, then the id itself (so a missing key is
/// visible in tests/screenshots instead of blank).
pub fn t(locale: &str, id: &str) -> String {
    let all = catalogs();
    if let Some(value) = all.get(locale).and_then(|catalog| catalog.get(id)) {
        return value.clone();
    }
    if let Some(value) = all.get(DEFAULT_LOCALE).and_then(|c| c.get(id)) {
        return value.clone();
    }
    id.to_string()
}

/// [`t`] with `{variable}` substitution. Variables present in the template
/// but not supplied are left literal (`{name}`), matching the visibility
/// goal above; supplying an unused variable is harmless.
pub fn t_with(locale: &str, id: &str, vars: &[(&str, &str)]) -> String {
    let mut out = t(locale, id);
    for (name, value) in vars {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// Every message id in the English (source) catalog.
pub fn message_ids() -> Vec<String> {
    let mut ids: Vec<String> = catalogs()
        .get(DEFAULT_LOCALE)
        .map(|catalog| catalog.keys().cloned().collect())
        .unwrap_or_default();
    ids.sort();
    ids
}

/// UTC civil-time parts for a Unix timestamp: `(year, month, day, hour,
/// minute, second)`. Uses the same civil-from-days algorithm as the web
/// timestamp renderer so the two never disagree.
pub fn utc_parts(ts: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (hour, minute, second) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    (
        year as i32,
        month as u32,
        day as u32,
        hour as u32,
        minute as u32,
        second as u32,
    )
}

fn month_abbreviation(month: u32) -> &'static str {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    MONTHS[(month.saturating_sub(1) as usize).min(11)]
}

/// True when the locale's conventional clock is 12-hour. Matches the
/// `Intl` `hourCycle` defaults for the supported catalogs (`en` and `ko`
/// are 12-hour there; the rest are 24-hour).
pub fn uses_twelve_hour_clock(locale: &str) -> bool {
    matches!(locale, "en" | "ko")
}

/// Locale date in the locale's conventional field order and separator.
/// Gregorian calendar, abbreviated English month names for `en` (the only
/// catalog whose default `Intl.DateTimeFormat` medium date uses them).
pub fn format_date(locale: &str, year: i32, month: u32, day: u32) -> String {
    match locale {
        "en" => format!("{} {day}, {year}", month_abbreviation(month)),
        "ja" | "zh" => format!("{year}/{month:02}/{day:02}"),
        "ko" => format!("{year}. {month}. {day}."),
        "sv" => format!("{year}-{month:02}-{day:02}"),
        "de" | "pl" | "ru" => format!("{day:02}.{month:02}.{year}"),
        "es" | "fr" | "pt-BR" => format!("{day:02}/{month:02}/{year}"),
        _ => format!("{year:04}-{month:02}-{day:02}"),
    }
}

/// Locale time of day, following [`uses_twelve_hour_clock`]. English uses
/// `AM`/`PM`; Korean uses `오전`/`오후`.
pub fn format_time(locale: &str, hour: u32, minute: u32, second: u32) -> String {
    if uses_twelve_hour_clock(locale) {
        let (marker, hour12) = if hour < 12 { ("AM", hour % 12) } else { ("PM", hour % 12) };
        let hour12 = if hour12 == 0 { 12 } else { hour12 };
        let marker = if locale == "ko" {
            if hour < 12 { "오전" } else { "오후" }
        } else {
            marker
        };
        format!("{hour12:02}:{minute:02}:{second:02} {marker}")
    } else {
        format!("{hour:02}:{minute:02}:{second:02}")
    }
}

/// Locale-aware UTC date and time, used by the transcript/workspace
/// renderer when the timestamp preference is `locale`. Intentionally
/// deterministic and dependency-free; see the module note for the reduced
/// scope compared with `Intl.DateTimeFormat`.
pub fn format_datetime(locale: &str, ts: i64) -> String {
    let (year, month, day, hour, minute, second) = utc_parts(ts);
    format!(
        "{} {} UTC",
        format_date(locale, year, month, day),
        format_time(locale, hour, minute, second)
    )
}

fn number_separators(locale: &str) -> (char, char) {
    match locale {
        "de" | "es" => ('.', ','),
        "fr" | "pl" | "ru" | "sv" => ('\u{00a0}', ','),
        "pt-BR" => ('.', ','),
        _ => (',', '.'),
    }
}

/// Group an integer with the locale's grouping separator (`1,234` in
/// English, `1.234` in German). Negative values keep a leading minus.
pub fn format_number(locale: &str, value: i64) -> String {
    let (group, _) = number_separators(locale);
    let digits = value.unsigned_abs().to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(group);
        }
        grouped.push(ch);
    }
    if value < 0 {
        format!("-{grouped}")
    } else {
        grouped
    }
}

/// Fixed-fraction decimal with locale grouping and decimal separators.
/// Rounds half away from zero (the same as Rust's `format!("{:.n}")`).
pub fn format_decimal(locale: &str, value: f64, fraction_digits: usize) -> String {
    let (_, decimal) = number_separators(locale);
    let rendered = format!("{value:.fraction_digits$}");
    let (integer, fraction) = rendered.split_once('.').unwrap_or((&rendered, ""));
    let integer = integer.trim_start_matches('-');
    let negative = rendered.starts_with('-');
    let digits = integer.to_string();
    let mut grouped = String::new();
    let (group, _) = number_separators(locale);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(group);
        }
        grouped.push(ch);
    }
    if negative {
        grouped.insert(0, '-');
    }
    if fraction.is_empty() {
        grouped
    } else {
        format!("{grouped}{decimal}{fraction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn supported_locales_match_upstream_gt_config() {
        assert_eq!(
            SUPPORTED_LOCALES,
            &["en", "de", "es", "fr", "ja", "ko", "pl", "pt-BR", "ru", "sv", "zh"]
        );
        assert_eq!(DEFAULT_LOCALE, "en");
        assert_eq!(SYSTEM_LANGUAGE, "system");
    }

    #[test]
    fn web_selection_matches_upstream_cases() {
        // Upstream apps/web/src/i18n/locales.test.ts, ported.
        let sel = resolve_web_locale_selection("system", &tags(&["zh-TW", "en-GB"]), &tags(&[]));
        assert_eq!(sel.catalog_locale, "en");
        assert_eq!(sel.formatting_locale, None);

        let sel = resolve_web_locale_selection("de", &tags(&["en-US"]), &tags(&[]));
        assert_eq!(sel.catalog_locale, "de");
        assert_eq!(sel.formatting_locale.as_deref(), Some("de"));

        let pinned = tags(&["en-US", "fr-FR", "fr"]);
        let sel = resolve_web_locale_selection("system", &pinned, &tags(&["fr-FR", "fr"]));
        assert_eq!(sel.catalog_locale, "fr");
        assert_eq!(sel.formatting_locale, None);

        let sel = resolve_web_locale_selection("system", &pinned, &tags(&[]));
        assert_eq!(sel.catalog_locale, "en");
        assert_eq!(sel.formatting_locale, None);

        let sel = resolve_web_locale_selection("de", &pinned, &tags(&["fr-FR"]));
        assert_eq!(sel.catalog_locale, "de");
        assert_eq!(sel.formatting_locale.as_deref(), Some("de"));
    }

    #[test]
    fn negotiation_handles_traditional_chinese_and_extensions() {
        // Traditional Chinese tags never match the Simplified `zh` catalog.
        assert_eq!(resolve_locale("system", &tags(&["zh-TW"])), "en");
        assert_eq!(resolve_locale("system", &tags(&["zh-Hant"])), "en");
        assert_eq!(resolve_locale("system", &tags(&["zh-HK", "zh"])), "zh");
        assert_eq!(resolve_locale("system", &tags(&["zh-Hans-CN"])), "zh");
        assert_eq!(resolve_locale("system", &tags(&["zh"])), "zh");
        // BCP 47 extension subtags are stripped for matching.
        assert_eq!(resolve_locale("system", &tags(&["de-DE-u-nu-latn"])), "de");
        assert_eq!(resolve_locale("system", &tags(&["pt-BR-x-private"])), "pt-BR");
        // pt-PT does not match pt-BR upstream (language subtag differs).
        assert_eq!(resolve_locale("system", &tags(&["pt-PT"])), "en");
        assert_eq!(resolve_locale("system", &tags(&["pt-BR"])), "pt-BR");
    }

    #[test]
    fn negotiation_explicit_system_and_unknown() {
        assert_eq!(resolve_locale("fr", &tags(&["de-DE"])), "fr");
        assert_eq!(resolve_locale("system", &tags(&["sv-SE", "en"])), "sv");
        assert_eq!(resolve_locale("xx-YY", &tags(&["ko-KR"])), "ko");
        assert_eq!(resolve_locale("system", &tags(&[])), "en");
        // Saved-setting match is case-sensitive upstream.
        assert_eq!(resolve_locale("DE", &tags(&["fr-FR"])), "fr");
        let (catalog, formatting) = resolve_locale_selection("system", &tags(&["fr-FR", "fr"]));
        assert_eq!(catalog, "fr");
        assert_eq!(formatting, "fr-FR");
    }

    #[test]
    fn accept_language_parsing_orders_by_weight() {
        assert_eq!(
            parse_accept_language("de-DE,de;q=0.9,en;q=0.8"),
            tags(&["de-DE", "de", "en"])
        );
        assert_eq!(parse_accept_language("fr;q=0.5, ja;q=0.9"), tags(&["ja", "fr"]));
        assert_eq!(parse_accept_language("*;q=0.1, sv;q=0.2"), tags(&["sv"]));
        assert_eq!(parse_accept_language(""), tags(&[]));
        assert_eq!(parse_accept_language("en;q=0, de;q=0.4"), tags(&["de"]));
        assert_eq!(
            resolve_request(None, Some("es-ES,es;q=0.9,en;q=0.8")),
            "es"
        );
        assert_eq!(resolve_request(Some("system"), Some("zh-TW,zh;q=0.8")), "zh");
        assert_eq!(resolve_request(Some("de"), Some("fr-FR")), "de");
    }

    #[test]
    fn host_locale_list_parsing_strips_encoding() {
        assert_eq!(
            parse_locale_list("en_US.UTF-8:fr_FR@euro:de_DE"),
            tags(&["en_US", "fr_FR", "de_DE"])
        );
        assert_eq!(parse_locale_list("C:POSIX:ja_JP.UTF-8"), tags(&["ja_JP"]));
        assert_eq!(parse_locale_list(""), tags(&[]));
    }

    #[test]
    fn native_language_names_match_upstream() {
        assert_eq!(native_language_name("en"), "English");
        assert_eq!(native_language_name("pt-BR"), "Português (Brasil)");
        assert_eq!(native_language_name("zh"), "中文（简体）");
        assert_eq!(native_language_name("xx"), "xx");
    }

    fn placeholders(template: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut rest = template;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else { break };
            out.push(&rest[open + 1..open + close]);
            rest = &rest[open + close + 1..];
        }
        out.sort_unstable();
        out
    }

    #[test]
    fn catalogs_have_parity_across_locales() {
        let en = catalogs().get("en").expect("en catalog");
        assert!(!en.is_empty());
        for locale in SUPPORTED_LOCALES.iter().filter(|l| **l != "en") {
            let catalog = catalogs().get(*locale).expect("locale catalog");
            assert_eq!(catalog.len(), en.len(), "{locale} key count differs");
            for (id, template) in en {
                let localized = catalog.get(id).unwrap_or_else(|| panic!("{locale} missing {id}"));
                assert!(!localized.trim().is_empty(), "{locale} {id} is empty");
                assert_eq!(
                    placeholders(localized),
                    placeholders(template),
                    "{locale} {id} placeholders differ"
                );
            }
        }
    }

    #[test]
    fn lookup_falls_back_and_substitutes() {
        assert_eq!(t("en", "settings"), "Settings");
        assert_eq!(t("de", "settings"), "Einstellungen");
        assert_eq!(t("xx", "settings"), "Settings");
        assert_eq!(t("de", "no.such.key"), "no.such.key");
        let filled = t_with("de", "what_should_we_build_in", &[("project", "demo")]);
        assert!(filled.contains("demo"), "{filled}");
        assert!(!filled.contains("{project}"), "{filled}");
        let unfilled = t_with("en", "what_should_we_build_in", &[]);
        assert!(unfilled.contains("{project}"), "{unfilled}");
    }

    #[test]
    fn locale_number_formatting_uses_locale_separators() {
        assert_eq!(format_number("en", 1_234_567), "1,234,567");
        assert_eq!(format_number("de", 1_234_567), "1.234.567");
        assert_eq!(format_number("pt-BR", 1_234_567), "1.234.567");
        assert_eq!(format_number("fr", 1_234_567), "1\u{00a0}234\u{00a0}567");
        assert_eq!(format_number("en", -42), "-42");
        assert_eq!(format_decimal("en", 1234.5, 1), "1,234.5");
        assert_eq!(format_decimal("de", 1234.5, 1), "1.234,5");
    }

    #[test]
    fn locale_datetime_uses_locale_order_and_clock() {
        // 2023-11-14T22:13:20Z.
        let ts = 1_700_000_000;
        assert_eq!(format_datetime("en", ts), "Nov 14, 2023 10:13:20 PM UTC");
        assert_eq!(format_datetime("de", ts), "14.11.2023 22:13:20 UTC");
        assert_eq!(format_datetime("fr", ts), "14/11/2023 22:13:20 UTC");
        assert_eq!(format_datetime("ja", ts), "2023/11/14 22:13:20 UTC");
        assert_eq!(format_datetime("ko", ts), "2023. 11. 14. 10:13:20 오후 UTC");
        assert_eq!(format_datetime("sv", ts), "2023-11-14 22:13:20 UTC");
        assert_eq!(format_datetime("zh", ts), "2023/11/14 22:13:20 UTC");
        assert!(uses_twelve_hour_clock("en"));
        assert!(!uses_twelve_hour_clock("de"));
    }
}
