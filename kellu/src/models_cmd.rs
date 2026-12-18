//! `kellu models`: which models each service says the key can use, read live from the service.
//!
//! One `GET` per provider and no tokens spent. The listing is shown as the service reported it;
//! nothing is written to the configuration: the person copies the id they want into
//! `model = "..."`.

use std::io::Write;

use kellu_common::text::{Redactor, strip_control_chars};
use kellu_core::config::Config;
use kellu_providers::catalog::{Catalog, ModelInfo};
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

fn line(info: &ModelInfo, width: usize, configured: &str) -> String {
    let mark = if info.id == configured { '*' } else { ' ' };
    let note = match (&info.expires, info.chat) {
        (Some(date), _) => format!("  retires {date}"),
        (None, Some(false)) => "  (no text answers)".to_owned(),
        (None, _) => String::new(),
    };
    format!(
        "{mark} {:<width$}  {:>5} in / {:>5} out{}{note}",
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
    filter: Option<&str>,
    all: bool,
    out: &mut dyn Write,
) {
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
    let usable = |info: &&ModelInfo| all || info.chat != Some(false);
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
    /// Include models without text answers and lift the length limit.
    pub all: bool,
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
    let Query { only, filter, all } = *query;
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
        None => config.providers().keys().map(String::as_str).collect(),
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
            Ok(catalog) => show_catalog(name, &provider.model, &catalog, filter, all, out),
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
