//! Load options: strict mode (reject unknown keys) and where the application's
//! own configuration lives.
//!
//! `Config<T>` flattens the application config `T` into the TOML root, and serde's
//! `deny_unknown_fields` does not work with `flatten`, so a typo such as `[htpp]`
//! or `bind_prot = 80` is silently ignored by the default loader. Loading with
//! [`LoadOptions`] deserializes each section on its own and records every key that
//! deserialization ignored.

use super::{Config, HttpConfig, LoggingConfig};
use serde::de::{self, DeserializeOwned, Visitor};
use std::fmt;

#[cfg(feature = "circuit-breaker")]
use super::CircuitBreakerConfig;
#[cfg(feature = "postgres")]
use super::DatabaseConfig;

/// Where the application's own configuration (`Config<T>::app`) lives in the TOML.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AppSection {
    /// At the TOML root, next to `[http]`, `[logging]`, ... (the historical layout).
    #[default]
    Root,
    /// In its own table, e.g. `AppSection::Table("app".into())` for `[app]`.
    ///
    /// `T` is then deserialized from that table alone, so it can use
    /// `#[serde(deny_unknown_fields)]` itself.
    Table(String),
}

/// Options for [`Config::from_toml_with`] and [`Config::from_toml_file_with`].
///
/// ```rust
/// use axum_conf::{AppSection, Config, LoadOptions};
/// use serde::Deserialize;
///
/// #[derive(Debug, Clone, Default, Deserialize)]
/// #[serde(deny_unknown_fields)]
/// struct App { greeting: String }
///
/// let options = LoadOptions::strict().with_app_section(AppSection::Table("app".into()));
/// let config: Config<App> = Config::from_toml_with(r#"
/// [http]
/// max_payload_size_bytes = "1KiB"
///
/// [app]
/// greeting = "hi"
/// "#, &options).unwrap();
/// assert_eq!(config.app.greeting, "hi");
///
/// // A typo is reported, with a suggestion.
/// let err = Config::<App>::from_toml_with("[htpp]\nbind_port = 1\n", &options).unwrap_err();
/// assert!(err.to_string().contains("did you mean `http`"));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoadOptions {
    /// Reject unknown keys anywhere in the document (default `false`).
    pub strict: bool,
    /// Where the application configuration lives (default [`AppSection::Root`]).
    pub app_section: AppSection,
}

impl LoadOptions {
    /// Options with strict mode on and the app config at the root.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            strict: true,
            app_section: AppSection::Root,
        }
    }

    /// Sets strict mode.
    #[must_use]
    pub fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    /// Sets where the application configuration lives.
    #[must_use]
    pub fn with_app_section(mut self, app_section: AppSection) -> Self {
        self.app_section = app_section;
        self
    }

    /// `true` for the default options, which use the plain (span-preserving) loader.
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// A key that deserialization ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnknownKey {
    /// Dotted path, e.g. `http.bind_prot`.
    pub path: String,
    /// The closest known key at that level, when one is close enough.
    pub suggestion: Option<String>,
    /// The Cargo feature that would make this section known, for built-in
    /// sections that are compiled out (e.g. `[database]` without `postgres`).
    pub requires_feature: Option<&'static str>,
}

impl fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)?;
        if let Some(feature) = self.requires_feature {
            write!(f, " (requires the \"{feature}\" feature)")
        } else if let Some(suggestion) = &self.suggestion {
            write!(f, " (did you mean `{suggestion}`?)")
        } else {
            Ok(())
        }
    }
}

/// Every unknown key found by a strict load, reported together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKeys(pub Vec<UnknownKey>);

impl fmt::Display for UnknownKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown configuration keys:")?;
        for key in &self.0 {
            write!(f, "\n  - {key}")?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownKeys {}

/// Why a sectioned load failed.
#[derive(Debug)]
pub(crate) enum LoadError {
    /// The document is not valid TOML.
    Toml(toml::de::Error),
    /// A section did not deserialize (the message names the section).
    Section(String),
    /// Strict mode found unknown keys.
    UnknownKeys(UnknownKeys),
}

impl LoadError {
    /// A message without source excerpts (the substituted text may hold secrets).
    pub(crate) fn safe_message(&self) -> String {
        match self {
            LoadError::Toml(e) => e.message().to_string(),
            LoadError::Section(message) => message.clone(),
            LoadError::UnknownKeys(keys) => keys.to_string(),
        }
    }
}

impl From<LoadError> for crate::Error {
    fn from(err: LoadError) -> Self {
        match err {
            LoadError::Toml(e) => e.into(),
            LoadError::Section(message) => crate::Error::config(message),
            LoadError::UnknownKeys(keys) => {
                crate::Error::new(crate::ErrorKind::Configuration, keys)
            }
        }
    }
}

/// Built-in sections: `(name, feature that compiles it in)`.
const SECTIONS: &[(&str, Option<&str>)] = &[
    ("http", None),
    ("logging", None),
    ("database", Some("postgres")),
    ("circuit_breaker", Some("circuit-breaker")),
];

fn section_compiled(name: &str) -> bool {
    let database = cfg!(feature = "postgres");
    let circuit_breaker = cfg!(feature = "circuit-breaker");
    match name {
        "http" | "logging" => true,
        "database" => database,
        "circuit_breaker" => circuit_breaker,
        _ => false,
    }
}

/// Moves the pre-0.9 middleware form (`Include = [...]` / `Exclude = [...]`
/// directly under `[http]`) into `[http.middleware]`, logging a deprecation
/// warning. Returns `true` when anything was moved.
pub(crate) fn migrate_legacy_middleware(root: &mut toml::Table) -> bool {
    let Some(toml::Value::Table(http)) = root.get_mut("http") else {
        return false;
    };
    let mut moved = false;
    for (legacy, key) in [("Include", "include"), ("Exclude", "exclude")] {
        if let Some(list) = http.remove(legacy) {
            tracing::warn!(
                "`{legacy} = [...]` directly under [http] is deprecated; use \
                 `[http.middleware] {key} = [...]` instead"
            );
            let middleware = http
                .entry("middleware")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(t) = middleware {
                t.insert(key.to_string(), list);
            }
            moved = true;
        }
    }
    moved
}

/// Deserializes one value, recording every ignored key under `prefix`.
fn deserialize_tracked<T: DeserializeOwned>(
    value: toml::Value,
    prefix: &str,
    unknown: &mut Vec<String>,
) -> Result<T, LoadError> {
    serde_ignored::deserialize(value, |path| {
        // `serde_ignored` renders an `Option` hop as a `?` segment.
        let path = path
            .to_string()
            .split('.')
            .filter(|segment| *segment != "?")
            .collect::<Vec<_>>()
            .join(".");
        unknown.push(if prefix.is_empty() {
            path
        } else {
            format!("{prefix}.{path}")
        });
    })
    .map_err(|e| {
        let at = if prefix.is_empty() {
            "configuration".to_string()
        } else {
            format!("[{prefix}]")
        };
        LoadError::Section(format!("{at}: {}", e.message()))
    })
}

/// Loads a built-in section, defaulting it when absent (as `#[serde(default)]` does).
fn section<S: DeserializeOwned + Default>(
    root: &mut toml::Table,
    name: &str,
    unknown: &mut Vec<String>,
) -> Result<S, LoadError> {
    match root.remove(name) {
        None => Ok(S::default()),
        Some(value) => deserialize_tracked(value, name, unknown),
    }
}

/// `true` when `T` deserializes from a unit, as `()` does (it has no keys).
fn accepts_unit<T: DeserializeOwned>() -> bool {
    T::deserialize(de::value::UnitDeserializer::<de::value::Error>::new()).is_ok()
}

/// Loads `Config<T>` section by section, honouring `options`.
pub(crate) fn load_sectioned<T>(text: &str, options: &LoadOptions) -> Result<Config<T>, LoadError>
where
    T: DeserializeOwned + Clone + Default,
{
    let mut root: toml::Table = toml::from_str(text).map_err(LoadError::Toml)?;
    migrate_legacy_middleware(&mut root);

    let mut unknown = Vec::new();
    let http: HttpConfig = section(&mut root, "http", &mut unknown)?;
    let logging: LoggingConfig = section(&mut root, "logging", &mut unknown)?;
    #[cfg(feature = "postgres")]
    let database: DatabaseConfig = section(&mut root, "database", &mut unknown)?;
    #[cfg(feature = "circuit-breaker")]
    let circuit_breaker: CircuitBreakerConfig =
        section(&mut root, "circuit_breaker", &mut unknown)?;

    let app = match &options.app_section {
        AppSection::Root => {
            if accepts_unit::<T>() {
                unknown.extend(root.keys().cloned());
                T::deserialize(de::value::UnitDeserializer::<de::value::Error>::new())
                    .map_err(|e| LoadError::Section(e.to_string()))?
            } else {
                deserialize_tracked(toml::Value::Table(root), "", &mut unknown)?
            }
        }
        AppSection::Table(name) => {
            let app = match root.remove(name) {
                None => T::default(),
                Some(value) => deserialize_tracked(value, name, &mut unknown)?,
            };
            let leftovers: Vec<String> = root.keys().cloned().collect();
            if options.strict {
                unknown.extend(leftovers);
            } else {
                for key in leftovers {
                    tracing::warn!(
                        key = %key,
                        "unknown top-level configuration key ignored (application settings \
                         belong in [{name}])"
                    );
                }
            }
            app
        }
    };

    if !unknown.is_empty() {
        if options.strict {
            let app_table = match &options.app_section {
                AppSection::Table(name) => Some(name.as_str()),
                AppSection::Root => None,
            };
            return Err(LoadError::UnknownKeys(UnknownKeys(
                unknown
                    .into_iter()
                    .map(|path| describe_unknown::<T>(path, app_table))
                    .collect(),
            )));
        }
        for path in unknown {
            tracing::warn!(key = %path, "unknown configuration key ignored");
        }
    }

    Ok(Config {
        http,
        #[cfg(feature = "postgres")]
        database,
        logging,
        #[cfg(feature = "circuit-breaker")]
        circuit_breaker,
        app,
        is_production: super::default_is_production(),
    })
}

/// Builds an [`UnknownKey`] with a suggestion from the known keys at its level.
fn describe_unknown<T: DeserializeOwned>(path: String, app_table: Option<&str>) -> UnknownKey {
    let mut parts = path.splitn(3, '.');
    let first = parts.next().unwrap_or_default().to_string();
    let second = parts.next();
    let deeper = parts.next().is_some();

    // A compiled-out built-in section (or a key inside one).
    if let Some((_, Some(feature))) = SECTIONS
        .iter()
        .find(|(name, _)| *name == first && !section_compiled(name))
    {
        return UnknownKey {
            path,
            suggestion: None,
            requires_feature: Some(feature),
        };
    }

    let (word, candidates): (&str, Vec<&str>) = match (second, deeper) {
        // A root-level key: built-in sections, the app table, or T's own fields.
        (None, _) => {
            let mut candidates: Vec<&str> = SECTIONS
                .iter()
                .map(|(name, _)| *name)
                .filter(|name| section_compiled(name))
                .collect();
            match app_table {
                Some(table) => candidates.push(table),
                None => candidates.extend(struct_fields::<T>()),
            }
            (first.as_str(), candidates)
        }
        // A key one level into a built-in section or the app table.
        (Some(key), false) => {
            let fields: &[&str] = match first.as_str() {
                "http" => struct_fields::<HttpConfig>(),
                "logging" => struct_fields::<LoggingConfig>(),
                #[cfg(feature = "postgres")]
                "database" => struct_fields::<DatabaseConfig>(),
                #[cfg(feature = "circuit-breaker")]
                "circuit_breaker" => struct_fields::<CircuitBreakerConfig>(),
                name if Some(name) == app_table => struct_fields::<T>(),
                _ => &[],
            };
            (key, fields.to_vec())
        }
        _ => ("", Vec::new()),
    };

    UnknownKey {
        suggestion: closest(word, &candidates).map(str::to_string),
        path,
        requires_feature: None,
    }
}

/// The closest candidate within edit distance 2 (and shorter than the word).
fn closest<'a>(word: &str, candidates: &[&'a str]) -> Option<&'a str> {
    if word.is_empty() {
        return None;
    }
    candidates
        .iter()
        .map(|c| (levenshtein(word, c), *c))
        .filter(|(d, _)| *d > 0 && *d <= 2 && *d < word.chars().count())
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The serialized field names of a struct `S`, captured from its derived
/// `Deserialize` impl. Empty for anything that is not a plain struct.
fn struct_fields<S: DeserializeOwned>() -> &'static [&'static str] {
    use std::cell::Cell;

    struct Capture<'a>(&'a Cell<&'static [&'static str]>);

    impl<'de> de::Deserializer<'de> for Capture<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("field capture"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.set(fields);
            Err(de::Error::custom("field capture"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let fields = Cell::new(&[][..]);
    let _ = S::deserialize(Capture(&fields));
    fields.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Clone, Default, Deserialize, PartialEq)]
    struct App {
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        retries: u32,
    }

    const HTTP: &str = "[http]\nmax_payload_size_bytes = \"1KiB\"\n";

    fn strict<T: DeserializeOwned + Clone + Default>(text: &str) -> Result<Config<T>, LoadError> {
        load_sectioned(text, &LoadOptions::strict())
    }

    fn unknown_paths(err: LoadError) -> Vec<String> {
        match err {
            LoadError::UnknownKeys(keys) => keys.0.into_iter().map(|k| k.to_string()).collect(),
            other => panic!("expected unknown keys, got {other:?}"),
        }
    }

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("http", "htpp"), 1);
        assert_eq!(levenshtein("bind_port", "bind_prot"), 2);
        assert_eq!(levenshtein("", "abc"), 3);
        assert_eq!(closest("htpp", &["http", "logging"]), Some("http"));
        assert_eq!(closest("zzzz", &["http"]), None);
    }

    #[test]
    fn struct_fields_are_captured() {
        assert!(struct_fields::<HttpConfig>().contains(&"bind_port"));
        assert!(struct_fields::<App>().contains(&"api_key"));
        assert!(struct_fields::<()>().is_empty());
    }

    #[test]
    fn valid_document_loads() {
        let config: Config<App> = strict(&format!(
            "api_key = \"k\"\nretries = 3\n{HTTP}bind_port = 81\n"
        ))
        .unwrap();
        assert_eq!(config.app.api_key, "k");
        assert_eq!(config.app.retries, 3);
        assert_eq!(config.http.bind_port, 81);
    }

    #[test]
    fn root_typo_is_reported_with_suggestion() {
        let err = strict::<()>(&format!("{HTTP}[htpp]\nbind_port = 1\n")).unwrap_err();
        assert_eq!(unknown_paths(err), vec!["htpp (did you mean `http`?)"]);
    }

    #[test]
    fn http_typo_is_reported_with_suggestion() {
        let err = strict::<()>(&format!("{HTTP}bind_prot = 80\n")).unwrap_err();
        assert_eq!(
            unknown_paths(err),
            vec!["http.bind_prot (did you mean `bind_port`?)"]
        );
    }

    #[test]
    fn nested_typo_is_reported() {
        let err = strict::<()>(&format!("{HTTP}[http.middleware]\nexclud = [\"cors\"]\n"));
        // An externally tagged enum rejects an unknown variant outright.
        assert!(err.is_err());
        let err = strict::<()>(&format!(
            "{HTTP}[http.proxy_oidc]\nuser_header = \"x-user\"\nuser_hedaer = \"y\"\n"
        ))
        .unwrap_err();
        let paths = unknown_paths(err);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(
            paths[0].starts_with("http.proxy_oidc.user_hedaer"),
            "{paths:?}"
        );
    }

    #[test]
    fn app_typo_at_root_is_reported() {
        let err = strict::<App>(&format!("api_kye = \"k\"\n{HTTP}")).unwrap_err();
        assert_eq!(
            unknown_paths(err),
            vec!["api_kye (did you mean `api_key`?)"]
        );
    }

    #[test]
    fn unit_app_rejects_any_root_key() {
        let err = strict::<()>(&format!("stray = 1\n{HTTP}")).unwrap_err();
        assert_eq!(unknown_paths(err), vec!["stray"]);
    }

    #[test]
    fn app_table_mode() {
        let options = LoadOptions::default().with_app_section(AppSection::Table("app".into()));
        let config: Config<App> =
            load_sectioned(&format!("{HTTP}[app]\napi_key = \"k\"\n"), &options).unwrap();
        assert_eq!(config.app.api_key, "k");

        // Lenient: stray root keys only warn.
        let config: Config<App> = load_sectioned(&format!("stray = 1\n{HTTP}"), &options).unwrap();
        assert_eq!(config.app, App::default());

        // Strict: stray root keys and app typos are errors.
        let options = options.with_strict(true);
        let err = load_sectioned::<App>(
            &format!("stray = 1\n{HTTP}[app]\napi_kye = \"k\"\n"),
            &options,
        )
        .unwrap_err();
        let mut paths = unknown_paths(err);
        paths.sort();
        assert_eq!(
            paths,
            vec!["app.api_kye (did you mean `api_key`?)", "stray"]
        );
    }

    #[test]
    fn deny_unknown_fields_works_in_app_table() {
        #[derive(Debug, Clone, Default, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Strict {
            #[serde(default)]
            #[allow(dead_code)]
            a: u32,
        }
        let options = LoadOptions::default().with_app_section(AppSection::Table("app".into()));
        assert!(load_sectioned::<Strict>(&format!("{HTTP}[app]\nb = 1\n"), &options).is_err());
    }

    #[cfg(not(feature = "postgres"))]
    #[test]
    fn compiled_out_section_names_the_feature() {
        let err = strict::<()>(&format!("{HTTP}[database]\nurl = \"x\"\n")).unwrap_err();
        assert_eq!(
            unknown_paths(err),
            vec!["database (requires the \"postgres\" feature)"]
        );
    }

    #[test]
    fn section_errors_name_the_section() {
        let err = strict::<()>("[http]\nbind_port = 1\n").unwrap_err();
        match err {
            LoadError::Section(message) => {
                assert!(message.starts_with("[http]:"), "{message}");
                assert!(message.contains("max_payload_size_bytes"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn legacy_middleware_form_is_migrated() {
        let config: Config = strict(&format!("{HTTP}Exclude = [\"cors\"]\n")).unwrap();
        assert!(matches!(
            config.http.middleware,
            Some(crate::HttpMiddlewareConfig::Exclude(ref v)) if v == &[crate::HttpMiddleware::Cors]
        ));
    }
}
