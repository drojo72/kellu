//! Configuration: packaged defaults merged with an optional user `config.toml`.
//!
//! Design rules (see SECURITY.md, T11):
//!
//! * Configuration is data, never code, and never holds secrets. Keys that look like secrets are
//!   rejected, with a pointer to the keyring.
//! * A tampered configuration could redirect API traffic, so the user file must be a regular file
//!   owned by the current user and not writable by group or others, endpoints must use HTTPS
//!   (plain HTTP only for localhost), and unknown keys are errors rather than silently ignored.
//! * Loading has no side effects: nothing is created, and there are no global singletons.
//! * The TOML is read as a plain table and validated by hand, so every error names the exact key
//!   and never echoes a value (a secret pasted into the wrong place must not end up in an error).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};

use kellu_common::net::endpoint_problem;
use kellu_common::text::{strip_control_chars, truncate};
use kellu_common::{KelluError, Result, paths};
use kellu_providers::types::{ProviderConfig, ProviderKind};
use toml::{Table, Value};

use crate::log::{LogLevel, LogSettings};

/// File name of the user configuration inside the config directory.
pub const CONFIG_FILENAME: &str = "config.toml";
/// Largest user configuration file that is read.
pub const MAX_CONFIG_BYTES: u64 = 256 * 1024;
/// Route used for task types that have no route of their own.
pub const FALLBACK_ROUTE: &str = "general";

const DEFAULTS: &str = include_str!("defaults.toml");

const TOP_KEYS: &[&str] = &[
    "providers",
    "routing",
    "router",
    "logging",
    "sessions",
    "sandbox",
    "lsp",
    "ai",
    "usage",
    "models",
];
const PROVIDER_KEYS: &[&str] = &[
    "kind",
    "base_url",
    "model",
    "timeout_s",
    "keyring_name",
    "price_unit",
    "price_input_per_mtok",
    "price_output_per_mtok",
];
const USAGE_KEYS: &[&str] = &["ledger"];
/// Highest price accepted, per million tokens, in the service's own unit. Anything above is a typo.
const MAX_PRICE: f64 = 1_000_000.0;
const MAX_UNIT_LEN: usize = 12;
const ROUTE_KEYS: &[&str] = &["primary", "backup", "free_first"];
const PROFILE_KEYS: &[&str] = &[
    "free",
    "enabled",
    "max_output_tokens",
    "timeout_s",
    "price_unit",
    "price_input_per_mtok",
    "price_output_per_mtok",
];
/// Largest answer cap a profile may declare (a larger figure is a typo).
const MAX_DECLARED_TOKENS: i64 = 10_000_000;
const ROUTER_KEYS: &[&str] = &["total_timeout_s"];
const LOGGING_KEYS: &[&str] = &["level", "max_bytes", "backups"];
const SESSIONS_KEYS: &[&str] = &["enabled", "max_entry_chars"];
const SANDBOX_KEYS: &[&str] = &["require_patched_bwrap"];
const LSP_KEYS: &[&str] = &["hover", "completion"];
const AI_KEYS: &[&str] = &["enabled", "disabled_languages", "disabled_globs"];
const MAX_AI_ENTRIES: usize = 64;
const MAX_LANGUAGE_LEN: usize = 30;

const SECRET_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
    "bearer",
];
const SECRET_SUFFIXES: &[&str] = &["_api_key", "_apikey", "_token", "_secret", "_password"];

/// Ordered provider chain for a task type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    primary: String,
    backup: Vec<String>,
    free_first: bool,
}

impl Route {
    /// The provider tried first.
    #[must_use]
    pub fn primary(&self) -> &str {
        &self.primary
    }

    /// Whether the free entries were moved to the front when the chain was built.
    #[must_use]
    pub fn free_first(&self) -> bool {
        self.free_first
    }

    /// Providers to try, in order, after the primary one.
    #[must_use]
    pub fn backup(&self) -> &[String] {
        &self.backup
    }

    /// Providers to try, in order: the primary one, then the backups.
    pub fn chain(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.primary.as_str()).chain(self.backup.iter().map(String::as_str))
    }
}

/// What the user says about one provider or one `provider/model` entry (`[models."..."]`). Kellu
/// never guesses these: they come from the person or from their own pricing page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// Declared free to use; `None` falls back to a price of zero, if one is set.
    pub free: Option<bool>,
    /// Out of every route when false (default true).
    pub enabled: bool,
    /// Largest answer the entry can give: a request for more skips it.
    pub max_output_tokens: Option<u32>,
    /// Seconds to wait for this entry (a model that thinks first needs longer than the provider's
    /// default); `None` keeps the provider's own.
    pub timeout_s: Option<u32>,
}

/// Limits for the provider router.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouterConfig {
    /// Total time budget for one request across all providers, in seconds.
    pub total_timeout_s: f64,
}

/// Session log settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionsConfig {
    /// Whether sessions are written at all.
    pub enabled: bool,
    /// Longest entry written, in characters.
    pub max_entry_chars: usize,
}

/// Sandbox settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxConfig {
    /// Refuse a bubblewrap older than 0.12.0 (strict mode). Off by default: older versions are
    /// allowed with a warning from `kellu doctor`, because Kellu never creates mount points inside
    /// a project tree.
    pub require_patched_bwrap: bool,
}

/// Kate LSP settings. Both features send code to a model provider, and an editor asks for hovers
/// and completions on its own (a mouse pause, a typed identifier), so each one is opt-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LspConfig {
    /// Explain the symbol under the cursor with a model (`textDocument/hover`).
    pub hover: bool,
    /// Complete code at the cursor with a model (`textDocument/completion`).
    pub completion: bool,
}

/// The AI switch: when and where code may be sent to a model at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConfig {
    /// Master switch. Off means nothing is ever sent.
    pub enabled: bool,
    /// Language ids (lowercase) for which nothing is sent.
    pub disabled_languages: Vec<String>,
    /// Globs, relative to the project root, for which nothing is sent. Same syntax as the deny
    /// rules, which always apply as well.
    pub disabled_globs: Vec<String>,
}

/// What a service charges, in its own unit, as the person wrote it in the configuration. Shown for
/// information only: Kellu never converts between units and never charges anything.
#[derive(Debug, Clone, PartialEq)]
pub struct Price {
    /// The unit as the service shows it (`USD`, `credits`, `EUR`...): a short plain word.
    pub unit: String,
    /// Per million prompt tokens.
    pub input_per_mtok: f64,
    /// Per million answer tokens.
    pub output_per_mtok: f64,
}

impl Price {
    /// The cost of a request in millionths of the unit, rounded up. Per million tokens times
    /// tokens is already millionths, so no division is needed.
    #[must_use]
    pub fn cost_micro(&self, prompt_tokens: u64, completion_tokens: u64) -> u64 {
        let micro = prompt_tokens as f64 * self.input_per_mtok
            + completion_tokens as f64 * self.output_per_mtok;
        // Saturating float-to-integer conversion: a NaN or a huge value cannot wrap.
        micro.max(0.0).ceil() as u64
    }
}

/// The local usage record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageConfig {
    /// Keep a local record of every model request (numbers only, never any text).
    pub ledger: bool,
}

/// Validated, immutable configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    providers: BTreeMap<String, ProviderConfig>,
    routing: BTreeMap<String, Route>,
    fallback: Route,
    router: RouterConfig,
    logging: LogSettings,
    sessions: SessionsConfig,
    sandbox: SandboxConfig,
    lsp: LspConfig,
    ai: AiConfig,
    usage: UsageConfig,
    prices: BTreeMap<String, Price>,
    profiles: BTreeMap<String, Profile>,
    derived: BTreeSet<String>,
    source: Option<PathBuf>,
}

impl Config {
    /// Providers by name.
    #[must_use]
    pub fn providers(&self) -> &BTreeMap<String, ProviderConfig> {
        &self.providers
    }

    /// Routes by task type.
    #[must_use]
    pub fn routing(&self) -> &BTreeMap<String, Route> {
        &self.routing
    }

    /// The route for `task`, or the `general` route when the task has none.
    #[must_use]
    pub fn route(&self, task: &str) -> &Route {
        self.routing.get(task).unwrap_or(&self.fallback)
    }

    /// Router limits.
    #[must_use]
    pub fn router(&self) -> &RouterConfig {
        &self.router
    }

    /// Application log settings.
    #[must_use]
    pub fn logging(&self) -> &LogSettings {
        &self.logging
    }

    /// Session log settings.
    #[must_use]
    pub fn sessions(&self) -> &SessionsConfig {
        &self.sessions
    }

    /// Sandbox settings.
    #[must_use]
    pub fn sandbox(&self) -> &SandboxConfig {
        &self.sandbox
    }

    /// Kate LSP settings.
    #[must_use]
    pub fn lsp(&self) -> &LspConfig {
        &self.lsp
    }

    /// The AI switch settings.
    #[must_use]
    pub fn ai(&self) -> &AiConfig {
        &self.ai
    }

    /// The local usage record settings.
    #[must_use]
    pub fn usage(&self) -> &UsageConfig {
        &self.usage
    }

    /// What the provider `name` charges, if the configuration says (`None` is "unknown", never
    /// "free").
    #[must_use]
    pub fn price(&self, name: &str) -> Option<&Price> {
        self.prices.get(name)
    }

    /// The declared profile of a provider or `provider/model` entry, if any.
    #[must_use]
    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.get(name)
    }

    /// Whether `name` is a `provider/model` entry made from a route, not a provider of its own.
    #[must_use]
    pub fn is_derived(&self, name: &str) -> bool {
        self.derived.contains(name)
    }

    /// Entries (providers or `provider/model`) declared out of every route, sorted.
    #[must_use]
    pub fn disabled(&self) -> Vec<&str> {
        self.profiles
            .iter()
            .filter(|(_, profile)| !profile.enabled)
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Whether the entry is free: what the profile declares, else a price of zero. Unknown is
    /// not free.
    #[must_use]
    pub fn is_free(&self, name: &str) -> bool {
        match self.profiles.get(name).and_then(|p| p.free) {
            Some(declared) => declared,
            None => self
                .prices
                .get(name)
                .is_some_and(|p| p.input_per_mtok == 0.0 && p.output_per_mtok == 0.0),
        }
    }

    /// The user file that was applied, if there was one.
    #[must_use]
    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }
}

// --------------------------------------------------------------------- helpers ----

/// Make a key or name from the file safe to show: no control characters, bounded length.
fn show(text: &str) -> String {
    let limit = std::num::NonZeroUsize::MIN.saturating_add(39);
    strip_control_chars(&truncate(text, limit))
}

fn error_at(location: &str, message: impl Display) -> KelluError {
    KelluError::config(format!("{location}: {message}"))
}

fn as_table<'a>(value: &'a Value, location: &str) -> Result<&'a Table> {
    value
        .as_table()
        .ok_or_else(|| error_at(location, "expected a table"))
}

fn section<'a>(table: &'a Table, key: &str) -> Result<Option<&'a Table>> {
    table.get(key).map(|v| as_table(v, key)).transpose()
}

fn check_keys(table: &Table, allowed: &[&str], location: &str) -> Result<()> {
    let mut unknown: Vec<String> = table
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| show(key))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort();
    Err(error_at(
        location,
        format!("unknown key(s): {}", unknown.join(", ")),
    ))
}

fn is_secret_key(key: &str) -> bool {
    let low = key.to_ascii_lowercase();
    SECRET_KEYS.contains(&low.as_str()) || SECRET_SUFFIXES.iter().any(|s| low.ends_with(s))
}

fn reject_secret_keys(value: &Value, location: &str) -> Result<()> {
    match value {
        Value::Table(table) => {
            for (key, inner) in table {
                let here = format!("{location}.{}", show(key));
                if is_secret_key(key) {
                    return Err(error_at(
                        &here,
                        "secrets must not be stored in the configuration; \
                         use `kellu keys set` to store them in the keyring",
                    ));
                }
                reject_secret_keys(inner, &here)?;
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                reject_secret_keys(item, &format!("{location}[{index}]"))?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn deep_merge(base: &Table, over: &Table) -> Table {
    let mut merged = base.clone();
    for (key, right) in over {
        let value = match (merged.get(key), right) {
            (Some(Value::Table(left)), Value::Table(right)) => {
                Value::Table(deep_merge(left, right))
            }
            _ => right.clone(),
        };
        merged.insert(key.clone(), value);
    }
    merged
}

fn get_str<'a>(table: &'a Table, key: &str, location: &str) -> Result<&'a str> {
    match table.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text),
        _ => Err(error_at(
            &format!("{location}.{key}"),
            "expected a non-empty string",
        )),
    }
}

fn get_int(table: &Table, key: &str, location: &str, low: i64, high: i64) -> Result<i64> {
    match table.get(key) {
        Some(Value::Integer(n)) if (low..=high).contains(n) => Ok(*n),
        _ => Err(error_at(
            &format!("{location}.{key}"),
            format!("expected an integer between {low} and {high}"),
        )),
    }
}

fn get_number(table: &Table, key: &str, location: &str, low: f64, high: f64) -> Result<f64> {
    let number = match table.get(key) {
        Some(Value::Integer(n)) => Some(*n as f64),
        Some(Value::Float(f)) => Some(*f),
        _ => None,
    };
    number.filter(|n| (low..=high).contains(n)).ok_or_else(|| {
        error_at(
            &format!("{location}.{key}"),
            format!("expected a number between {low} and {high}"),
        )
    })
}

fn get_bool(table: &Table, key: &str, location: &str) -> Result<bool> {
    match table.get(key) {
        Some(Value::Boolean(flag)) => Ok(*flag),
        _ => Err(error_at(
            &format!("{location}.{key}"),
            "expected true or false",
        )),
    }
}

/// A list of strings, at most [`MAX_AI_ENTRIES`] long. A missing key is an empty list.
fn get_string_list(table: &Table, key: &str, location: &str) -> Result<Vec<String>> {
    let path = format!("{location}.{key}");
    let items = match table.get(key) {
        None => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(error_at(&path, "expected a list of strings")),
    };
    if items.len() > MAX_AI_ENTRIES {
        return Err(error_at(&path, format!("at most {MAX_AI_ENTRIES} entries")));
    }
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| error_at(&path, "expected a list of strings"))
}

/// A language id as editors report it: a short ASCII word.
fn is_valid_language(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LANGUAGE_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'#' | b'.' | b'_'))
}

fn parse_ai(table: &Table) -> Result<AiConfig> {
    check_keys(table, AI_KEYS, "ai")?;
    let disabled_languages = get_string_list(table, "disabled_languages", "ai")?
        .into_iter()
        .map(|id| {
            if is_valid_language(&id) {
                Ok(id.to_ascii_lowercase())
            } else {
                Err(error_at(
                    "ai.disabled_languages",
                    format!(
                        "`{}` is not a language id (a short word such as `rust`)",
                        show(&id)
                    ),
                ))
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let disabled_globs = get_string_list(table, "disabled_globs", "ai")?;
    // The same validation as the deny rules: relative, no `..`, no backslash.
    kellu_security::DenyGlobs::with_user_patterns(&disabled_globs).map_err(|_| {
        error_at(
            "ai.disabled_globs",
            "expected relative globs (no leading `/`, no `..`, no backslash, at most 128 characters)",
        )
    })?;
    Ok(AiConfig {
        enabled: get_bool(table, "enabled", "ai")?,
        disabled_languages,
        disabled_globs,
    })
}

/// `^[a-z][a-z0-9_-]{0,31}$`
fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn check_name<'a>(name: &'a str, location: &str) -> Result<&'a str> {
    if is_valid_name(name) {
        Ok(name)
    } else {
        Err(error_at(
            location,
            format!(
                "invalid name {:?} (use a-z, 0-9, _ or -; max 32)",
                show(name)
            ),
        ))
    }
}

// --------------------------------------------------------------------- parsing ----

fn parse_provider(name: &str, raw: &Value) -> Result<(ProviderConfig, Option<Price>)> {
    let location = format!("providers.{}", check_name(name, "providers")?);
    let table = as_table(raw, &location)?;
    check_keys(table, PROVIDER_KEYS, &location)?;

    let kind_name = get_str(table, "kind", &location)?;
    let kind = ProviderKind::parse(kind_name).ok_or_else(|| {
        let names: Vec<_> = ProviderKind::ALL.iter().map(|k| k.as_str()).collect();
        error_at(
            &format!("{location}.kind"),
            format!("must be one of {}", names.join(", ")),
        )
    })?;
    let timeout_s = get_number(table, "timeout_s", &location, 1.0, 300.0)?;
    let base_url = get_str(table, "base_url", &location)?;
    if let Some(problem) = endpoint_problem(base_url) {
        return Err(error_at(&format!("{location}.base_url"), problem));
    }
    let keyring_name = match table.get("keyring_name") {
        None => None,
        Some(Value::String(value)) => {
            Some(check_name(value, &format!("{location}.keyring_name"))?.to_owned())
        }
        Some(_) => {
            return Err(error_at(
                &format!("{location}.keyring_name"),
                "expected a string",
            ));
        }
    };
    let price = parse_price(table, &location)?;
    let provider = ProviderConfig {
        name: name.to_owned(),
        kind,
        base_url: base_url.trim_end_matches('/').to_owned(),
        model: get_str(table, "model", &location)?.to_owned(),
        timeout_s,
        keyring_name,
    };
    Ok((provider, price))
}

/// A unit is a short plain word: it is printed and written to the usage record.
fn is_valid_unit(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= MAX_UNIT_LEN
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'$'))
}

/// The three price keys go together: all of them, or none (the price is then unknown).
fn parse_price(table: &Table, location: &str) -> Result<Option<Price>> {
    let present = [
        "price_unit",
        "price_input_per_mtok",
        "price_output_per_mtok",
    ]
    .iter()
    .filter(|key| table.contains_key(**key))
    .count();
    if present == 0 {
        return Ok(None);
    }
    if present != 3 {
        return Err(error_at(
            location,
            "price_unit, price_input_per_mtok and price_output_per_mtok go together",
        ));
    }
    let unit = get_str(table, "price_unit", location)?;
    if !is_valid_unit(unit) {
        return Err(error_at(
            &format!("{location}.price_unit"),
            format!(
                "expected a short word such as `USD` or `credits` (at most {MAX_UNIT_LEN} characters: letters, digits, _ - . $)"
            ),
        ));
    }
    Ok(Some(Price {
        unit: unit.to_owned(),
        input_per_mtok: get_number(table, "price_input_per_mtok", location, 0.0, MAX_PRICE)?,
        output_per_mtok: get_number(table, "price_output_per_mtok", location, 0.0, MAX_PRICE)?,
    }))
}

/// The provider and the model of a `provider/model` entry, when it has that shape.
fn split_entry(entry: &str) -> Option<(&str, &str)> {
    entry.split_once('/')
}

/// The chain entries a route table names (only well-formed strings: the route parser reports the
/// rest).
fn route_entries(raw: &Value) -> Vec<&str> {
    let Some(table) = raw.as_table() else {
        return Vec::new();
    };
    let mut entries: Vec<&str> = table
        .get("primary")
        .and_then(Value::as_str)
        .into_iter()
        .collect();
    if let Some(Value::Array(items)) = table.get("backup") {
        entries.extend(items.iter().filter_map(Value::as_str));
    }
    entries
}

/// A `provider/model` entry: the provider's endpoint and key, another model. It is a provider of
/// its own for the router, so its usage and failures are counted apart.
fn derive_provider(
    entry: &str,
    location: &str,
    base: &BTreeMap<String, ProviderConfig>,
) -> Result<ProviderConfig> {
    let (provider, model) =
        split_entry(entry).ok_or_else(|| error_at(location, "expected `provider/model`"))?;
    let template = base.get(provider).ok_or_else(|| {
        error_at(
            location,
            format!("unknown provider {:?} in {:?}", show(provider), show(entry)),
        )
    })?;
    if !kellu_providers::catalog::valid_id(model) {
        return Err(error_at(
            location,
            format!("{:?} is not a plain model id", show(model)),
        ));
    }
    Ok(ProviderConfig {
        name: entry.to_owned(),
        model: model.to_owned(),
        ..template.clone()
    })
}

fn parse_profile(
    name: &str,
    raw: &Value,
    base: &BTreeMap<String, ProviderConfig>,
) -> Result<(Profile, Option<Price>)> {
    let location = format!("models.{}", show(name));
    let table = as_table(raw, &location)?;
    check_keys(table, PROFILE_KEYS, &location)?;
    // The key must name a provider or a `provider/model` of one: a typo is an error, not a
    // silently ignored profile.
    let known = if split_entry(name).is_some() {
        derive_provider(name, &location, base).map(drop)
    } else if base.contains_key(name) {
        Ok(())
    } else {
        Err(error_at(&location, "unknown provider"))
    };
    known?;
    let optional_bool = |key: &str| -> Result<Option<bool>> {
        match table.get(key) {
            None => Ok(None),
            Some(Value::Boolean(flag)) => Ok(Some(*flag)),
            Some(_) => Err(error_at(
                &format!("{location}.{key}"),
                "expected true or false",
            )),
        }
    };
    let max_output_tokens = match table.get("max_output_tokens") {
        None => None,
        Some(_) => Some(
            u32::try_from(get_int(
                table,
                "max_output_tokens",
                &location,
                1,
                MAX_DECLARED_TOKENS,
            )?)
            .unwrap_or(u32::MAX),
        ),
    };
    let timeout_s = match table.get("timeout_s") {
        None => None,
        Some(_) => {
            Some(u32::try_from(get_int(table, "timeout_s", &location, 1, 300)?).unwrap_or(300))
        }
    };
    let profile = Profile {
        free: optional_bool("free")?,
        enabled: optional_bool("enabled")?.unwrap_or(true),
        max_output_tokens,
        timeout_s,
    };
    Ok((profile, parse_price(table, &location)?))
}

/// Drop disabled entries and, when asked, put the free ones first (the order inside each group is
/// the one written). An empty chain is an error: a route that cannot answer must say so.
fn finish_route(
    name: &str,
    route: Route,
    free_first: bool,
    is_enabled: &dyn Fn(&str) -> bool,
    is_free: &dyn Fn(&str) -> bool,
) -> Result<Route> {
    let mut chain: Vec<String> = route
        .chain()
        .filter(|entry| is_enabled(entry))
        .map(str::to_owned)
        .collect();
    if free_first {
        chain.sort_by_key(|entry| !is_free(entry));
    }
    if chain.is_empty() {
        return Err(error_at(
            &format!("routing.{name}"),
            "every provider of this route is disabled",
        ));
    }
    let primary = chain.remove(0);
    Ok(Route {
        primary,
        backup: chain,
        free_first,
    })
}

fn parse_route(
    name: &str,
    raw: &Value,
    providers: &BTreeMap<String, ProviderConfig>,
) -> Result<Route> {
    let location = format!("routing.{}", check_name(name, "routing")?);
    let table = as_table(raw, &location)?;
    check_keys(table, ROUTE_KEYS, &location)?;
    if let Some(value) = table.get("free_first")
        && !value.is_bool()
    {
        return Err(error_at(
            &format!("{location}.free_first"),
            "expected true or false",
        ));
    }
    let primary = get_str(table, "primary", &location)?.to_owned();
    let backup = match table.get("backup") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                error_at(
                    &format!("{location}.backup"),
                    "expected a list of provider names",
                )
            })?,
        Some(_) => {
            return Err(error_at(
                &format!("{location}.backup"),
                "expected a list of provider names",
            ));
        }
    };
    let route = Route {
        primary,
        backup,
        free_first: false,
    };
    let unknown: Vec<String> = route
        .chain()
        .filter(|item| !providers.contains_key(*item))
        .map(show)
        .collect();
    if !unknown.is_empty() {
        return Err(error_at(
            &location,
            format!("unknown provider(s): {}", unknown.join(", ")),
        ));
    }
    let mut seen: Vec<&str> = route.chain().collect();
    seen.sort_unstable();
    seen.dedup();
    if seen.len() != 1 + route.backup.len() {
        return Err(error_at(
            &location,
            "a provider appears more than once in the chain",
        ));
    }
    Ok(route)
}

/// Merge `user` over `defaults` and validate the result. Pure: no filesystem access.
///
/// # Errors
///
/// [`KelluError::Config`] naming the offending key when the merged configuration is invalid.
pub fn parse_config(
    defaults: &Table,
    user: Option<&Table>,
    source: Option<PathBuf>,
) -> Result<Config> {
    let merged = match user {
        Some(user) => deep_merge(defaults, user),
        None => defaults.clone(),
    };
    reject_secret_keys(&Value::Table(merged.clone()), "config")?;
    check_keys(&merged, TOP_KEYS, "config")?;

    let empty = Table::new();

    let mut providers = BTreeMap::new();
    let mut prices = BTreeMap::new();
    for (name, raw) in section(&merged, "providers")?.unwrap_or(&empty) {
        let (provider, price) = parse_provider(name, raw)?;
        if let Some(price) = price {
            prices.insert(name.clone(), price);
        }
        providers.insert(name.clone(), provider);
    }
    if providers.is_empty() {
        return Err(error_at("providers", "at least one provider is required"));
    }

    // Profiles first (they may carry prices), then the `provider/model` entries the routes use.
    let mut profiles = BTreeMap::new();
    for (name, raw) in section(&merged, "models")?.unwrap_or(&empty) {
        let (profile, price) = parse_profile(name, raw, &providers)?;
        if let Some(price) = price {
            prices.insert(name.clone(), price);
        }
        profiles.insert(name.clone(), profile);
    }
    let routing_raw = section(&merged, "routing")?.unwrap_or(&empty);
    let mut derived = BTreeSet::new();
    let base = providers.clone();
    for entry in routing_raw.values().flat_map(route_entries) {
        if split_entry(entry).is_none() || derived.contains(entry) {
            continue;
        }
        let provider = derive_provider(entry, "routing", &base)?;
        if !prices.contains_key(entry)
            && let Some((name, model)) = split_entry(entry)
            && base.get(name).is_some_and(|b| b.model == model)
            && let Some(price) = prices.get(name).cloned()
        {
            prices.insert(entry.to_owned(), price);
        }
        derived.insert(entry.to_owned());
        providers.insert(entry.to_owned(), provider);
    }

    for (name, profile) in &profiles {
        if let (Some(seconds), Some(provider)) = (profile.timeout_s, providers.get_mut(name)) {
            provider.timeout_s = f64::from(seconds);
        }
    }

    let enabled = |entry: &str| profiles.get(entry).is_none_or(|p| p.enabled);
    let free = |entry: &str| match profiles.get(entry).and_then(|p| p.free) {
        Some(declared) => declared,
        None => prices
            .get(entry)
            .is_some_and(|p| p.input_per_mtok == 0.0 && p.output_per_mtok == 0.0),
    };
    let routing = routing_raw
        .iter()
        .map(|(name, raw)| {
            let route = parse_route(name, raw, &providers)?;
            let free_first = raw
                .as_table()
                .and_then(|t| t.get("free_first"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok((
                name.clone(),
                finish_route(name, route, free_first, &enabled, &free)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let fallback = routing.get(FALLBACK_ROUTE).cloned().ok_or_else(|| {
        error_at(
            &format!("routing.{FALLBACK_ROUTE}"),
            "the fallback route is required",
        )
    })?;

    let router_table = section(&merged, "router")?.unwrap_or(&empty);
    check_keys(router_table, ROUTER_KEYS, "router")?;
    let router = RouterConfig {
        total_timeout_s: get_number(router_table, "total_timeout_s", "router", 5.0, 900.0)?,
    };

    let log_table = section(&merged, "logging")?.unwrap_or(&empty);
    check_keys(log_table, LOGGING_KEYS, "logging")?;
    let level = LogLevel::parse(get_str(log_table, "level", "logging")?).ok_or_else(|| {
        error_at(
            "logging.level",
            format!("must be one of {}", LogLevel::NAMES.join(", ")),
        )
    })?;
    let logging = LogSettings {
        level,
        max_bytes: get_int(log_table, "max_bytes", "logging", 10_000, 100_000_000)?.unsigned_abs(),
        backups: u32::try_from(get_int(log_table, "backups", "logging", 0, 20)?).unwrap_or(0),
    };

    let sessions_table = section(&merged, "sessions")?.unwrap_or(&empty);
    check_keys(sessions_table, SESSIONS_KEYS, "sessions")?;
    let sessions = SessionsConfig {
        enabled: get_bool(sessions_table, "enabled", "sessions")?,
        max_entry_chars: usize::try_from(get_int(
            sessions_table,
            "max_entry_chars",
            "sessions",
            100,
            100_000,
        )?)
        .unwrap_or(100),
    };

    let sandbox_table = section(&merged, "sandbox")?.unwrap_or(&empty);
    check_keys(sandbox_table, SANDBOX_KEYS, "sandbox")?;
    let sandbox = SandboxConfig {
        require_patched_bwrap: get_bool(sandbox_table, "require_patched_bwrap", "sandbox")?,
    };

    let lsp_table = section(&merged, "lsp")?.unwrap_or(&empty);
    check_keys(lsp_table, LSP_KEYS, "lsp")?;
    let lsp = LspConfig {
        hover: get_bool(lsp_table, "hover", "lsp")?,
        completion: get_bool(lsp_table, "completion", "lsp")?,
    };

    let ai = parse_ai(section(&merged, "ai")?.unwrap_or(&empty))?;

    let usage_table = section(&merged, "usage")?.unwrap_or(&empty);
    check_keys(usage_table, USAGE_KEYS, "usage")?;
    let usage = UsageConfig {
        ledger: get_bool(usage_table, "ledger", "usage")?,
    };

    Ok(Config {
        providers,
        routing,
        fallback,
        router,
        logging,
        sessions,
        sandbox,
        lsp,
        ai,
        usage,
        prices,
        profiles,
        derived,
        source,
    })
}

// --------------------------------------------------------------------- loading ----

/// Location of the user configuration file (it may not exist).
///
/// # Errors
///
/// [`KelluError::Config`] when the home directory cannot be determined.
pub fn user_config_path() -> Result<PathBuf> {
    Ok(paths::config_dir()?.join(CONFIG_FILENAME))
}

/// Read the packaged defaults.
///
/// # Errors
///
/// [`KelluError::Config`] if the embedded file is not valid TOML (a build defect).
pub fn load_defaults() -> Result<Table> {
    parse_toml(DEFAULTS).map_err(|e| KelluError::config(format!("packaged defaults: {e}")))
}

/// Parse TOML text into a table. The error names the line, never the content.
fn parse_toml(text: &str) -> std::result::Result<Table, String> {
    text.parse::<Table>().map_err(|e| {
        let line = e.span().map_or(0, |span| {
            text.as_bytes()[..span.start.min(text.len())]
                .iter()
                .filter(|&&b| b == b'\n')
                .count()
                + 1
        });
        let message = strip_control_chars(e.message());
        if line == 0 {
            format!("invalid TOML ({message})")
        } else {
            format!("invalid TOML at line {line} ({message})")
        }
    })
}

fn read_user_file(path: &Path) -> Result<Option<Table>> {
    let Some(bytes) = paths::read_trusted_file(path, MAX_CONFIG_BYTES)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| KelluError::config(format!("{}: not valid UTF-8", path.display())))?;
    parse_toml(&text)
        .map(Some)
        .map_err(|e| KelluError::config(format!("{}: {e}", path.display())))
}

/// Load the packaged defaults plus the user file (default: `~/.config/kellu/config.toml`).
///
/// Creates nothing on disk.
///
/// # Errors
///
/// [`KelluError::Config`] when the content is invalid; [`KelluError::Security`] when the user
/// file is unsafe (symlink, foreign owner, group or world writable).
pub fn load_config(user_file: Option<&Path>) -> Result<Config> {
    let path = match user_file {
        Some(path) => path.to_path_buf(),
        None => user_config_path()?,
    };
    let preferences = read_preferences(&preferences_path(&path))?;
    layered(&path, &preferences)
}

/// Defaults, then the user file at `path`, then `preferences` (the choices `kellu models use`
/// writes: the last thing the person did wins over a hand-written file).
fn layered(path: &Path, preferences: &Table) -> Result<Config> {
    let user = read_user_file(path)?;
    let source = (user.is_some() || !preferences.is_empty()).then(|| path.to_path_buf());
    let merged = match user {
        Some(user) => deep_merge(&user, preferences),
        None => preferences.clone(),
    };
    parse_config(&load_defaults()?, Some(&merged), source)
}

/// Name of the file `kellu models use` and `kellu models profile` write, next to `config.toml`.
pub const PREFERENCES_FILENAME: &str = "preferences.toml";

/// Where the preferences of the configuration file `config_file` live.
#[must_use]
pub fn preferences_path(config_file: &Path) -> PathBuf {
    config_file.with_file_name(PREFERENCES_FILENAME)
}

/// Read the preferences file: empty when it does not exist; refused when it is unsafe (same rules
/// as the configuration file).
///
/// # Errors
///
/// As [`load_config`].
pub fn read_preferences(path: &Path) -> Result<Table> {
    Ok(read_user_file(path)?.unwrap_or_default())
}

/// The configuration that would result from `preferences` (not yet written), so that a change is
/// validated before it replaces the file and a bad one never lands on disk.
///
/// # Errors
///
/// As [`load_config`], for the proposed content.
pub fn check_preferences(config_file: &Path, preferences: &Table) -> Result<Config> {
    layered(config_file, preferences)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::TempDir;

    use super::*;

    /// Defaults plus the given user TOML, parsed (no filesystem).
    fn with(user: &str) -> Result<Config> {
        let defaults = load_defaults().unwrap();
        let user: Table = user.parse().unwrap();
        parse_config(&defaults, Some(&user), None)
    }

    fn message(result: Result<Config>) -> String {
        result.unwrap_err().to_string()
    }

    fn write_user_file(dir: &TempDir, text: &str, mode: u32) -> PathBuf {
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    // ----- defaults -----

    #[test]
    fn packaged_defaults_are_valid() {
        let config = parse_config(&load_defaults().unwrap(), None, None).unwrap();
        let names: Vec<_> = config.providers().keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "deepseek",
                "gemma_direct",
                "google",
                "grok",
                "groq",
                "openrouter"
            ]
        );
        assert_eq!(config.routing().len(), 3);
        assert_eq!(config.router().total_timeout_s, 120.0);
        assert_eq!(
            config.sandbox(),
            &SandboxConfig {
                require_patched_bwrap: false
            }
        );
        assert_eq!(config.logging(), &LogSettings::default());
        assert_eq!(
            config.sessions(),
            &SessionsConfig {
                enabled: true,
                max_entry_chars: 2000
            }
        );
        assert_eq!(config.source(), None);
    }

    #[test]
    fn default_routes_match_the_design() {
        let config = parse_config(&load_defaults().unwrap(), None, None).unwrap();
        let chain = |task: &str| config.route(task).chain().collect::<Vec<_>>();
        assert_eq!(chain("general"), ["gemma_direct", "groq", "openrouter"]);
        assert_eq!(chain("code"), ["gemma_direct", "openrouter"]);
        assert_eq!(chain("explain"), ["gemma_direct", "openrouter"]);
    }

    #[test]
    fn provider_kinds_match_the_registry() {
        for kind in ProviderKind::ALL {
            let user = format!(
                "[providers.extra]\nkind = \"{}\"\nbase_url = \"https://example.com\"\n\
                 model = \"m\"\ntimeout_s = 5\n",
                kind.as_str()
            );
            let config = with(&user).unwrap();
            assert_eq!(config.providers()["extra"].kind, kind);
        }
        let bad = "[providers.extra]\nkind = \"carrier_pigeon\"\nbase_url = \"https://e.com\"\nmodel = \"m\"\ntimeout_s = 5\n";
        assert!(message(with(bad)).contains("must be one of google, openai_compat"));
    }

    #[test]
    fn trailing_slashes_are_removed_from_base_urls() {
        let config = with("[providers.grok]\nbase_url = \"https://api.x.ai/v1//\"\n").unwrap();
        assert_eq!(config.providers()["grok"].base_url, "https://api.x.ai/v1");
    }

    // ----- overrides -----

    #[test]
    fn user_file_overrides_part_of_a_provider() {
        let config = with("[providers.deepseek]\nmodel = \"deepseek-reasoner\"\n").unwrap();
        let provider = &config.providers()["deepseek"];
        assert_eq!(provider.model, "deepseek-reasoner");
        assert_eq!(provider.base_url, "https://api.deepseek.com/v1");
        assert_eq!(provider.keyring_name.as_deref(), Some("deepseek"));
    }

    #[test]
    fn user_can_add_provider_and_route() {
        let user = "[providers.local]\nkind = \"openai_compat\"\n\
                    base_url = \"http://localhost:11434/v1\"\nmodel = \"llama\"\ntimeout_s = 120\n\
                    [routing.chat]\nprimary = \"local\"\nbackup = [\"deepseek\"]\n";
        let config = with(user).unwrap();
        assert_eq!(config.providers()["local"].keyring_name, None);
        assert_eq!(
            config.route("chat").chain().collect::<Vec<_>>(),
            ["local", "deepseek"]
        );
    }

    #[test]
    fn unknown_task_falls_back_to_general_route() {
        let config = parse_config(&load_defaults().unwrap(), None, None).unwrap();
        assert_eq!(config.route("poetry"), config.route(FALLBACK_ROUTE));
    }

    // ----- strictness -----

    #[test]
    fn unknown_top_level_key_is_rejected() {
        assert!(message(with("mystery = 1\n")).contains("config: unknown key(s): mystery"));
    }

    #[test]
    fn unknown_provider_field_is_rejected() {
        let text = message(with("[providers.grok]\nproxy = \"x\"\n"));
        assert!(
            text.contains("providers.grok: unknown key(s): proxy"),
            "{text}"
        );
    }

    #[test]
    fn router_unknown_key_is_rejected() {
        assert!(message(with("[router]\nretries = 3\n")).contains("router: unknown key(s)"));
    }

    #[test]
    fn the_sandbox_section_is_strict_and_can_turn_strict_mode_on() {
        assert!(
            message(with("[sandbox]\nunsafe_profile = true\n"))
                .contains("sandbox: unknown key(s): unsafe_profile")
        );
        let config = with("[sandbox]\nrequire_patched_bwrap = true\n").unwrap();
        assert!(config.sandbox().require_patched_bwrap);
    }

    #[test]
    fn lsp_features_are_off_by_default_and_the_section_is_strict() {
        let config = with("").unwrap();
        assert_eq!(
            config.lsp(),
            &LspConfig {
                hover: false,
                completion: false
            }
        );
        let config = with("[lsp]\ncompletion = true\n").unwrap();
        assert!(config.lsp().completion && !config.lsp().hover);
        assert!(
            message(with("[lsp]\nauto_apply = true\n")).contains("lsp: unknown key(s): auto_apply")
        );
        assert!(message(with("[lsp]\nhover = \"yes\"\n")).contains("lsp.hover"));
    }

    #[test]
    fn the_ai_switch_is_on_by_default_and_the_section_is_strict() {
        let config = with("").unwrap();
        assert_eq!(
            config.ai(),
            &AiConfig {
                enabled: true,
                disabled_languages: Vec::new(),
                disabled_globs: Vec::new(),
            }
        );
        let config = with("[ai]\nenabled = false\n").unwrap();
        assert!(!config.ai().enabled);
        assert!(message(with("[ai]\nmode = \"x\"\n")).contains("ai: unknown key(s): mode"));
        assert!(message(with("[ai]\nenabled = \"no\"\n")).contains("ai.enabled"));
    }

    #[test]
    fn disabled_languages_are_normalized_and_validated() {
        let config = with("[ai]\ndisabled_languages = [\"Markdown\", \"c++\"]\n").unwrap();
        assert_eq!(config.ai().disabled_languages, ["markdown", "c++"]);
        for bad in ["\"\"", "\"a b\"", "\"x\\u001b[31m\"", "42"] {
            let text = format!("[ai]\ndisabled_languages = [{bad}]\n");
            assert!(
                message(with(&text)).contains("ai.disabled_languages"),
                "{bad} should be refused"
            );
        }
        let too_long = format!("\"{}\"", "a".repeat(31));
        assert!(
            message(with(&format!("[ai]\ndisabled_languages = [{too_long}]\n")))
                .contains("ai.disabled_languages")
        );
        assert!(message(with("[ai]\ndisabled_languages = \"rust\"\n")).contains("list of strings"));
    }

    #[test]
    fn disabled_globs_follow_the_deny_rules_syntax() {
        let config = with("[ai]\ndisabled_globs = [\"notes/**\", \"*.md\"]\n").unwrap();
        assert_eq!(config.ai().disabled_globs, ["notes/**", "*.md"]);
        for bad in ["\"/etc/*\"", "\"../x\"", "\"a\\\\b\"", "\"\"", "7"] {
            let text = format!("[ai]\ndisabled_globs = [{bad}]\n");
            assert!(
                message(with(&text)).contains("ai.disabled_globs"),
                "{bad} should be refused"
            );
        }
    }

    #[test]
    fn the_ai_lists_are_capped() {
        let many: Vec<String> = (0..65).map(|n| format!("\"l{n}\"")).collect();
        let text = format!("[ai]\ndisabled_languages = [{}]\n", many.join(","));
        assert!(message(with(&text)).contains("at most 64"));
    }

    #[test]
    fn wrong_types_are_rejected_with_the_key_path() {
        for (user, path) in [
            ("[sessions]\nenabled = \"yes\"\n", "sessions.enabled"),
            (
                "[sandbox]\nrequire_patched_bwrap = 1\n",
                "sandbox.require_patched_bwrap",
            ),
            ("[logging]\nbackups = 2.5\n", "logging.backups"),
            ("[providers.grok]\nmodel = 7\n", "providers.grok.model"),
            ("[providers.grok]\nmodel = \"  \"\n", "providers.grok.model"),
            (
                "[routing.code]\nbackup = \"openrouter\"\n",
                "routing.code.backup",
            ),
            ("[routing.code]\nbackup = [1]\n", "routing.code.backup"),
            ("providers = 5\n", "providers"),
        ] {
            let text = message(with(user));
            assert!(text.contains(path), "{user:?} -> {text}");
        }
    }

    #[test]
    fn numeric_limits_are_enforced() {
        for user in [
            "[logging]\nmax_bytes = 9999\n",
            "[logging]\nmax_bytes = 100000001\n",
            "[logging]\nbackups = 21\n",
            "[logging]\nbackups = -1\n",
            "[sessions]\nmax_entry_chars = 99\n",
            "[sessions]\nmax_entry_chars = 100001\n",
        ] {
            assert!(with(user).is_err(), "{user}");
        }
        assert!(with("[logging]\nmax_bytes = 10000\nbackups = 20\n").is_ok());
    }

    #[test]
    fn log_level_is_validated_and_normalized() {
        assert_eq!(
            with("[logging]\nlevel = \"debug\"\n")
                .unwrap()
                .logging()
                .level,
            LogLevel::Debug
        );
        assert!(message(with("[logging]\nlevel = \"loud\"\n")).contains("must be one of DEBUG"));
    }

    #[test]
    fn timeout_must_be_a_number_in_range() {
        for bad in ["0", "0.5", "301", "\"60\"", "true", "nan", "inf", "-5"] {
            let user = format!("[providers.grok]\ntimeout_s = {bad}\n");
            assert!(with(&user).is_err(), "{bad}");
        }
        for good in ["1", "60", "60.5", "300"] {
            let user = format!("[providers.grok]\ntimeout_s = {good}\n");
            assert!(with(&user).is_ok(), "{good}");
        }
    }

    #[test]
    fn router_total_timeout_is_validated() {
        assert!(with("[router]\ntotal_timeout_s = 4\n").is_err());
        assert!(with("[router]\ntotal_timeout_s = 901\n").is_err());
        assert!(with("[router]\ntotal_timeout_s = \"60\"\n").is_err());
        assert_eq!(
            with("[router]\ntotal_timeout_s = 30\n")
                .unwrap()
                .router()
                .total_timeout_s,
            30.0
        );
    }

    #[test]
    fn invalid_names_are_rejected() {
        for user in [
            "[providers.\"Bad Name\"]\nkind = \"google\"\n",
            "[providers.\"1st\"]\nkind = \"google\"\n",
            "[providers.grok]\nkeyring_name = \"Has Space\"\n",
            "[routing.\"UPPER\"]\nprimary = \"grok\"\n",
        ] {
            assert!(message(with(user)).contains("invalid name"), "{user}");
        }
        assert!(is_valid_name(&"a".repeat(32)) && !is_valid_name(&"a".repeat(33)));
    }

    #[test]
    fn route_must_reference_known_providers() {
        let text = message(with("[routing.code]\nprimary = \"nope\"\n"));
        assert!(
            text.contains("routing.code: unknown provider(s): nope"),
            "{text}"
        );
        assert!(with("[routing.code]\nbackup = [\"ghost\"]\n").is_err());
    }

    #[test]
    fn route_rejects_duplicate_providers() {
        let text = message(with(
            "[routing.code]\nprimary = \"deepseek\"\nbackup = [\"openrouter\", \"deepseek\"]\n",
        ));
        assert!(text.contains("more than once"), "{text}");
    }

    #[test]
    fn fallback_route_is_required_and_providers_cannot_be_empty() {
        let defaults: Table = DEFAULTS.parse().unwrap();
        let mut no_general = defaults.clone();
        if let Some(Value::Table(routing)) = no_general.get_mut("routing") {
            routing.remove(FALLBACK_ROUTE);
        }
        let text = parse_config(&no_general, None, None)
            .unwrap_err()
            .to_string();
        assert!(text.contains("the fallback route is required"), "{text}");

        let mut no_providers = defaults;
        no_providers.remove("providers");
        let text = parse_config(&no_providers, None, None)
            .unwrap_err()
            .to_string();
        assert!(text.contains("at least one provider"), "{text}");
    }

    // ----- secrets and endpoints -----

    #[test]
    fn secret_looking_keys_are_rejected_with_a_pointer_to_the_keyring() {
        for user in [
            "[providers.grok]\napi_key = \"x\"\n",
            "[providers.grok]\nAPI_KEY = \"x\"\n",
            "[providers.grok]\nauthorization = \"x\"\n",
            "[providers.grok]\ngrok_token = \"x\"\n",
            "[logging]\ndb_password = \"x\"\n",
            "token = \"x\"\n",
            "[providers.grok.headers]\nbearer = \"x\"\n",
        ] {
            let text = message(with(user));
            assert!(text.contains("kellu keys set"), "{user} -> {text}");
        }
    }

    #[test]
    fn legitimate_keys_with_similar_words_are_not_flagged() {
        for key in [
            "max_tokens",
            "keyring_name",
            "tokenizer",
            "secretary",
            "passwords_seen",
        ] {
            assert!(!is_secret_key(key), "{key}");
        }
        for key in [
            "api_key",
            "Token",
            "x_api_key",
            "db_secret",
            "ADMIN_PASSWORD",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        assert!(with("[providers.tokens_demo]\nkind = \"google\"\nbase_url = \"https://e.com\"\nmodel = \"m\"\ntimeout_s = 5\n").is_ok());
    }

    #[test]
    fn credentials_in_urls_are_rejected() {
        for url in [
            "https://user:pass@example.com/v1",
            "https://user@example.com",
        ] {
            let user = format!("[providers.grok]\nbase_url = \"{url}\"\n");
            let text = message(with(&user));
            assert!(
                text.contains("credentials in URLs are not allowed"),
                "{text}"
            );
            assert!(
                !text.contains("pass"),
                "the error must not echo the URL: {text}"
            );
        }
    }

    #[test]
    fn non_http_schemes_are_rejected() {
        for url in [
            "ftp://example.com",
            "file:///etc/passwd",
            "example.com",
            "javascript:alert(1)",
        ] {
            let user = format!("[providers.grok]\nbase_url = \"{url}\"\n");
            assert!(with(&user).is_err(), "{url}");
        }
    }

    #[test]
    fn plain_http_is_only_allowed_for_localhost() {
        assert!(with("[providers.grok]\nbase_url = \"http://localhost:8080/v1\"\n").is_ok());
        assert!(with("[providers.grok]\nbase_url = \"http://127.0.0.1:8080/v1\"\n").is_ok());
        assert!(with("[providers.grok]\nbase_url = \"http://[::1]:8080/v1\"\n").is_ok());
        let text = message(with(
            "[providers.grok]\nbase_url = \"http://example.com/v1\"\n",
        ));
        assert!(
            text.contains("plain http is only allowed for localhost"),
            "{text}"
        );
    }

    #[test]
    fn errors_never_echo_configuration_values() {
        let secret = "sk-live-0123456789abcdef";
        for user in [
            format!("[providers.grok]\ntimeout_s = \"{secret}\"\n"),
            format!("[providers.grok]\nkind = \"{secret}\"\n"),
            format!("[providers.grok]\nbase_url = \"{secret}\"\n"),
            format!("[logging]\nlevel = \"{secret}\"\n"),
            format!("[sessions]\nenabled = \"{secret}\"\n"),
            format!("[routing.code]\nbackup = [\"{secret}\"]\n"),
            format!("[routing.code]\nprimary = \"{secret}\"\n"),
        ] {
            let text = message(with(&user));
            assert!(
                !text.contains(secret) || text.contains("unknown provider"),
                "{user} -> {text}"
            );
        }
    }

    #[test]
    fn keys_from_the_file_are_made_printable_and_bounded_in_errors() {
        let long = "x".repeat(200);
        let user = format!("\"{long}\\u001b[31m\" = 1\n");
        let text = message(with(&user));
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.len() < 200, "{text}");
    }

    // ----- loading from disk -----

    #[test]
    fn missing_user_file_means_defaults_only() {
        let dir = TempDir::new().unwrap();
        let config = load_config(Some(&dir.path().join("nope.toml"))).unwrap();
        assert_eq!(config.source(), None);
        assert_eq!(config.providers().len(), 6);
    }

    #[test]
    fn user_file_is_applied_and_reported_as_the_source() {
        let dir = TempDir::new().unwrap();
        let path = write_user_file(&dir, "[router]\ntotal_timeout_s = 30\n", 0o600);
        let config = load_config(Some(&path)).unwrap();
        assert_eq!(config.router().total_timeout_s, 30.0);
        assert_eq!(config.source(), Some(path.as_path()));
    }

    #[test]
    fn loading_creates_nothing_on_disk() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sub/config.toml");
        load_config(Some(&path)).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn invalid_toml_is_a_config_error_with_a_line_and_no_content() {
        let dir = TempDir::new().unwrap();
        let path = write_user_file(
            &dir,
            "[router]\ntotal_timeout_s = sk-live-0123456789\n",
            0o600,
        );
        let text = load_config(Some(&path)).unwrap_err().to_string();
        assert!(text.contains("invalid TOML at line 2"), "{text}");
        assert!(!text.contains("sk-live"), "{text}");
    }

    #[test]
    fn a_file_that_is_not_utf8_is_a_config_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        // Explicit mode: the file's default mode follows the umask (group-writable on many desktops).
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let text = load_config(Some(&path)).unwrap_err().to_string();
        assert!(text.contains("not valid UTF-8"), "{text}");
    }

    #[test]
    fn oversized_file_is_rejected() {
        let dir = TempDir::new().unwrap();
        let big = format!("# {}\n", "x".repeat(MAX_CONFIG_BYTES as usize));
        let path = write_user_file(&dir, &big, 0o600);
        let text = load_config(Some(&path)).unwrap_err().to_string();
        assert!(text.contains("larger than"), "{text}");
    }

    #[test]
    fn a_file_exactly_at_the_limit_is_accepted() {
        let dir = TempDir::new().unwrap();
        let mut text = String::from("# ");
        text.push_str(&"x".repeat(MAX_CONFIG_BYTES as usize - 3));
        text.push('\n');
        assert_eq!(text.len() as u64, MAX_CONFIG_BYTES);
        let path = write_user_file(&dir, &text, 0o600);
        assert!(load_config(Some(&path)).is_ok());
    }

    #[test]
    fn group_or_world_writable_file_is_rejected() {
        let dir = TempDir::new().unwrap();
        for mode in [0o664, 0o666, 0o620, 0o602] {
            let path = write_user_file(&dir, "", mode);
            let result = load_config(Some(&path));
            assert!(
                matches!(result, Err(KelluError::Security(ref m)) if m.contains("chmod go-w")),
                "mode {mode:o}"
            );
        }
        for mode in [0o600, 0o644, 0o640] {
            let path = write_user_file(&dir, "", mode);
            assert!(load_config(Some(&path)).is_ok(), "mode {mode:o}");
        }
    }

    #[test]
    fn symlinked_config_is_rejected() {
        let dir = TempDir::new().unwrap();
        let target = write_user_file(&dir, "", 0o600);
        let link = dir.path().join("link.toml");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            load_config(Some(&link)),
            Err(KelluError::Security(_))
        ));
    }

    #[test]
    fn a_directory_or_fifo_in_place_of_the_file_is_rejected_without_hanging() {
        let dir = TempDir::new().unwrap();
        let as_dir = dir.path().join("dir.toml");
        fs::create_dir(&as_dir).unwrap();
        assert!(matches!(
            load_config(Some(&as_dir)),
            Err(KelluError::Security(_))
        ));

        let fifo = dir.path().join("fifo.toml");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        assert!(matches!(
            load_config(Some(&fifo)),
            Err(KelluError::Security(_))
        ));
    }

    #[test]
    fn a_file_owned_by_another_user_is_rejected() {
        if !rustix::process::getuid().is_root() {
            return; // chown needs root
        }
        let dir = TempDir::new().unwrap();
        let path = write_user_file(&dir, "", 0o600);
        std::os::unix::fs::chown(&path, Some(65534), None).unwrap();
        assert!(matches!(
            load_config(Some(&path)),
            Err(KelluError::Security(_))
        ));
    }

    #[test]
    fn a_secret_in_the_user_file_is_rejected_when_loading() {
        let dir = TempDir::new().unwrap();
        let path = write_user_file(&dir, "[providers.grok]\napi_key = \"sk-live-123\"\n", 0o600);
        let text = load_config(Some(&path)).unwrap_err().to_string();
        assert!(
            text.contains("kellu keys set") && !text.contains("sk-live-123"),
            "{text}"
        );
    }

    // ------------------------------------------------------------ prices and [usage]

    const PRICED: &str = "[providers.a]\nkind = \"openai_compat\"\nbase_url = \"https://a.example.com/v1\"\nmodel = \"m\"\ntimeout_s = 5\n";

    fn priced(extra: &str) -> Result<Config> {
        let user: Table = format!("{PRICED}{extra}").parse().unwrap();
        parse_config(&load_defaults().unwrap(), Some(&user), None)
    }

    #[test]
    fn no_price_means_unknown() {
        let config = priced("").unwrap();
        assert_eq!(config.price("a"), None);
        assert!(config.usage().ledger, "the record is on by default");
    }

    #[test]
    fn a_price_is_kept_in_the_services_own_unit() {
        let config = priced(
            "price_unit = \"credits\"\nprice_input_per_mtok = 0.5\nprice_output_per_mtok = 2\n",
        )
        .unwrap();
        let price = config.price("a").unwrap();
        assert_eq!(price.unit, "credits");
        // 1000 prompt tokens at 0.5 and 100 answer tokens at 2, per million: 0.0007 credits.
        assert_eq!(price.cost_micro(1000, 100), 700);
        assert_eq!(price.cost_micro(0, 0), 0);
        assert!(
            price.cost_micro(u64::MAX, u64::MAX) > 1_000_000_000_000_000,
            "huge counts saturate instead of wrapping"
        );
    }

    #[test]
    fn a_price_is_all_or_nothing_and_bounded() {
        let message = |extra: &str| priced(extra).unwrap_err().to_string();
        assert!(message("price_unit = \"USD\"\n").contains("go together"));
        assert!(
            message("price_unit = \"USD\"\nprice_input_per_mtok = 1\n").contains("go together")
        );
        let full = |unit: &str, input: &str, output: &str| {
            message(&format!(
                "price_unit = {unit}\nprice_input_per_mtok = {input}\nprice_output_per_mtok = {output}\n"
            ))
        };
        assert!(full("\"US D\"", "1", "1").contains("price_unit"));
        assert!(full("\"a\\tb\"", "1", "1").contains("price_unit"));
        assert!(full("\"\"", "1", "1").contains("price_unit"));
        assert!(full("\"USDUSDUSDUSDU\"", "1", "1").contains("price_unit"));
        assert!(full("5", "1", "1").contains("price_unit"));
        assert!(full("\"USD\"", "-1", "1").contains("price_input_per_mtok"));
        assert!(full("\"USD\"", "1", "1e9").contains("price_output_per_mtok"));
        assert!(full("\"USD\"", "nan", "1").contains("price_input_per_mtok"));
        assert!(full("\"USD\"", "\"1\"", "1").contains("price_input_per_mtok"));
    }

    #[test]
    fn the_usage_section_is_strict() {
        assert!(!{
            let user: Table = format!("{PRICED}[usage]\nledger = false\n")
                .parse()
                .unwrap();
            parse_config(&load_defaults().unwrap(), Some(&user), None)
                .unwrap()
                .usage()
                .ledger
        });
        let user: Table = format!("{PRICED}[usage]\nledger = 1\n").parse().unwrap();
        assert!(parse_config(&load_defaults().unwrap(), Some(&user), None).is_err());
        let user: Table = format!("{PRICED}[usage]\nverbose = true\n")
            .parse()
            .unwrap();
        let error = parse_config(&load_defaults().unwrap(), Some(&user), None).unwrap_err();
        assert!(
            error.to_string().contains("usage: unknown key(s): verbose"),
            "{error}"
        );
    }

    // ------------------------------------------------------------ model entries ----

    #[test]
    fn a_route_can_name_a_model_of_a_provider_and_keeps_its_endpoint_and_key() {
        let config = with(
            "[routing.code]\nprimary = \"google/gemini-3.5-flash-lite\"\nbackup = [\"groq\"]\n",
        )
        .unwrap();
        let route = config.route("code");
        assert_eq!(route.primary(), "google/gemini-3.5-flash-lite");
        let entry = &config.providers()["google/gemini-3.5-flash-lite"];
        let base = &config.providers()["google"];
        assert_eq!(entry.model, "gemini-3.5-flash-lite");
        assert_eq!(
            (
                &entry.base_url,
                &entry.keyring_name,
                entry.kind,
                entry.timeout_s
            ),
            (
                &base.base_url,
                &base.keyring_name,
                base.kind,
                base.timeout_s
            ),
            "same service, same key: only the model changes"
        );
        assert!(config.is_derived("google/gemini-3.5-flash-lite"));
        assert!(!config.is_derived("google"));
        assert_eq!(
            base.model, "gemini-flash-latest",
            "the provider itself is untouched"
        );
    }

    #[test]
    fn an_entry_with_an_unknown_provider_or_an_unsafe_model_is_refused_without_echoing_it_raw() {
        for bad in [
            "nobody/x",
            "google/",
            "google/a b",
            "google/../etc",
            "google//x",
            "google/x\\u001b[31m",
        ] {
            let text = format!("[routing.code]\nprimary = \"{bad}\"\n");
            let error = message(with(&text));
            assert!(error.contains("routing"), "{bad}: {error}");
            assert!(
                !error.contains('\u{1b}'),
                "control characters are shown escaped: {error}"
            );
        }
    }

    #[test]
    fn a_derived_entry_inherits_the_price_only_for_the_same_model() {
        let user = "[providers.google]\nkind = \"google\"\nbase_url = \"https://example.com/v1\"\nmodel = \"m1\"\ntimeout_s = 5\nprice_unit = \"USD\"\nprice_input_per_mtok = 1\nprice_output_per_mtok = 2\n\
                    [routing.code]\nprimary = \"google/m1\"\nbackup = [\"google/m2\"]\n";
        let config = with(user).unwrap();
        assert!(
            config.price("google/m1").is_some(),
            "same model: same price"
        );
        assert!(
            config.price("google/m2").is_none(),
            "another model's price is unknown, never borrowed"
        );
        let with_own = format!(
            "{user}[models.\"google/m2\"]\nprice_unit = \"USD\"\nprice_input_per_mtok = 0\nprice_output_per_mtok = 0\n"
        );
        let config = with(&with_own).unwrap();
        assert!(config.is_free("google/m2"), "a declared zero price is free");
        assert!(!config.is_free("google/m1"));
    }

    #[test]
    fn profiles_are_strict() {
        for (text, needle) in [
            ("[models.nobody]\nfree = true\n", "models.nobody"),
            ("[models.\"nobody/x\"]\nfree = true\n", "models."),
            ("[models.google]\nfree = \"yes\"\n", "free"),
            ("[models.google]\nenabled = 1\n", "enabled"),
            (
                "[models.google]\nmax_output_tokens = 0\n",
                "max_output_tokens",
            ),
            (
                "[models.google]\nmax_output_tokens = -5\n",
                "max_output_tokens",
            ),
            (
                "[models.google]\nmax_output_tokens = 99999999999\n",
                "max_output_tokens",
            ),
            ("[models.google]\nspeed = 3\n", "unknown key(s): speed"),
            ("[models.google]\nprice_unit = \"USD\"\n", "price_"),
        ] {
            let error = message(with(text));
            assert!(error.contains(needle), "{text}: {error}");
        }
        let error = message(with("[models.google]\napi_key = \"sk-abcdefghijklmnop\"\n"));
        assert!(!error.contains("sk-abcdefghijklmnop"), "{error}");
    }

    #[test]
    fn free_first_puts_the_free_ones_first_and_keeps_the_written_order_inside_each_group() {
        let user = "[models.groq]\nfree = true\n[models.\"google/b\"]\nfree = true\n\
                    [routing.code]\nprimary = \"google/a\"\nbackup = [\"groq\", \"openrouter\", \"google/b\"]\nfree_first = true\n";
        let config = with(user).unwrap();
        let chain: Vec<&str> = config.route("code").chain().collect();
        assert_eq!(chain, ["groq", "google/b", "google/a", "openrouter"]);
        let off = user.replace("free_first = true", "free_first = false");
        let off_config = with(&off).unwrap();
        let chain: Vec<&str> = off_config.route("code").chain().collect();
        assert_eq!(chain, ["google/a", "groq", "openrouter", "google/b"]);
        let bad = user.replace("free_first = true", "free_first = \"yes\"");
        assert!(message(with(&bad)).contains("free_first"));
    }

    #[test]
    fn an_unpriced_unknown_model_is_never_treated_as_free() {
        let config = with(
            "[routing.code]\nprimary = \"google/a\"\nbackup = [\"groq\"]\nfree_first = true\n",
        )
        .unwrap();
        assert!(!config.is_free("google/a") && !config.is_free("groq"));
        let chain: Vec<&str> = config.route("code").chain().collect();
        assert_eq!(
            chain,
            ["google/a", "groq"],
            "nothing is known free: order untouched"
        );
        let declared_paid = with("[models.groq]\nfree = false\nprice_unit = \"USD\"\nprice_input_per_mtok = 0\nprice_output_per_mtok = 0\n").unwrap();
        assert!(
            !declared_paid.is_free("groq"),
            "the declaration beats a zero price"
        );
    }

    #[test]
    fn disabled_entries_leave_every_route_and_a_route_with_none_left_is_an_error() {
        let user = "[models.groq]\nenabled = false\n[routing.general]\nprimary = \"groq\"\nbackup = [\"openrouter\"]\n";
        let config = with(user).unwrap();
        assert_eq!(config.route("general").primary(), "openrouter");
        assert!(config.route("general").backup().is_empty());
        let all =
            "[models.groq]\nenabled = false\n[routing.general]\nprimary = \"groq\"\nbackup = []\n";
        assert!(message(with(all)).contains("every provider of this route is disabled"));
    }

    // ------------------------------------------------------------- preferences ----

    fn config_dir_with(config: &str, prefs: Option<(&str, u32)>) -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = write_user_file(&dir, config, 0o600);
        if let Some((text, mode)) = prefs {
            let file = preferences_path(&path);
            fs::write(&file, text).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        }
        (dir, path)
    }

    #[test]
    fn preferences_win_over_the_hand_written_file_and_the_defaults() {
        let (_dir, path) = config_dir_with(
            "[routing.code]\nprimary = \"groq\"\n",
            Some((
                "[routing.code]\nprimary = \"google/x\"\nbackup = []\nfree_first = false\n",
                0o600,
            )),
        );
        let config = load_config(Some(&path)).unwrap();
        assert_eq!(config.route("code").primary(), "google/x");
        assert!(config.route("code").backup().is_empty());
        assert_eq!(
            config.route("general").primary(),
            "gemma_direct",
            "routes without a preference are untouched"
        );
    }

    #[test]
    fn unsafe_preferences_are_refused_like_an_unsafe_configuration() {
        let (_dir, path) =
            config_dir_with("", Some(("[routing.code]\nprimary = \"groq\"\n", 0o666)));
        let error = load_config(Some(&path)).unwrap_err();
        assert!(
            error.to_string().contains("writable by group or others"),
            "{error}"
        );

        let (dir, path) = config_dir_with("", None);
        let real = dir.path().join("real.toml");
        fs::write(&real, "[routing.code]\nprimary = \"groq\"\n").unwrap();
        symlink(&real, preferences_path(&path)).unwrap();
        assert!(
            load_config(Some(&path)).is_err(),
            "a symlinked preferences file is refused"
        );

        let (_dir, path) = config_dir_with(
            "",
            Some(("[routing.code]\nprimary = \"groq\"\nspeed = 1\n", 0o600)),
        );
        assert!(message(load_config(Some(&path))).contains("unknown key(s): speed"));
    }

    #[test]
    fn a_proposed_preference_is_checked_without_touching_the_disk() {
        let (dir, path) = config_dir_with("", None);
        let mut proposed = Table::new();
        crate::prefs::set_route(
            &mut proposed,
            "code",
            &["google/gemini-3.5-flash-lite".to_owned()],
            true,
        );
        let config = check_preferences(&path, &proposed).unwrap();
        assert_eq!(
            config.route("code").primary(),
            "google/gemini-3.5-flash-lite"
        );
        assert!(!preferences_path(&path).exists());

        let mut bad = Table::new();
        crate::prefs::set_route(&mut bad, "code", &["nobody/x".to_owned()], false);
        assert!(check_preferences(&path, &bad).is_err());
        drop(dir);
    }

    #[test]
    fn a_profile_timeout_applies_to_its_entry_only_and_is_bounded() {
        let user = "[models.\"google/slow\"]\ntimeout_s = 120\n[routing.code]\nprimary = \"google/slow\"\nbackup = [\"google/fast\", \"groq\"]\n";
        let config = with(user).unwrap();
        assert_eq!(config.providers()["google/slow"].timeout_s, 120.0);
        assert_eq!(
            config.providers()["google/fast"].timeout_s,
            config.providers()["google"].timeout_s,
            "the others keep the provider's own"
        );
        for bad in ["0", "301", "-1", "\"60\"", "1.5"] {
            let text = format!("[models.groq]\ntimeout_s = {bad}\n");
            assert!(message(with(&text)).contains("timeout_s"), "{bad}");
        }
    }
}
