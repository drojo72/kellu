//! The model catalog of a service: what its own listing endpoint says a key can use.
//!
//! One `GET`, no tokens spent. Nothing here is fixed in the code: model ids and prices change every
//! few months, so the listing is read live and shown as the service reported it. Everything in the
//! answer is untrusted data: ids are validated, labels are cleaned, the size is bounded, and none
//! of it ever reaches a prompt.
//!
//! Prices are only reported when the service gives them in an unambiguous unit (OpenRouter: USD per
//! token). Google, DeepSeek and Groq list no prices, so those stay for the person to configure.

use std::time::Duration;

use kellu_common::ProviderError;
use serde_json::{Map, Value};

use crate::base::KeyLookup;
use crate::common::{clean_field, malformed, resolve_key};
use crate::google::encode_segment;
use crate::http::{AuthStyle, Credential, Limits, Transport};
use crate::types::{ProviderConfig, ProviderKind};

/// Most models kept from one listing.
pub const MAX_MODELS: usize = 3000;
/// Most pages read from a paginated listing (Google).
const MAX_PAGES: usize = 5;
const PAGE_SIZE: u32 = 1000;
const MAX_ID_LEN: usize = 128;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// A price the service itself reported, in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListedPrice {
    /// Per million prompt tokens.
    pub input_per_mtok: f64,
    /// Per million answer tokens.
    pub output_per_mtok: f64,
}

/// One model of a listing.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    /// The identifier to put in `model = "..."`.
    pub id: String,
    /// The service's display name, when it has one.
    pub display_name: Option<String>,
    /// Largest prompt, in tokens.
    pub context_tokens: Option<u64>,
    /// Largest answer, in tokens.
    pub max_output_tokens: Option<u64>,
    /// Whether it produces text answers; `None` when the service does not say.
    pub chat: Option<bool>,
    /// What the service says it charges (OpenRouter only).
    pub price: Option<ListedPrice>,
    /// Date after which the service retires it (`YYYY-MM-DD`), when it says.
    pub expires: Option<String>,
}

/// A whole listing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Catalog {
    /// Models, sorted by id, without duplicates.
    pub models: Vec<ModelInfo>,
    /// Entries left out because their id was missing or unsafe.
    pub dropped: usize,
    /// Whether the service had more than [`MAX_MODELS`] (or more pages than are read).
    pub truncated: bool,
}

/// Ask the service of `config` which models its key can use.
///
/// # Errors
/// A scrubbed [`ProviderError`]: no key, unsafe endpoint, network failure, HTTP error (a `401` or
/// `403` means the key is wrong or has no access), oversized or malformed response.
pub fn list_models(config: &ProviderConfig, lookup: &KeyLookup) -> Result<Catalog, ProviderError> {
    list_models_with(config, lookup, Limits::default())
}

/// Like [`list_models`] with explicit transport limits (tests lower them).
///
/// # Errors
/// The same as [`list_models`].
pub fn list_models_with(
    config: &ProviderConfig,
    lookup: &KeyLookup,
    limits: Limits,
) -> Result<Catalog, ProviderError> {
    let key = resolve_key(config, lookup)?;
    let style = match config.kind {
        ProviderKind::Google => AuthStyle::GoogleKey,
        ProviderKind::OpenAiCompat => AuthStyle::Bearer,
    };
    let credential = key.map(|key| Credential::new(style, key));
    let timeout = Duration::try_from_secs_f64(config.timeout_s).unwrap_or(DEFAULT_TIMEOUT);
    let transport = Transport::new(timeout, limits);
    let base = config.base_url.trim_end_matches('/');
    let headers = [("accept", "application/json")];
    let mut builder = Builder::default();
    match config.kind {
        ProviderKind::OpenAiCompat => {
            let page = transport.get_json(
                &config.name,
                &format!("{base}/models"),
                &headers,
                credential.as_ref(),
            )?;
            let Some(Value::Array(items)) = page.get("data") else {
                return Err(malformed(&config.name, "no `data` list"));
            };
            for item in items {
                builder.add(item, compat_model);
            }
        }
        ProviderKind::Google => {
            let mut token: Option<String> = None;
            for page_number in 0..MAX_PAGES {
                let mut url = format!("{base}/models?pageSize={PAGE_SIZE}");
                if let Some(token) = &token {
                    url.push_str("&pageToken=");
                    url.push_str(&encode_segment(token));
                }
                let page = transport.get_json(&config.name, &url, &headers, credential.as_ref())?;
                let Some(Value::Array(items)) = page.get("models") else {
                    return Err(malformed(&config.name, "no `models` list"));
                };
                for item in items {
                    builder.add(item, google_model);
                }
                token = page
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty() && t.len() <= 2048)
                    .map(str::to_owned);
                if token.is_none() {
                    break;
                }
                if page_number + 1 == MAX_PAGES {
                    builder.truncated = true;
                }
            }
        }
    }
    Ok(builder.finish())
}

#[derive(Default)]
struct Builder {
    models: Vec<ModelInfo>,
    dropped: usize,
    truncated: bool,
}

impl Builder {
    fn add(&mut self, item: &Value, parse: fn(&Map<String, Value>) -> Option<ModelInfo>) {
        let parsed = item.as_object().and_then(parse);
        match parsed {
            Some(model) if self.models.len() < MAX_MODELS => self.models.push(model),
            Some(_) => self.truncated = true,
            None => self.dropped += 1,
        }
    }

    fn finish(mut self) -> Catalog {
        self.models.sort_by(|a, b| a.id.cmp(&b.id));
        self.models.dedup_by(|a, b| a.id == b.id);
        Catalog {
            models: self.models,
            dropped: self.dropped,
            truncated: self.truncated,
        }
    }
}

/// A model id is put in a configuration file and a URL: a short, plain token or nothing.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && !id.contains("..")
        && !id.starts_with('/')
        && !id.ends_with('/')
        && id.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'+' | b'~')
        })
}

fn label(data: &Map<String, Value>, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .map(clean_field)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn count(data: &Map<String, Value>, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64).filter(|n| *n > 0)
}

fn texts(value: Option<&Value>) -> Option<Vec<&str>> {
    match value {
        Some(Value::Array(items)) => Some(items.iter().filter_map(Value::as_str).collect()),
        _ => None,
    }
}

fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// Words in a Google model id that mark it as made for something other than text answers. Google
/// lists image, speech and music models with the same `generateContent` method as the text ones, so
/// the method alone cannot tell them apart; the name is the only hint, and it is only a hint.
const NOT_TEXT_WORDS: &[&str] = &[
    "tts",
    "image",
    "lyria",
    "live",
    "transcribe",
    "embedding",
    "nano-banana",
    "imagen",
    "veo",
];

fn google_model(data: &Map<String, Value>) -> Option<ModelInfo> {
    let name = data.get("name")?.as_str()?;
    let id = name.strip_prefix("models/").unwrap_or(name);
    if !valid_id(id) {
        return None;
    }
    Some(ModelInfo {
        id: id.to_owned(),
        display_name: label(data, "displayName"),
        context_tokens: count(data, "inputTokenLimit"),
        max_output_tokens: count(data, "outputTokenLimit"),
        chat: texts(data.get("supportedGenerationMethods")).map(|methods| {
            methods.contains(&"generateContent")
                && !NOT_TEXT_WORDS.iter().any(|word| id.contains(word))
        }),
        price: None,
        expires: None,
    })
}

/// OpenRouter prices are USD per token, as strings; `-1` marks a price that depends on routing.
fn listed_price(data: &Map<String, Value>) -> Option<ListedPrice> {
    let Value::Object(pricing) = data.get("pricing")? else {
        return None;
    };
    let per_mtok = |key: &str| {
        pricing
            .get(key)?
            .as_str()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|per_token| per_token * 1_000_000.0)
            .filter(|v| *v <= 1_000_000.0)
    };
    Some(ListedPrice {
        input_per_mtok: per_mtok("prompt")?,
        output_per_mtok: per_mtok("completion")?,
    })
}

fn compat_model(data: &Map<String, Value>) -> Option<ModelInfo> {
    let id = data.get("id")?.as_str()?;
    if !valid_id(id) {
        return None;
    }
    let top = data.get("top_provider").and_then(Value::as_object);
    let output_modalities = texts(
        data.get("architecture")
            .and_then(Value::as_object)
            .and_then(|a| a.get("output_modalities"))
            .or_else(|| data.get("output_modalities")),
    );
    Some(ModelInfo {
        id: id.to_owned(),
        display_name: label(data, "name"),
        context_tokens: count(data, "context_length")
            .or_else(|| count(data, "context_window"))
            .or_else(|| top.and_then(|t| count(t, "context_length"))),
        max_output_tokens: count(data, "max_output_tokens")
            .or_else(|| count(data, "max_completion_tokens"))
            .or_else(|| top.and_then(|t| count(t, "max_completion_tokens"))),
        chat: output_modalities.map(|modes| modes.contains(&"text")),
        price: listed_price(data),
        expires: data
            .get("expiration_date")
            .and_then(Value::as_str)
            .filter(|d| is_date(d))
            .map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse_one(
        value: &Value,
        parse: fn(&Map<String, Value>) -> Option<ModelInfo>,
    ) -> Option<ModelInfo> {
        value.as_object().and_then(parse)
    }

    #[test]
    fn a_google_model_keeps_its_limits_and_whether_it_can_chat() {
        let model = parse_one(
            &json!({
                "name": "models/gemini-x",
                "displayName": "Gemini X",
                "inputTokenLimit": 1_000_000,
                "outputTokenLimit": 65_536,
                "supportedGenerationMethods": ["generateContent", "countTokens"],
            }),
            google_model,
        )
        .unwrap();
        assert_eq!(model.id, "gemini-x");
        assert_eq!(model.display_name.as_deref(), Some("Gemini X"));
        assert_eq!(
            (model.context_tokens, model.max_output_tokens),
            (Some(1_000_000), Some(65_536))
        );
        assert_eq!(model.chat, Some(true));
        let embedding = parse_one(
            &json!({"name": "models/emb", "supportedGenerationMethods": ["embedContent"]}),
            google_model,
        )
        .unwrap();
        assert_eq!(embedding.chat, Some(false));
        let silent = parse_one(&json!({"name": "models/other"}), google_model).unwrap();
        assert_eq!(silent.chat, None, "not said is not no");
        // Google lists image, speech and music models with the text method too: the name decides.
        for not_text in [
            "gemini-2.5-flash-image",
            "gemini-3.1-flash-tts-preview",
            "lyria-3-pro-preview",
            "gemini-live-1",
            "gemini-transcribe-1",
            "gemini-nano-banana-3",
        ] {
            let model = parse_one(
                &json!({"name": format!("models/{not_text}"), "supportedGenerationMethods": ["generateContent"]}),
                google_model,
            )
            .unwrap();
            assert_eq!(model.chat, Some(false), "{not_text}");
        }
        for text in [
            "gemini-3.5-flash",
            "gemini-flash-latest",
            "gemma-4-31b-it",
            "gemini-3.1-pro-preview",
        ] {
            let model = parse_one(
                &json!({"name": format!("models/{text}"), "supportedGenerationMethods": ["generateContent"]}),
                google_model,
            )
            .unwrap();
            assert_eq!(model.chat, Some(true), "{text}");
        }
    }

    #[test]
    fn unsafe_or_missing_ids_are_dropped() {
        for bad in [
            json!({"name": "models/a b"}),
            json!({"name": "models/a\nb"}),
            json!({"name": "models/../etc"}),
            json!({"name": "models//"}),
            json!({"name": "models/"}),
            json!({"name": "models/x\"; rm"}),
            json!({"name": 5}),
            json!({}),
            json!("text"),
            json!({"name": format!("models/{}", "a".repeat(129))}),
        ] {
            assert!(parse_one(&bad, google_model).is_none(), "{bad}");
        }
        assert!(parse_one(&json!({"id": "a\u{1b}[31m"}), compat_model).is_none());
        assert!(parse_one(&json!({"id": "$(x)"}), compat_model).is_none());
        assert!(parse_one(&json!({"id": "mistralai/m-7b:free"}), compat_model).is_some());
        assert!(parse_one(&json!({"id": "~anthropic/claude-latest"}), compat_model).is_some());
    }

    #[test]
    fn labels_are_cleaned_and_bounded() {
        let model = parse_one(
            &json!({"id": "m", "name": format!("Nice\u{1b}[31m\nname{}", "x".repeat(500))}),
            compat_model,
        )
        .unwrap();
        let name = model.display_name.unwrap();
        assert!(!name.contains('\u{1b}') && !name.contains('\n'));
        assert!(name.chars().count() <= 200, "{}", name.chars().count());
    }

    #[test]
    fn openrouter_prices_are_per_token_in_usd_and_become_per_million() {
        let model = parse_one(
            &json!({
                "id": "p/m",
                "context_length": 128_000,
                "pricing": {"prompt": "0.0000005", "completion": "0.000002"},
                "top_provider": {"max_completion_tokens": 8192},
                "architecture": {"output_modalities": ["text"]},
                "expiration_date": "2027-03-01",
            }),
            compat_model,
        )
        .unwrap();
        let price = model.price.unwrap();
        assert!((price.input_per_mtok - 0.5).abs() < 1e-9, "{price:?}");
        assert!((price.output_per_mtok - 2.0).abs() < 1e-9, "{price:?}");
        assert_eq!(model.max_output_tokens, Some(8192));
        assert_eq!(model.chat, Some(true));
        assert_eq!(model.expires.as_deref(), Some("2027-03-01"));
    }

    #[test]
    fn a_price_that_is_not_a_plain_number_is_unknown_never_zero() {
        for pricing in [
            json!({"prompt": "-1", "completion": "-1"}),
            json!({"prompt": "0.1"}),
            json!({"prompt": "free", "completion": "0"}),
            json!({"prompt": 0.1, "completion": 0.2}),
            json!({"prompt": "NaN", "completion": "1"}),
            json!({"prompt": "1e30", "completion": "1"}),
            json!("cheap"),
        ] {
            let model = parse_one(&json!({"id": "m", "pricing": pricing}), compat_model).unwrap();
            assert_eq!(model.price, None, "{pricing}");
        }
        let free = parse_one(
            &json!({"id": "m:free", "pricing": {"prompt": "0", "completion": "0"}}),
            compat_model,
        )
        .unwrap();
        assert_eq!(
            free.price,
            Some(ListedPrice {
                input_per_mtok: 0.0,
                output_per_mtok: 0.0
            }),
            "a service that says zero is free"
        );
    }

    #[test]
    fn expiry_must_be_a_date_and_only_a_date() {
        for bad in ["soon", "2027-3-1", "2027-03-01T00:00", "2027/03/01", ""] {
            let model =
                parse_one(&json!({"id": "m", "expiration_date": bad}), compat_model).unwrap();
            assert_eq!(model.expires, None, "{bad}");
        }
    }

    #[test]
    fn other_services_use_their_own_field_names() {
        let model = parse_one(
            &json!({"id": "g", "context_window": 131_072, "max_output_tokens": 4096, "output_modalities": ["text"]}),
            compat_model,
        )
        .unwrap();
        assert_eq!(
            (model.context_tokens, model.max_output_tokens),
            (Some(131_072), Some(4096))
        );
        assert_eq!(model.chat, Some(true));
        let audio = parse_one(
            &json!({"id": "w", "output_modalities": ["audio"]}),
            compat_model,
        )
        .unwrap();
        assert_eq!(audio.chat, Some(false));
    }
}
