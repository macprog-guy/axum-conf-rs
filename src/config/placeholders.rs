//! `{{ VAR }}` placeholders in TOML configuration: scanning, substitution, and
//! dry runs.
//!
//! Configuration files may reference environment variables with `{{ VAR }}`.
//! This module replaces the old regex substitution with a small lexer that
//! understands TOML's lexical structure. That makes it possible to:
//!
//! - **skip comments**: a placeholder inside `# ...` is left untouched;
//! - **substitute safely for the context**: a value placed in a `"basic"` string
//!   is TOML-escaped, a value that cannot be represented in a `'literal'` string
//!   is rejected, and a value in a bare position must be a single TOML scalar.
//!   A value can never inject keys or tables;
//! - **fail on unset variables**, reporting every missing variable at once;
//! - **type placeholders**: `{{ PORT:int }}`, `{{ RATIO:float }}`,
//!   `{{ DEBUG:bool }}`, `{{ NAME:str }}`;
//! - **expose the scan and a dry run**, so tools such as a config checker do not
//!   need their own lexer.
//!
//! # Syntax
//!
//! ```text
//! {{ NAME }}                 required; NAME is [A-Z0-9_]+
//! {{ NAME:int }}             required, must be an integer   (types: str, int, float, bool)
//! {{ NAME | "default" }}     default used when NAME is unset (quoted, with \" and \\ escapes)
//! {{ NAME:int | 8080 }}      bare defaults are allowed too
//! {{ NAME? }}                optional: unset becomes "" (only valid inside a string)
//! ```
//!
//! A `{{` that is not followed by an upper-case name is ordinary text. Once a
//! name is seen, the rest must be well formed, so typos such as
//! `{{ PORT:integer }}` are reported rather than silently left in place.
//!
//! Placeholder **values are never included in errors or reports**; only names,
//! positions, and contexts are.
//!
//! # Example
//!
//! ```rust
//! use axum_conf::config::placeholders::{placeholders, substitute, PlaceholderContext};
//!
//! let text = r#"
//! ## bind_port = {{ IGNORED_IN_COMMENT }}
//! [http]
//! bind_port = {{ PORT:int }}
//! bind_addr = "{{ ADDR | "0.0.0.0" }}"
//! "#;
//!
//! let found = placeholders(text).unwrap();
//! assert_eq!(found.len(), 2);
//! assert_eq!(found[0].name, "PORT");
//! assert_eq!(found[0].context, PlaceholderContext::BareValue);
//!
//! let out = substitute(text, |name| (name == "PORT").then(|| "8080".to_string())).unwrap();
//! assert!(out.contains("bind_port = 8080"));
//! assert!(out.contains(r#"bind_addr = "0.0.0.0""#));
//! ```

use std::{fmt, ops::Range};

/// Where in the TOML document a placeholder appears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaceholderContext {
    /// A bare value, outside any string: `port = {{ PORT }}`, or inside an array
    /// or inline table.
    BareValue,
    /// Inside a single-line basic string: `"...{{ VAR }}..."`.
    BasicString,
    /// Inside a multi-line basic string: `"""...{{ VAR }}..."""`.
    MultilineBasicString,
    /// Inside a single-line literal string: `'...{{ VAR }}...'`.
    LiteralString,
    /// Inside a multi-line literal string: `'''...{{ VAR }}...'''`.
    MultilineLiteralString,
}

impl PlaceholderContext {
    /// `true` for the four string contexts.
    #[must_use]
    pub fn is_string(self) -> bool {
        !matches!(self, Self::BareValue)
    }
}

impl fmt::Display for PlaceholderContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BareValue => "bare value",
            Self::BasicString => "basic string",
            Self::MultilineBasicString => "multi-line basic string",
            Self::LiteralString => "literal string",
            Self::MultilineLiteralString => "multi-line literal string",
        })
    }
}

/// The declared or inferred type of a placeholder's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaceholderType {
    /// No annotation. Inside a string the value is any text; in a bare position
    /// it must be a single TOML scalar (integer, float, boolean, or datetime).
    Inferred,
    /// `:str`. In a bare position the value is inserted as a quoted string.
    String,
    /// `:int`. A TOML integer.
    Integer,
    /// `:float`. A TOML float (an integer value is accepted and inserted as a float).
    Float,
    /// `:bool`. `true` or `false`.
    Bool,
}

impl PlaceholderType {
    /// The sentinel a dry run substitutes for a placeholder of this type.
    fn sentinel(self) -> &'static str {
        match self {
            Self::Integer | Self::Inferred => "0",
            Self::Float => "0.0",
            Self::Bool => "false",
            Self::String => "x",
        }
    }
}

impl fmt::Display for PlaceholderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Inferred => "inferred",
            Self::String => "str",
            Self::Integer => "int",
            Self::Float => "float",
            Self::Bool => "bool",
        })
    }
}

/// What happens when a placeholder's variable is unset.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaceholderFallback {
    /// Unset is an error (the default).
    Required,
    /// `{{ VAR | "default" }}`: the default is used.
    Default(String),
    /// `{{ VAR? }}`: unset becomes the empty string (only valid inside a string).
    Optional,
}

/// A `{{ ... }}` placeholder found in a TOML document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Placeholder {
    /// The variable name, e.g. `PORT`.
    pub name: String,
    /// Byte range of the whole `{{ ... }}` in the source text.
    pub span: Range<usize>,
    /// 1-based line of the opening `{{`.
    pub line: usize,
    /// 1-based column (in characters) of the opening `{{`.
    pub column: usize,
    /// Where in the document it appears.
    pub context: PlaceholderContext,
    /// Its declared (`:int`, ...) or inferred type.
    pub ty: PlaceholderType,
    /// What happens when the variable is unset.
    pub fallback: PlaceholderFallback,
}

/// Why a placeholder could not be scanned or substituted.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaceholderErrorKind {
    /// The placeholder is syntactically invalid (the message says why).
    Malformed(String),
    /// Placeholders are not allowed in keys or table headers.
    KeyPosition,
    /// The variable is unset and the placeholder has no default.
    Missing,
    /// The value does not parse as the placeholder's type.
    TypeMismatch(PlaceholderType),
    /// The value cannot be inserted safely in this context (the message says why).
    Unsafe(&'static str),
}

/// A placeholder problem, with its position. Never contains the variable's value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaceholderError {
    /// The variable name, when one was parsed.
    pub name: Option<String>,
    /// 1-based line.
    pub line: usize,
    /// 1-based column.
    pub column: usize,
    /// What went wrong.
    pub kind: PlaceholderErrorKind,
}

impl fmt::Display for PlaceholderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.name.as_deref().unwrap_or("placeholder");
        let at = format!("line {}, column {}", self.line, self.column);
        match &self.kind {
            PlaceholderErrorKind::Malformed(why) => {
                write!(f, "{name} ({at}): malformed placeholder: {why}")
            }
            PlaceholderErrorKind::KeyPosition => write!(
                f,
                "{name} ({at}): placeholders are not allowed in keys or table headers"
            ),
            PlaceholderErrorKind::Missing => write!(
                f,
                "{name} ({at}): environment variable is not set (add a default with \
                 `{{{{ {name} | \"...\" }}}}` or make it optional with `{{{{ {name}? }}}}`)"
            ),
            PlaceholderErrorKind::TypeMismatch(ty) => {
                write!(f, "{name} ({at}): value is not a valid {ty}")
            }
            PlaceholderErrorKind::Unsafe(why) => write!(f, "{name} ({at}): {why}"),
        }
    }
}

/// One or more placeholder problems, reported together.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlaceholderErrors(pub Vec<PlaceholderError>);

impl PlaceholderErrors {
    /// `true` when there are no errors.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The names of every unset variable, in document order (may repeat).
    pub fn missing(&self) -> impl Iterator<Item = &str> {
        self.0.iter().filter_map(|e| match e.kind {
            PlaceholderErrorKind::Missing => e.name.as_deref(),
            _ => None,
        })
    }
}

impl fmt::Display for PlaceholderErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.as_slice() {
            [] => f.write_str("no placeholder errors"),
            [one] => write!(f, "configuration placeholder error: {one}"),
            many => {
                write!(f, "{} configuration placeholder errors:", many.len())?;
                for e in many {
                    write!(f, "\n  - {e}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PlaceholderErrors {}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

/// A container the lexer is inside of, in value position.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    Array,
    InlineTable,
}

/// A scanned placeholder, or a key-position placeholder that is an error.
struct Lexed {
    placeholders: Vec<Placeholder>,
    errors: Vec<PlaceholderError>,
}

/// Maps byte offsets to 1-based (line, column) positions.
struct Positions<'a> {
    text: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        Self { text, line_starts }
    }

    fn at(&self, offset: usize) -> (usize, usize) {
        let line = self.line_starts.partition_point(|&s| s <= offset);
        let start = self.line_starts[line - 1];
        let column = self.text[start..offset].chars().count() + 1;
        (line, column)
    }
}

fn lex(text: &str) -> Lexed {
    let bytes = text.as_bytes();
    let positions = Positions::new(text);
    let mut out = Lexed {
        placeholders: Vec::new(),
        errors: Vec::new(),
    };

    let mut stack: Vec<Container> = Vec::new();
    // `false` = key position (start of a line, inside a table header, or an
    // inline table key); `true` = value position (after `=`, in an array).
    let mut in_value = false;
    let mut i = 0;

    // Handles a possible placeholder at `i` in `context` (`None` = key position).
    // Returns the offset just past it, or `None` when `{{` is ordinary text.
    let try_placeholder = |i: usize, context: Option<PlaceholderContext>, out: &mut Lexed| {
        let (line, column) = positions.at(i);
        match parse_placeholder(text, i) {
            ParseResult::NotAPlaceholder => None,
            ParseResult::Malformed { name, why, end } => {
                out.errors.push(PlaceholderError {
                    name,
                    line,
                    column,
                    kind: PlaceholderErrorKind::Malformed(why),
                });
                Some(end)
            }
            ParseResult::Ok {
                name,
                ty,
                fallback,
                end,
            } => {
                match context {
                    None => out.errors.push(PlaceholderError {
                        name: Some(name),
                        line,
                        column,
                        kind: PlaceholderErrorKind::KeyPosition,
                    }),
                    Some(context) => out.placeholders.push(Placeholder {
                        name,
                        span: i..end,
                        line,
                        column,
                        context,
                        ty,
                        fallback,
                    }),
                }
                Some(end)
            }
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        // Placeholders take precedence over `{` (an inline table cannot start `{{`).
        if b == b'{' && bytes.get(i + 1) == Some(&b'{') {
            let context = in_value.then_some(PlaceholderContext::BareValue);
            if let Some(end) = try_placeholder(i, context, &mut out) {
                i = end;
                continue;
            }
        }
        match b {
            b'#' => {
                // Comment: skip to the end of the line, placeholders included.
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'\n' => {
                if stack.is_empty() {
                    in_value = false;
                }
            }
            b'=' if !in_value => in_value = true,
            b'"' | b'\'' => {
                let multiline = bytes.get(i + 1) == Some(&b) && bytes.get(i + 2) == Some(&b);
                let (context, delim_len) = match (b, multiline) {
                    (b'"', false) => (PlaceholderContext::BasicString, 1),
                    (b'"', true) => (PlaceholderContext::MultilineBasicString, 3),
                    (_, false) => (PlaceholderContext::LiteralString, 1),
                    (_, true) => (PlaceholderContext::MultilineLiteralString, 3),
                };
                let ctx = in_value.then_some(context);
                i = scan_string(
                    text,
                    i + delim_len,
                    b,
                    multiline,
                    |at, out: &mut Lexed| try_placeholder(at, ctx, out),
                    &mut out,
                );
                continue;
            }
            b'[' if in_value => stack.push(Container::Array),
            b']' if in_value && stack.last() == Some(&Container::Array) => {
                stack.pop();
            }
            b'{' if in_value => {
                stack.push(Container::InlineTable);
                in_value = false;
            }
            b'}' if stack.last() == Some(&Container::InlineTable) => {
                stack.pop();
                in_value = true;
            }
            b',' if stack.last() == Some(&Container::InlineTable) => in_value = false,
            _ => {}
        }
        i += 1;
    }
    out
}

/// Scans a string body starting at `start` (just past the opening delimiter),
/// calling `on_open` at every `{{`. Returns the offset just past the closing
/// delimiter (or the end of input / line for an unterminated string; the TOML
/// parser reports those).
fn scan_string(
    text: &str,
    start: usize,
    quote: u8,
    multiline: bool,
    mut on_open: impl FnMut(usize, &mut Lexed) -> Option<usize>,
    out: &mut Lexed,
) -> usize {
    let bytes = text.as_bytes();
    let basic = quote == b'"';
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'{'
            && bytes.get(i + 1) == Some(&b'{')
            && let Some(end) = on_open(i, out)
        {
            i = end;
            continue;
        }
        if basic && b == b'\\' {
            i += 2;
            continue;
        }
        if !multiline && b == b'\n' {
            return i; // unterminated single-line string
        }
        if b == quote {
            if !multiline {
                return i + 1;
            }
            if bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
                // Up to two extra quotes before the closing delimiter belong to
                // the content: `""""` = `"` + `"""`.
                let mut end = i + 3;
                let mut extra = 0;
                while extra < 2 && bytes.get(end) == Some(&quote) {
                    end += 1;
                    extra += 1;
                }
                return end;
            }
        }
        i += 1;
    }
    i
}

enum ParseResult {
    NotAPlaceholder,
    Malformed {
        name: Option<String>,
        why: String,
        end: usize,
    },
    Ok {
        name: String,
        ty: PlaceholderType,
        fallback: PlaceholderFallback,
        end: usize,
    },
}

/// Parses `{{ NAME[:type][?| | default] }}` at `start` (which points at `{{`).
fn parse_placeholder(text: &str, start: usize) -> ParseResult {
    let bytes = text.as_bytes();
    let mut i = start + 2;
    let skip_ws = |i: &mut usize| {
        while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t') {
            *i += 1;
        }
    };
    skip_ws(&mut i);

    let name_start = i;
    while i < bytes.len() && matches!(bytes[i], b'A'..=b'Z' | b'0'..=b'9' | b'_') {
        i += 1;
    }
    if i == name_start {
        return ParseResult::NotAPlaceholder;
    }
    let name = text[name_start..i].to_string();

    // From here on the placeholder must be well formed. On error, resume after
    // the closing `}}` on this line if there is one, else after the name.
    let malformed = |why: &str, at: usize| {
        let line_end = text[at..].find('\n').map_or(text.len(), |n| at + n);
        let end = text[at..line_end].find("}}").map_or(at, |n| at + n + 2);
        ParseResult::Malformed {
            name: Some(name.clone()),
            why: why.to_string(),
            end,
        }
    };

    let mut ty = PlaceholderType::Inferred;
    if bytes.get(i) == Some(&b':') {
        i += 1;
        let ty_start = i;
        while i < bytes.len() && bytes[i].is_ascii_lowercase() {
            i += 1;
        }
        ty = match &text[ty_start..i] {
            "str" => PlaceholderType::String,
            "int" => PlaceholderType::Integer,
            "float" => PlaceholderType::Float,
            "bool" => PlaceholderType::Bool,
            _ => return malformed("unknown type (expected str, int, float, or bool)", ty_start),
        };
    }

    let mut fallback = PlaceholderFallback::Required;
    if bytes.get(i) == Some(&b'?') {
        i += 1;
        fallback = PlaceholderFallback::Optional;
    }
    skip_ws(&mut i);

    if bytes.get(i) == Some(&b'|') {
        if fallback == PlaceholderFallback::Optional {
            return malformed("use either `?` or a default, not both", i);
        }
        i += 1;
        skip_ws(&mut i);
        let default = if bytes.get(i) == Some(&b'"') {
            i += 1;
            let mut value = String::new();
            loop {
                match bytes.get(i) {
                    None | Some(b'\n') => return malformed("unterminated default string", i),
                    Some(b'"') => {
                        i += 1;
                        break;
                    }
                    Some(b'\\') => match bytes.get(i + 1) {
                        Some(&c @ (b'"' | b'\\')) => {
                            value.push(c as char);
                            i += 2;
                        }
                        _ => {
                            return malformed(
                                "only \\\" and \\\\ escapes are allowed in a default",
                                i,
                            );
                        }
                    },
                    Some(_) => {
                        // Push the whole (possibly multi-byte) character.
                        let ch = text[i..].chars().next().unwrap_or_default();
                        value.push(ch);
                        i += ch.len_utf8();
                    }
                }
            }
            value
        } else {
            let d_start = i;
            while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\n' | b'}') {
                i += 1;
            }
            if i == d_start {
                return malformed("missing default value after `|`", i);
            }
            text[d_start..i].to_string()
        };
        fallback = PlaceholderFallback::Default(default);
        skip_ws(&mut i);
    }

    if text[i..].starts_with("}}") {
        ParseResult::Ok {
            name,
            ty,
            fallback,
            end: i + 2,
        }
    } else {
        malformed("expected `}}`", i)
    }
}

// ---------------------------------------------------------------------------
// Value rendering
// ---------------------------------------------------------------------------

/// Escapes `value` for a TOML basic string (single- or multi-line).
fn escape_basic(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Parses `value` as a single TOML value, returning it when it is a scalar.
fn parse_scalar(value: &str) -> Option<toml::Value> {
    // Reject anything that could add structure before handing it to the parser.
    if value.trim().is_empty()
        || value.chars().any(|c| {
            matches!(
                c,
                '\n' | '\r' | '#' | '=' | '[' | ']' | '{' | '}' | ',' | '"' | '\''
            )
        })
    {
        return None;
    }
    let table: toml::Table = toml::from_str(&format!("v = {value}")).ok()?;
    if table.len() != 1 {
        return None;
    }
    match table.get("v")? {
        v @ (toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_)) => Some(v.clone()),
        _ => None,
    }
}

/// Validates `value` against the placeholder's type and renders the text to
/// insert in its context.
fn render(p: &Placeholder, value: &str) -> Result<String, PlaceholderErrorKind> {
    use PlaceholderContext as C;
    use PlaceholderType as T;

    // Type check first (independent of context).
    let typed = match p.ty {
        T::Integer => match parse_scalar(value.trim()) {
            Some(toml::Value::Integer(_)) => Some(value.trim().to_string()),
            _ => return Err(PlaceholderErrorKind::TypeMismatch(p.ty)),
        },
        T::Float => match parse_scalar(value.trim()) {
            Some(toml::Value::Float(_)) => Some(value.trim().to_string()),
            Some(toml::Value::Integer(i)) => Some(format!("{i}.0")),
            _ => return Err(PlaceholderErrorKind::TypeMismatch(p.ty)),
        },
        T::Bool => match value.trim() {
            v @ ("true" | "false") => Some(v.to_string()),
            _ => return Err(PlaceholderErrorKind::TypeMismatch(p.ty)),
        },
        T::String | T::Inferred => None,
    };

    match p.context {
        C::BareValue => match (p.ty, typed) {
            (T::String, _) => Ok(format!("\"{}\"", escape_basic(value))),
            (_, Some(t)) => Ok(t),
            (_, None) => match parse_scalar(value.trim()) {
                Some(_) => Ok(value.trim().to_string()),
                None => Err(PlaceholderErrorKind::Unsafe(
                    "a bare value must be a single TOML integer, float, boolean, or \
                     datetime; put the placeholder in quotes or annotate it `:str`",
                )),
            },
        },
        C::BasicString | C::MultilineBasicString => {
            Ok(escape_basic(&typed.unwrap_or_else(|| value.to_string())))
        }
        C::LiteralString => {
            if value.contains('\'') || value.chars().any(|c| c.is_control() && c != '\t') {
                Err(PlaceholderErrorKind::Unsafe(
                    "value contains a quote or control character, which a 'literal' \
                     string cannot hold; use a \"basic\" string instead",
                ))
            } else {
                Ok(typed.unwrap_or_else(|| value.to_string()))
            }
        }
        C::MultilineLiteralString => {
            if value.contains("'''")
                || value
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
            {
                Err(PlaceholderErrorKind::Unsafe(
                    "value contains ''' or a control character, which a '''literal''' \
                     string cannot hold; use a \"\"\"basic\"\"\" string instead",
                ))
            } else {
                Ok(typed.unwrap_or_else(|| value.to_string()))
            }
        }
    }
}

/// Resolves one placeholder: `Ok(Some(text))` to insert, or an error kind.
/// Also returns how the value was obtained, for dry runs.
fn resolve(
    p: &Placeholder,
    resolver: &impl Fn(&str) -> Option<String>,
) -> (DryRunStatus, Result<String, PlaceholderErrorKind>) {
    let (status, value) = match (resolver(&p.name), &p.fallback) {
        (Some(v), _) => (DryRunStatus::Resolved, v),
        (None, PlaceholderFallback::Default(d)) => (DryRunStatus::Defaulted, d.clone()),
        (None, PlaceholderFallback::Optional) => {
            if p.context.is_string() {
                return (DryRunStatus::OptionalUnset, Ok(String::new()));
            }
            return (
                DryRunStatus::Unsafe,
                Err(PlaceholderErrorKind::Unsafe(
                    "an optional placeholder in a bare value position has no value when \
                     unset; give it a default instead",
                )),
            );
        }
        (None, PlaceholderFallback::Required) => {
            return (DryRunStatus::Missing, Err(PlaceholderErrorKind::Missing));
        }
    };
    match render(p, &value) {
        Ok(text) => (status, Ok(text)),
        Err(kind @ PlaceholderErrorKind::TypeMismatch(_)) => {
            (DryRunStatus::TypeMismatch, Err(kind))
        }
        Err(kind) => (DryRunStatus::Unsafe, Err(kind)),
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Scans `text` for placeholders, skipping comments.
///
/// # Errors
///
/// Returns every malformed placeholder and every placeholder found in a key or
/// table header.
pub fn placeholders(text: &str) -> Result<Vec<Placeholder>, PlaceholderErrors> {
    let lexed = lex(text);
    if lexed.errors.is_empty() {
        Ok(lexed.placeholders)
    } else {
        Err(PlaceholderErrors(lexed.errors))
    }
}

/// Replaces every placeholder in `text` with its value from `resolver`
/// (`None` = unset), escaped or validated for its context.
///
/// # Errors
///
/// Returns **all** problems at once: malformed placeholders, placeholders in
/// keys, unset variables without a default, type mismatches, and values that
/// cannot be inserted safely.
pub fn substitute(
    text: &str,
    resolver: impl Fn(&str) -> Option<String>,
) -> Result<String, PlaceholderErrors> {
    let lexed = lex(text);
    let mut errors = lexed.errors;
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for p in &lexed.placeholders {
        out.push_str(&text[last..p.span.start]);
        match resolve(p, &resolver).1 {
            Ok(value) => out.push_str(&value),
            Err(kind) => errors.push(error_for(p, kind)),
        }
        last = p.span.end;
    }
    out.push_str(&text[last..]);
    if errors.is_empty() {
        Ok(out)
    } else {
        errors.sort_by_key(|e| (e.line, e.column));
        Err(PlaceholderErrors(errors))
    }
}

/// Substitutes a type-correct sentinel (or the default, when there is one) for
/// every placeholder, ignoring the environment. Used to validate a file's
/// structure when the real values are unavailable.
pub(crate) fn substitute_sentinels(text: &str) -> Result<String, PlaceholderErrors> {
    substitute_with(text, |p| match &p.fallback {
        PlaceholderFallback::Default(d) if render(p, d).is_ok() => Some(d.clone()),
        _ if p.ty == PlaceholderType::Inferred && p.context.is_string() => Some("x".to_string()),
        _ => Some(p.ty.sentinel().to_string()),
    })
}

/// Like [`substitute`] but the resolver sees the whole placeholder.
fn substitute_with(
    text: &str,
    resolver: impl Fn(&Placeholder) -> Option<String>,
) -> Result<String, PlaceholderErrors> {
    let lexed = lex(text);
    let mut errors = lexed.errors;
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for p in &lexed.placeholders {
        out.push_str(&text[last..p.span.start]);
        let value = resolver(p);
        match resolve(p, &|_: &str| value.clone()).1 {
            Ok(v) => out.push_str(&v),
            Err(kind) => errors.push(error_for(p, kind)),
        }
        last = p.span.end;
    }
    out.push_str(&text[last..]);
    if errors.is_empty() {
        Ok(out)
    } else {
        Err(PlaceholderErrors(errors))
    }
}

fn error_for(p: &Placeholder, kind: PlaceholderErrorKind) -> PlaceholderError {
    PlaceholderError {
        name: Some(p.name.clone()),
        line: p.line,
        column: p.column,
        kind,
    }
}

/// How a placeholder resolved during a [`dry_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DryRunStatus {
    /// The variable is set and its value fits the placeholder.
    Resolved,
    /// The variable is unset; the default fits the placeholder.
    Defaulted,
    /// The variable is unset and the placeholder is optional (`?`).
    OptionalUnset,
    /// The variable is unset and there is no default.
    Missing,
    /// The value (or default) does not parse as the placeholder's type.
    TypeMismatch,
    /// The value (or default) cannot be inserted safely in this context.
    Unsafe,
}

impl DryRunStatus {
    /// `true` when substitution would succeed for this placeholder.
    #[must_use]
    pub fn is_ok(self) -> bool {
        matches!(self, Self::Resolved | Self::Defaulted | Self::OptionalUnset)
    }
}

/// One placeholder's outcome in a [`dry_run`]. Never holds the value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DryRunEntry {
    /// The placeholder.
    pub placeholder: Placeholder,
    /// How it resolved.
    pub status: DryRunStatus,
}

/// The result of a [`dry_run`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DryRunReport {
    /// One entry per placeholder, in document order.
    pub entries: Vec<DryRunEntry>,
    /// Every problem [`substitute`] would report, in document order.
    pub errors: PlaceholderErrors,
}

impl DryRunReport {
    /// `true` when substitution would succeed.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Reports how every placeholder in `text` would resolve, without producing
/// the substituted text and without exposing any value.
///
/// ```rust
/// use axum_conf::config::placeholders::{dry_run, DryRunStatus};
///
/// let report = dry_run(r#"url = "{{ DATABASE_URL }}""#, |_| None);
/// assert!(!report.is_ok());
/// assert_eq!(report.entries[0].status, DryRunStatus::Missing);
/// ```
pub fn dry_run(text: &str, resolver: impl Fn(&str) -> Option<String>) -> DryRunReport {
    let lexed = lex(text);
    let mut errors = lexed.errors;
    let entries = lexed
        .placeholders
        .into_iter()
        .map(|p| {
            let (status, result) = resolve(&p, &resolver);
            if let Err(kind) = result {
                errors.push(error_for(&p, kind));
            }
            DryRunEntry {
                placeholder: p,
                status,
            }
        })
        .collect();
    errors.sort_by_key(|e| (e.line, e.column));
    DryRunReport {
        entries,
        errors: PlaceholderErrors(errors),
    }
}

/// The environment resolver used when loading configuration.
///
/// With `AXUM_CONF_LEGACY_PLACEHOLDERS=1`, an unset variable resolves to the
/// empty string (the pre-0.9 behaviour) and a deprecation warning is logged.
/// This escape hatch will be removed in 0.10.
pub(crate) fn env_resolver(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) => Some(v),
        Err(_) if legacy_placeholders() => {
            tracing::warn!(
                variable = %name,
                "environment variable not set; substituting an empty string because \
                 AXUM_CONF_LEGACY_PLACEHOLDERS is set (deprecated, removed in 0.10: \
                 use `{{{{ VAR? }}}}` or a default instead)"
            );
            Some(String::new())
        }
        Err(_) => None,
    }
}

fn legacy_placeholders() -> bool {
    std::env::var("AXUM_CONF_LEGACY_PLACEHOLDERS").is_ok_and(|v| v == "1" || v == "true")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn kinds(errs: &PlaceholderErrors) -> Vec<&PlaceholderErrorKind> {
        errs.0.iter().map(|e| &e.kind).collect()
    }

    // ---- scanning -------------------------------------------------------

    #[test]
    fn scans_contexts() {
        let text = r#"
a = {{ A }}
b = "x{{ B }}y"
c = 'x{{ C }}y'
d = """
{{ D }}"""
e = '''{{ E }}'''
f = [1, {{ F }}]
g = { k = {{ G }}, s = "{{ H }}" }
"#;
        let found = placeholders(text).unwrap();
        let got: Vec<_> = found.iter().map(|p| (p.name.as_str(), p.context)).collect();
        use PlaceholderContext as C;
        assert_eq!(
            got,
            vec![
                ("A", C::BareValue),
                ("B", C::BasicString),
                ("C", C::LiteralString),
                ("D", C::MultilineBasicString),
                ("E", C::MultilineLiteralString),
                ("F", C::BareValue),
                ("G", C::BareValue),
                ("H", C::BasicString),
            ]
        );
    }

    #[test]
    fn positions_are_one_based() {
        let found = placeholders("x = 1\ny = \"é{{ VAR }}\"").unwrap();
        assert_eq!((found[0].line, found[0].column), (2, 7));
        assert_eq!(
            &"x = 1\ny = \"é{{ VAR }}\""[found[0].span.clone()],
            "{{ VAR }}"
        );
    }

    #[test]
    fn comments_are_skipped() {
        let text =
            "# {{ IN_COMMENT }}\na = 1 # trailing {{ ALSO }}\nb = \"# not a comment {{ REAL }}\"\n";
        let names: Vec<_> = placeholders(text)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, vec!["REAL"]);
    }

    #[test]
    fn comment_placeholder_with_newline_value_cannot_inject() {
        // The Copilot finding: a newline in a commented placeholder's value used
        // to end the comment and inject TOML.
        let text = "# token = {{ TOKEN }}\n[http]\nbind_port = 80\n";
        let out = substitute(text, env(&[("TOKEN", "x\n[evil]\nk = 1")])).unwrap();
        assert_eq!(out, text, "comments are left untouched");
        let parsed: toml::Table = toml::from_str(&out).unwrap();
        assert!(!parsed.contains_key("evil"));
    }

    #[test]
    fn hash_inside_strings_is_not_a_comment() {
        let text = "a = \"#{{ A }}\"\nb = '#{{ B }}'\n";
        assert_eq!(placeholders(text).unwrap().len(), 2);
    }

    #[test]
    fn escaped_quote_does_not_end_basic_string() {
        let text = r#"a = "x\" {{ A }} y""#;
        assert_eq!(
            placeholders(text).unwrap()[0].context,
            PlaceholderContext::BasicString
        );
    }

    #[test]
    fn multiline_string_with_extra_closing_quotes() {
        let text = "a = \"\"\"x\"\"\"\"\nb = {{ B }}\n";
        let found = placeholders(text).unwrap();
        assert_eq!(found[0].context, PlaceholderContext::BareValue);
    }

    #[test]
    fn key_and_header_placeholders_are_errors() {
        let errs =
            placeholders("{{ KEY }} = 1\n[{{ TABLE }}]\n\"{{ QUOTED }}\" = 2\n").unwrap_err();
        assert_eq!(errs.0.len(), 3);
        assert!(
            errs.0
                .iter()
                .all(|e| e.kind == PlaceholderErrorKind::KeyPosition)
        );
    }

    #[test]
    fn inline_table_key_is_key_position() {
        let errs = placeholders("t = { {{ K }} = 1 }\n").unwrap_err();
        assert_eq!(kinds(&errs), vec![&PlaceholderErrorKind::KeyPosition]);
    }

    #[test]
    fn non_placeholder_braces_are_text() {
        let text = "a = \"{{ lowercase }} {{}} {{ 1x\"\nb = { c = 1 }\n";
        // `{{ 1x` starts with a digit, which is a valid name char; "1" is the
        // name, then "x" is malformed.
        let errs = placeholders(text).unwrap_err();
        assert_eq!(errs.0.len(), 1);
        let ok = "a = \"{{ lowercase }} {{}}\"\nb = { c = 1 }\n";
        assert!(placeholders(ok).unwrap().is_empty());
    }

    #[test]
    fn parses_types_defaults_and_optional() {
        let text = r#"a = {{ A:int }}
b = "{{ B:str | "dflt \"q\" \\" }}"
c = {{ C:bool | true }}
d = "{{ D? }}"
e = "{{D:float?}}"
"#;
        let f = placeholders(text).unwrap();
        assert_eq!(f[0].ty, PlaceholderType::Integer);
        assert_eq!(f[0].fallback, PlaceholderFallback::Required);
        assert_eq!(f[1].ty, PlaceholderType::String);
        assert_eq!(
            f[1].fallback,
            PlaceholderFallback::Default("dflt \"q\" \\".into())
        );
        assert_eq!(f[2].fallback, PlaceholderFallback::Default("true".into()));
        assert_eq!(f[3].fallback, PlaceholderFallback::Optional);
        assert_eq!(f[4].ty, PlaceholderType::Float);
        assert_eq!(f[4].fallback, PlaceholderFallback::Optional);
    }

    #[test]
    fn malformed_placeholders_are_reported() {
        for bad in [
            "a = {{ PORT:integer }}",
            "a = {{ PORT",
            "a = \"{{ X | \"unterminated }}\"",
            "a = {{ X? | \"d\" }}",
            "a = {{ X | }}",
        ] {
            let errs = placeholders(bad).unwrap_err();
            assert!(
                matches!(errs.0[0].kind, PlaceholderErrorKind::Malformed(_)),
                "{bad}: {errs}"
            );
        }
    }

    // ---- substitution ---------------------------------------------------

    #[test]
    fn substitutes_and_escapes_basic_strings() {
        let out = substitute(r#"a = "<{{ V }}>""#, env(&[("V", "q\"\\\n\t\u{1}")])).unwrap();
        assert_eq!(out, r#"a = "<q\"\\\n\t\u0001>""#);
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t["a"].as_str(), Some("<q\"\\\n\t\u{1}>"));
    }

    #[test]
    fn string_breakout_is_neutralized() {
        let out = substitute("a = \"{{ V }}\"\n", env(&[("V", "x\"\n[evil]\nk = \"1")])).unwrap();
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t["a"].as_str(), Some("x\"\n[evil]\nk = \"1"));
    }

    #[test]
    fn literal_string_rejects_quotes_and_newlines() {
        let errs = substitute("a = '{{ V }}'", env(&[("V", "it's")])).unwrap_err();
        assert!(matches!(errs.0[0].kind, PlaceholderErrorKind::Unsafe(_)));
        let errs = substitute("a = '{{ V }}'", env(&[("V", "a\nb")])).unwrap_err();
        assert!(matches!(errs.0[0].kind, PlaceholderErrorKind::Unsafe(_)));
        assert_eq!(
            substitute("a = '{{ V }}'", env(&[("V", "C:\\path")])).unwrap(),
            "a = 'C:\\path'"
        );
    }

    #[test]
    fn multiline_literal_allows_newlines_but_not_triple_quotes() {
        assert!(substitute("a = '''{{ V }}'''", env(&[("V", "a\nb")])).is_ok());
        assert!(substitute("a = '''{{ V }}'''", env(&[("V", "a'''b")])).is_err());
    }

    #[test]
    fn bare_values_must_be_scalars() {
        assert_eq!(
            substitute("a = {{ V }}", env(&[("V", "8080")])).unwrap(),
            "a = 8080"
        );
        assert_eq!(
            substitute("a = {{ V }}", env(&[("V", "true")])).unwrap(),
            "a = true"
        );
        assert_eq!(
            substitute("a = {{ V }}", env(&[("V", "1.5")])).unwrap(),
            "a = 1.5"
        );
        for bad in ["abc", "1\nb = 2", "1 # c", "[1]", "{}", "\"s\"", "", "1, 2"] {
            let errs = substitute("a = {{ V }}", env(&[("V", bad)])).unwrap_err();
            assert!(
                matches!(errs.0[0].kind, PlaceholderErrorKind::Unsafe(_)),
                "{bad:?} should be unsafe"
            );
        }
    }

    #[test]
    fn bare_str_is_quoted() {
        let out = substitute("a = {{ V:str }}", env(&[("V", "hello \"x\"")])).unwrap();
        assert_eq!(out, r#"a = "hello \"x\"""#);
    }

    #[test]
    fn typed_values_are_checked() {
        let errs = substitute("a = {{ P:int }}", env(&[("P", "80a")])).unwrap_err();
        assert_eq!(
            kinds(&errs),
            vec![&PlaceholderErrorKind::TypeMismatch(
                PlaceholderType::Integer
            )]
        );
        assert!(substitute("a = {{ P:bool }}", env(&[("P", "yes")])).is_err());
        assert_eq!(
            substitute("a = {{ P:float }}", env(&[("P", "2")])).unwrap(),
            "a = 2.0"
        );
        // Typed placeholders inside strings are checked too, then inserted as text.
        assert!(substitute("a = \"{{ P:int }}\"", env(&[("P", "x")])).is_err());
        assert_eq!(
            substitute("a = \"{{ P:int }}\"", env(&[("P", " 42 ")])).unwrap(),
            "a = \"42\""
        );
    }

    #[test]
    fn unset_variables_fail_and_are_all_reported() {
        let text = "a = \"{{ ONE }}\"\nb = {{ TWO:int }}\nc = \"{{ THREE }}\"\n";
        let errs = substitute(text, env(&[("THREE", "ok")])).unwrap_err();
        let missing: Vec<_> = errs.missing().collect();
        assert_eq!(missing, vec!["ONE", "TWO"]);
        let message = errs.to_string();
        assert!(message.contains("ONE (line 1, column 6)"), "{message}");
        assert!(message.contains("TWO (line 2"), "{message}");
    }

    #[test]
    fn defaults_and_optional() {
        let text = "a = \"{{ A | \"x\" }}\"\nb = {{ B:int | 3000 }}\nc = \"{{ C? }}\"\n";
        assert_eq!(
            substitute(text, env(&[])).unwrap(),
            "a = \"x\"\nb = 3000\nc = \"\"\n"
        );
        // Optional in a bare position has no representable empty value.
        assert!(substitute("a = {{ A? }}", env(&[])).is_err());
        // A default is still type-checked.
        assert!(substitute("a = {{ A:int | abc }}", env(&[])).is_err());
    }

    #[test]
    fn errors_never_contain_values() {
        let errs = substitute(
            "a = {{ A:int }}\nb = '{{ B }}'\nc = {{ C }}\n",
            env(&[("A", "SECRET1"), ("B", "SECRET'2"), ("C", "SECRET3")]),
        )
        .unwrap_err();
        let message = errs.to_string();
        assert_eq!(errs.0.len(), 3);
        assert!(!message.contains("SECRET"), "{message}");
    }

    #[test]
    fn substituted_values_are_not_expanded_again() {
        let out = substitute("a = \"{{ A }}\"", env(&[("A", "{{ B }}"), ("B", "nope")])).unwrap();
        assert_eq!(out, "a = \"{{ B }}\"");
    }

    #[test]
    fn dry_run_reports_statuses_without_values() {
        let text = "a = \"{{ SET }}\"\nb = \"{{ DEF | \"d\" }}\"\nc = \"{{ OPT? }}\"\nd = \"{{ MISSING }}\"\ne = {{ BAD:int }}\n";
        let report = dry_run(text, env(&[("SET", "s"), ("BAD", "x")]));
        let statuses: Vec<_> = report.entries.iter().map(|e| e.status).collect();
        assert_eq!(
            statuses,
            vec![
                DryRunStatus::Resolved,
                DryRunStatus::Defaulted,
                DryRunStatus::OptionalUnset,
                DryRunStatus::Missing,
                DryRunStatus::TypeMismatch,
            ]
        );
        assert!(!report.is_ok());
        assert_eq!(report.errors.0.len(), 2);
    }

    #[test]
    fn sentinels_follow_types_and_defaults() {
        let text = "a = {{ A:int }}\nb = {{ B:bool }}\nc = \"{{ C }}\"\nd = {{ D:float }}\ne = {{ E | 7 }}\n";
        assert_eq!(
            substitute_sentinels(text).unwrap(),
            "a = 0\nb = false\nc = \"x\"\nd = 0.0\ne = 7\n"
        );
    }

    proptest! {
        /// Any value substituted into a basic string round-trips exactly and
        /// never adds keys.
        #[test]
        fn basic_string_round_trips(value in any::<String>()) {
            let text = "a = \"{{ V }}\"\nb = 1\n";
            let out = substitute(text, |_| Some(value.clone())).unwrap();
            let t: toml::Table = toml::from_str(&out).unwrap();
            prop_assert_eq!(t.len(), 2);
            prop_assert_eq!(t["a"].as_str(), Some(value.as_str()));
        }

        /// Same for multi-line basic strings.
        #[test]
        fn multiline_basic_string_round_trips(value in any::<String>()) {
            let text = "a = \"\"\"{{ V }}\"\"\"\nb = 1\n";
            let out = substitute(text, |_| Some(value.clone())).unwrap();
            let t: toml::Table = toml::from_str(&out).unwrap();
            prop_assert_eq!(t.len(), 2);
            prop_assert_eq!(t["a"].as_str(), Some(value.as_str()));
        }

        /// A value in any position either is rejected or yields a document with
        /// exactly the original keys.
        #[test]
        fn no_position_can_inject_keys(value in "[ -~\\n]{0,24}") {
            for text in ["a = {{ V }}\nb = 1\n", "a = '{{ V }}'\nb = 1\n", "a = '''{{ V }}'''\nb = 1\n", "a = [{{ V }}]\nb = 1\n"] {
                if let Ok(out) = substitute(text, |_| Some(value.clone()))
                    && let Ok(t) = toml::from_str::<toml::Table>(&out)
                {
                    prop_assert_eq!(t.len(), 2, "{} with {:?}", text, value);
                }
            }
        }

        /// Text without `{{` passes through unchanged.
        #[test]
        fn text_without_placeholders_is_unchanged(s in "[^{]*") {
            prop_assert_eq!(substitute(&s, |_| None).unwrap(), s);
        }
    }
}
