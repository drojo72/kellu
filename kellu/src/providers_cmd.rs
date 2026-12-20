//! `kellu providers test`: one tiny request per provider, to check endpoint, model and key.

use std::io::Write;
use std::sync::Arc;
use std::time::Instant;

use kellu_common::text::{Redactor, strip_control_chars};
use kellu_core::config::Config;
use kellu_providers::base::KeyLookup;
use kellu_providers::types::{ChatRequest, Message};
use kellu_security::{PatternRedactor, Vault};

use crate::cli::{EXIT_ERROR, EXIT_OK, Services, say};

/// A key lookup backed by the vault. Only `ai_*` entries can ever be asked for (see
/// [`Vault::provider_key`]); any failure reads as "no key", which the provider reports.
pub fn key_lookup(vault: &Vault) -> KeyLookup {
    let vault = vault.clone();
    Arc::new(move |name: &str| vault.provider_key(name).ok().flatten())
}

/// Longest `--prompt` accepted, in characters: this is a probe, not a chat.
const MAX_PROMPT_CHARS: usize = 4000;
/// How much of the answer to a `--prompt` is printed.
const SHOWN_ANSWER_CHARS: usize = 400;

/// How `providers test` asks. The default is a one-word probe that never prints the answer.
#[derive(Default)]
pub struct Probe<'a> {
    /// A real question, to see a slow or thinking model at work (needs a provider name).
    pub prompt: Option<&'a str>,
    /// Answer size to allow, in tokens.
    pub max_out: Option<u32>,
    /// Seconds to wait, instead of the provider's own.
    pub timeout: Option<u32>,
}

pub fn test(
    config: &Config,
    only: Option<&str>,
    probe: &Probe<'_>,
    vault: &Vault,
    services: &Services,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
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
    if probe.prompt.is_some() && only.is_none() {
        say(
            err,
            "error: --prompt needs a provider name: it spends tokens on a real question",
        );
        return EXIT_ERROR;
    }
    if probe
        .prompt
        .is_some_and(|p| p.trim().is_empty() || p.chars().count() > MAX_PROMPT_CHARS)
    {
        say(
            err,
            &format!("error: --prompt must have text and at most {MAX_PROMPT_CHARS} characters"),
        );
        return EXIT_ERROR;
    }
    let lookup = key_lookup(vault);
    let redactor = PatternRedactor::new();
    let Some(request) = ChatRequest::new(vec![Message::user(
        probe.prompt.unwrap_or("Reply with the single word: ok"),
    )])
    .map(|request| request.with_max_tokens(probe.max_out.unwrap_or(8))) else {
        return EXIT_ERROR;
    };
    let mut failed = 0_u32;
    for name in names {
        let Some(configured) = config.providers().get(name) else {
            continue;
        };
        let mut provider_config = configured.clone();
        if let Some(seconds) = probe.timeout {
            provider_config.timeout_s = f64::from(seconds);
        }
        let provider_config = &provider_config;
        let provider = (services.build_probe)(provider_config, &lookup);
        // Progress goes to stderr first, so a slow provider does not look like a freeze.
        say(
            err,
            &format!(
                "testing {name} (up to {:.0}s)...",
                provider_config.timeout_s
            ),
        );
        let started = Instant::now();
        match provider.chat(&request) {
            Ok(response) => {
                say(
                    out,
                    &format!(
                        "[  ok] {name}: {} ({:.1}s)",
                        provider_config.model,
                        started.elapsed().as_secs_f64()
                    ),
                );
                if probe.prompt.is_some() {
                    let finish = response.finish_reason.as_deref().unwrap_or("?");
                    let count = |n: Option<u64>| n.map_or("?".to_owned(), |n| n.to_string());
                    let (prompt_tokens, answer_tokens) = response
                        .usage
                        .map_or((None, None), |u| (u.prompt_tokens, u.completion_tokens));
                    say(
                        out,
                        &format!(
                            "  stopped: {}; tokens in/out: {}/{}",
                            strip_control_chars(finish),
                            count(prompt_tokens),
                            count(answer_tokens)
                        ),
                    );
                    let text = redactor.redact(&response.text);
                    let shown: String = strip_control_chars(&text)
                        .chars()
                        .take(SHOWN_ANSWER_CHARS)
                        .collect();
                    say(out, &format!("  answer: {}", shown.trim()));
                }
            }
            Err(error) => {
                failed += 1;
                let message = strip_control_chars(&redactor.redact(&error.to_string()));
                say(out, &format!("[FAIL] {name}: {message}"));
            }
        }
    }
    if failed == 0 { EXIT_OK } else { EXIT_ERROR }
}
