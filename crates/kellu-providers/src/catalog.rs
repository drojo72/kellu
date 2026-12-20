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

/// What a model produces. Services rarely say it outright, so apart from OpenRouter's declared
/// modalities this is a hint taken from the id; [`ModelKind::Unknown`] means nothing pointed
/// elsewhere and it is treated as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// Text answers (chat, code).
    Text,
    /// Still images.
    Image,
    /// Video.
    Video,
    /// Speech in or out (text to speech, transcription, live audio).
    Speech,
    /// Music.
    Music,
    /// Vector embeddings.
    Embedding,
    /// Safety classifiers and guard models: they judge text, they do not answer.
    Safety,
    /// Nothing said which.
    Unknown,
}

impl ModelKind {
    /// Every kind a person can ask for, in display order.
    pub const ALL: [ModelKind; 8] = [
        ModelKind::Text,
        ModelKind::Image,
        ModelKind::Video,
        ModelKind::Speech,
        ModelKind::Music,
        ModelKind::Embedding,
        ModelKind::Safety,
        ModelKind::Unknown,
    ];

    /// The word used on the command line and in listings.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Video => "video",
            Self::Speech => "speech",
            Self::Music => "music",
            Self::Embedding => "embedding",
            Self::Safety => "safety",
            Self::Unknown => "unknown",
        }
    }

    /// Read a label back (case-insensitive); `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|kind| kind.label() == text)
    }

    /// Whether the model is meant to answer text prompts (an unknown kind is given the benefit of
    /// the doubt: the person sees it marked as unknown).
    #[must_use]
    pub fn answers_text(self) -> bool {
        matches!(self, Self::Text | Self::Unknown)
    }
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
    /// What it produces. Often inferred from the name: see [`ModelKind`].
    pub kind: ModelKind,
    /// What the service says it charges (OpenRouter only).
    pub price: Option<ListedPrice>,
    /// Date after which the service retires it (`YYYY-MM-DD`), when it says.
    pub expires: Option<String>,
}

impl ModelInfo {
    /// Whether the service itself lists it at zero for both prompt and answer. A model without a
    /// listed price is not "not free": the price is simply unknown.
    #[must_use]
    pub fn listed_free(&self) -> bool {
        self.price
            .is_some_and(|p| p.input_per_mtok == 0.0 && p.output_per_mtok == 0.0)
    }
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
#[must_use]
pub fn valid_id(id: &str) -> bool {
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

/// A guess at what a model produces from its id alone. Only a hint: ids are not a contract.
fn kind_from_name(id: &str) -> Option<ModelKind> {
    let id = id.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| id.contains(w));
    if has(&["embed"]) {
        Some(ModelKind::Embedding)
    } else if has(&["guard", "moderation"]) {
        Some(ModelKind::Safety)
    } else if has(&["lyria"]) {
        Some(ModelKind::Music)
    } else if has(&["veo", "video", "sora"]) {
        Some(ModelKind::Video)
    } else if has(&["tts", "transcribe", "whisper", "live", "audio", "speech"]) {
        Some(ModelKind::Speech)
    } else if has(&["image", "imagen", "nano-banana", "flux", "dall-e"]) {
        Some(ModelKind::Image)
    } else {
        None
    }
}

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
        kind: kind_from_name(id).unwrap_or_else(|| {
            match texts(data.get("supportedGenerationMethods")) {
                Some(methods) if methods.contains(&"generateContent") => ModelKind::Text,
                Some(methods) if methods.contains(&"embedContent") => ModelKind::Embedding,
                _ => ModelKind::Unknown,
            }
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

/// Declared output modalities win; without them the name is the hint.
fn compat_kind(id: &str, modes: Option<&[&str]>) -> ModelKind {
    let named = kind_from_name(id);
    let Some(modes) = modes else {
        return named.unwrap_or(ModelKind::Unknown);
    };
    if modes.contains(&"text") {
        return named
            .filter(|kind| *kind == ModelKind::Safety)
            .unwrap_or(ModelKind::Text);
    }
    if modes.contains(&"image") {
        ModelKind::Image
    } else if modes.contains(&"video") {
        ModelKind::Video
    } else if modes.contains(&"audio") {
        ModelKind::Speech
    } else if modes.contains(&"embeddings") {
        ModelKind::Embedding
    } else {
        named.unwrap_or(ModelKind::Unknown)
    }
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
        kind: compat_kind(id, output_modalities.as_deref()),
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
        assert_eq!(model.kind, ModelKind::Text);
        let embedding = parse_one(
            &json!({"name": "models/emb", "supportedGenerationMethods": ["embedContent"]}),
            google_model,
        )
        .unwrap();
        assert_eq!(embedding.kind, ModelKind::Embedding);
        let silent = parse_one(&json!({"name": "models/other"}), google_model).unwrap();
        assert_eq!(silent.kind, ModelKind::Unknown, "not said is not text");
        assert!(silent.kind.answers_text());
        // Google lists image, speech and music models with the text method too: the name decides.
        for (name, kind) in [
            ("gemini-2.5-flash-image", ModelKind::Image),
            ("gemini-3.1-flash-tts-preview", ModelKind::Speech),
            ("lyria-3-pro-preview", ModelKind::Music),
            ("gemini-live-1", ModelKind::Speech),
            ("gemini-transcribe-1", ModelKind::Speech),
            ("gemini-nano-banana-3", ModelKind::Image),
            ("veo-3", ModelKind::Video),
            ("llama-prompt-guard-2-22m", ModelKind::Safety),
        ] {
            let model = parse_one(
                &json!({"name": format!("models/{name}"), "supportedGenerationMethods": ["generateContent"]}),
                google_model,
            )
            .unwrap();
            assert_eq!(model.kind, kind, "{name}");
            assert!(!model.kind.answers_text(), "{name}");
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
            assert_eq!(model.kind, ModelKind::Text, "{text}");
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
        assert_eq!(model.kind, ModelKind::Text);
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
        assert_eq!(model.kind, ModelKind::Text);
        let audio = parse_one(
            &json!({"id": "w", "output_modalities": ["audio"]}),
            compat_model,
        )
        .unwrap();
        assert_eq!(audio.kind, ModelKind::Speech);
        let draws = parse_one(
            &json!({"id": "d", "architecture": {"output_modalities": ["image", "text"]}}),
            compat_model,
        )
        .unwrap();
        assert_eq!(
            draws.kind,
            ModelKind::Text,
            "text among the outputs is still text"
        );
        let image_only = parse_one(
            &json!({"id": "d2", "output_modalities": ["image"]}),
            compat_model,
        )
        .unwrap();
        assert_eq!(image_only.kind, ModelKind::Image);
        let guard = parse_one(
            &json!({"id": "meta/llama-guard-4", "output_modalities": ["text"]}),
            compat_model,
        )
        .unwrap();
        assert_eq!(
            guard.kind,
            ModelKind::Safety,
            "a guard model judges, it does not answer"
        );
        let unnamed = parse_one(&json!({"id": "whisper-large-v3"}), compat_model).unwrap();
        assert_eq!(
            unnamed.kind,
            ModelKind::Speech,
            "no modalities: the name is the hint"
        );
        let plain = parse_one(&json!({"id": "plain"}), compat_model).unwrap();
        assert_eq!(plain.kind, ModelKind::Unknown);
    }

    #[test]
    fn kinds_are_read_back_by_their_labels_and_free_means_listed_at_zero() {
        for kind in ModelKind::ALL {
            assert_eq!(ModelKind::parse(kind.label()), Some(kind));
        }
        assert_eq!(ModelKind::parse(" TEXT "), Some(ModelKind::Text));
        assert_eq!(ModelKind::parse("chat"), None);
        let mut info = parse_one(&json!({"id": "x"}), compat_model).unwrap();
        assert!(!info.listed_free(), "no price listed is not free");
        info.price = Some(ListedPrice {
            input_per_mtok: 0.0,
            output_per_mtok: 0.0,
        });
        assert!(info.listed_free());
        info.price = Some(ListedPrice {
            input_per_mtok: 0.0,
            output_per_mtok: 0.1,
        });
        assert!(!info.listed_free(), "free needs both sides at zero");
    }
}
