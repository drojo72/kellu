//! `kellu models`: which models each service says the key can use, read live from the service.
//!
//! One `GET` per provider and no tokens spent. The listing is shown as the service reported it;
//! nothing is written to the configuration: the person copies the id they want into
//! `model = "..."`.

use std::io::Write;

use kellu_common::text::{Redactor, strip_control_chars};
use kellu_core::assist::Limits;
use kellu_core::config::Config;
use kellu_providers::catalog::{Catalog, ModelInfo, ModelKind};
use kellu_security::{PatternRedactor, Vault};

use crate::cli::{EXIT_ERROR, EXIT_OK, Services, say};
use crate::providers_cmd::key_lookup;

/// Longest listing printed without `--all`.
const DEFAULT_LIMIT: usize = 60;

fn tokens(count: Option<u64>) -> String {
    match count {
        None => "?".to_owned(),
        Some(n) if n >= 1_000_000 => {
            // 1,048,576 and 1,000,000 are both "1M": tenths of a million, no false precision.
            let tenths = (n + 50_000) / 100_000;
            if tenths % 10 == 0 {
                format!("{}M", tenths / 10)
            } else {
                format!("{}.{}M", tenths / 10, tenths % 10)
            }
        }
        Some(n) if n >= 1000 => format!("{}k", n / 1000),
        Some(n) => n.to_string(),
    }
}

fn price(info: &ModelInfo) -> String {
    info.price.map_or_else(String::new, |p| {
        if p.input_per_mtok == 0.0 && p.output_per_mtok == 0.0 {
            "  free (as the service says)".to_owned()
        } else {
            format!(
                "  {:.2}/{:.2} USD per million tokens, in/out (as the service says)",
                p.input_per_mtok, p.output_per_mtok
            )
        }
    })
}

/// Which kinds of model a listing shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kinds {
    /// Models that answer text prompts (including those whose kind is unknown).
    Text,
    /// Exactly this kind.
    Only(ModelKind),
    /// Everything.
    Every,
}

impl Kinds {
    /// `text`, `image`, ..., or `all`; `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.trim().eq_ignore_ascii_case("all") {
            return Some(Self::Every);
        }
        match ModelKind::parse(text)? {
            ModelKind::Text => Some(Self::Text),
            kind => Some(Self::Only(kind)),
        }
    }

    fn admits(self, kind: ModelKind) -> bool {
        match self {
            Self::Text => kind.answers_text(),
            Self::Only(wanted) => kind == wanted,
            Self::Every => true,
        }
    }
}

/// Why a model cannot serve the assistant's requests as they are sized today, when the listing
/// says so. A limit the service did not report is not a failure: it is left unmarked.
fn too_small(info: &ModelInfo, limits: &Limits) -> Option<String> {
    let out = u64::from(limits.hover_tokens.max(limits.completion_tokens));
    let ctx = u64::from(limits.prompt_tokens) + out;
    if info.max_output_tokens.is_some_and(|max| max < out) {
        Some(format!(
            "answers capped below the {out} tokens Kellu asks for"
        ))
    } else if info.context_tokens.is_some_and(|max| max < ctx) {
        Some(format!("context below the {ctx} tokens a request can need"))
    } else {
        None
    }
}

fn line(info: &ModelInfo, width: usize, configured: &str) -> String {
    let mark = if info.id == configured { '*' } else { ' ' };
    let mut notes = String::new();
    if let Some(date) = &info.expires {
        notes.push_str(&format!("  retires {date}"));
    }
    match info.kind {
        ModelKind::Text => {}
        ModelKind::Unknown => notes.push_str("  [kind unknown]"),
        kind => notes.push_str(&format!("  [{}]", kind.label())),
    }
    if info.kind.answers_text()
        && let Some(why) = too_small(info, &Limits::default())
    {
        notes.push_str(&format!("  ! {why}"));
    }
    format!(
        "{mark} {:<width$}  {:>5} in / {:>5} out{}{notes}",
        info.id,
        tokens(info.context_tokens),
        tokens(info.max_output_tokens),
        price(info),
    )
}

fn show_catalog(
    name: &str,
    configured: &str,
    catalog: &Catalog,
    query: &Query<'_>,
    kinds: Kinds,
    out: &mut dyn Write,
) {
    let (filter, all, free) = (query.filter, query.all, query.free);
    let wanted = filter.map(str::to_lowercase);
    let matches = |info: &&ModelInfo| {
        wanted.as_deref().is_none_or(|text| {
            info.id.to_lowercase().contains(text)
                || info
                    .display_name
                    .as_deref()
                    .is_some_and(|n| n.to_lowercase().contains(text))
        })
    };
    let usable =
        |info: &&ModelInfo| (all || kinds.admits(info.kind)) && (!free || info.listed_free());
    let shown: Vec<&ModelInfo> = catalog
        .models
        .iter()
        .filter(usable)
        .filter(matches)
        .collect();
    say(
        out,
        &format!(
            "{name}: {} model(s) the key can use{}",
            catalog.models.len(),
            if catalog.truncated {
                " (the listing was cut: more exist)"
            } else {
                ""
            }
        ),
    );
    let limit = if all { usize::MAX } else { DEFAULT_LIMIT };
    let width = shown
        .iter()
        .take(limit)
        .map(|info| info.id.len())
        .max()
        .unwrap_or(0);
    for info in shown.iter().take(limit) {
        say(out, &line(info, width, configured));
    }
    if shown.len() > limit {
        say(
            out,
            &format!(
                "  ... and {} more: narrow it with --filter TEXT, or show everything with --all",
                shown.len() - limit
            ),
        );
    }
    if shown.is_empty() {
        say(out, "  nothing matches");
    }
    if free && !catalog.models.iter().any(|info| info.price.is_some()) {
        say(
            out,
            "  note: this service lists no prices, so --free cannot tell which are free; its free tier is in its own terms",
        );
    }
    if catalog.dropped > 0 {
        say(
            out,
            &format!(
                "  {} entry(ies) with an unsafe id were left out",
                catalog.dropped
            ),
        );
    }
    if !catalog.models.iter().any(|info| info.id == configured) {
        say(
            out,
            &format!(
                "  note: the configured model '{configured}' is not in this listing (a `-latest` alias, or retired?)"
            ),
        );
    }
}

/// What was asked of `kellu models`.
pub struct Query<'a> {
    /// A single provider, or all of them.
    pub only: Option<&'a str>,
    /// Keep models whose id or name contains this text.
    pub filter: Option<&'a str>,
    /// Include every kind of model and lift the length limit.
    pub all: bool,
    /// `text` (default), `image`, `video`, `speech`, `music`, `embedding`, `safety`, or `all`.
    pub kind: Option<&'a str>,
    /// Only models the service itself lists at zero cost.
    pub free: bool,
}

/// `kellu models [NAME] [--filter TEXT] [--all]`.
pub fn list(
    config: &Config,
    query: &Query<'_>,
    vault: &Vault,
    services: &Services,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let kinds = match query.kind {
        None => Kinds::Text,
        Some(text) => match Kinds::parse(text) {
            Some(kinds) => kinds,
            None => {
                say(
                    err,
                    &format!(
                        "error: unknown type '{}': use text, image, video, speech, music, embedding, safety or all",
                        strip_control_chars(text)
                    ),
                );
                return EXIT_ERROR;
            }
        },
    };
    let only = query.only;
    let names: Vec<&str> = match only {
        Some(name) if config.providers().contains_key(name) => vec![name],
        Some(name) => {
            say(
                err,
                &format!(
                    "error: no provider named '{}' in the configuration",
                    strip_control_chars(name)
                ),
            );
            return EXIT_ERROR;
        }
        None => config
            .providers()
            .keys()
            .map(String::as_str)
            .filter(|name| !config.is_derived(name))
            .collect(),
    };
    let lookup = key_lookup(vault);
    let redactor = PatternRedactor::new();
    let mut failed = 0_u32;
    for name in names {
        let Some(provider) = config.providers().get(name) else {
            continue;
        };
        say(
            err,
            &format!("asking {name} (up to {:.0}s)...", provider.timeout_s),
        );
        match (services.list_models)(provider, &lookup) {
            Ok(catalog) => show_catalog(name, &provider.model, &catalog, query, kinds, out),
            Err(error) => {
                failed += 1;
                let message = strip_control_chars(&redactor.redact(&error.to_string()));
                say(out, &format!("{name}: [FAIL] {message}"));
            }
        }
    }
    if failed > 0 {
        EXIT_ERROR
    } else {
        say(
            out,
            "To use a model, put its id in `model = \"...\"` under [providers.<name>] in config.toml.",
        );
        EXIT_OK
    }
}

#[cfg(test)]
mod tests {
    use super::tokens;

    #[test]
    fn token_counts_are_short_and_do_not_pretend_precision() {
        assert_eq!(tokens(None), "?");
        assert_eq!(tokens(Some(512)), "512");
        assert_eq!(tokens(Some(8192)), "8k");
        assert_eq!(tokens(Some(131_072)), "131k");
        assert_eq!(tokens(Some(1_000_000)), "1M");
        assert_eq!(tokens(Some(1_048_576)), "1M");
        assert_eq!(tokens(Some(2_000_000)), "2M");
        assert_eq!(tokens(Some(1_500_000)), "1.5M");
    }
}
