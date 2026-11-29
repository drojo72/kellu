//! Model listings against a scripted local server.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use kellu_providers::ProviderKind;
use kellu_providers::catalog::{MAX_MODELS, list_models, list_models_with};
use kellu_providers::http::Limits;
use serde_json::json;
use support::{KEY, Reply, Server, config, lookup};

fn google(server: &Server) -> kellu_providers::ProviderConfig {
    config(
        ProviderKind::Google,
        &server.url("/v1beta"),
        "x",
        Some("test"),
    )
}

fn compat(server: &Server) -> kellu_providers::ProviderConfig {
    config(
        ProviderKind::OpenAiCompat,
        &server.url("/v1"),
        "x",
        Some("test"),
    )
}

#[test]
fn google_is_listed_with_header_auth_and_the_key_never_in_the_url() {
    let server = Server::start(vec![Reply::Json(
        200,
        json!({"models": [
            {"name": "models/gemini-b", "supportedGenerationMethods": ["generateContent"], "inputTokenLimit": 1000},
            {"name": "models/gemini-a", "displayName": "A"},
        ]})
        .to_string(),
    )]);
    let catalog = list_models(&google(&server), &lookup(Some(KEY))).unwrap();
    let ids: Vec<_> = catalog.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["gemini-a", "gemini-b"], "sorted");
    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].path.starts_with("/v1beta/models?pageSize=1000"),
        "{}",
        seen[0].path
    );
    assert!(!seen[0].path.contains(KEY));
    assert_eq!(
        seen[0].headers.get("x-goog-api-key").map(String::as_str),
        Some(KEY)
    );
    assert!(seen[0].body.is_empty(), "a listing is a GET");
}

#[test]
fn google_pages_are_followed_and_the_token_is_encoded() {
    let server = Server::start(vec![
        Reply::Json(
            200,
            json!({"models": [{"name": "models/a"}], "nextPageToken": "t&x=1 2"}).to_string(),
        ),
        Reply::Json(200, json!({"models": [{"name": "models/b"}]}).to_string()),
    ]);
    let catalog = list_models(&google(&server), &lookup(Some(KEY))).unwrap();
    assert_eq!(catalog.models.len(), 2);
    let second = &server.requests()[1].path;
    assert!(second.ends_with("&pageToken=t%26x%3D1%202"), "{second}");
}

#[test]
fn a_listing_that_never_ends_is_cut_off_and_says_so() {
    let page = |n: usize| {
        Reply::Json(
            200,
            json!({"models": [{"name": format!("models/m{n}")}], "nextPageToken": "again"})
                .to_string(),
        )
    };
    let server = Server::start((0..10).map(page).collect());
    let catalog = list_models(&google(&server), &lookup(Some(KEY))).unwrap();
    assert_eq!(server.requests().len(), 5, "at most five pages are read");
    assert!(catalog.truncated);
}

#[test]
fn an_openai_style_listing_uses_bearer_auth_and_reports_prices() {
    let server = Server::start(vec![Reply::Json(
        200,
        json!({"data": [
            {"id": "p/cheap", "context_length": 8000, "pricing": {"prompt": "0.000001", "completion": "0.000003"}},
            {"id": "p/odd id"},
            {"id": "q"},
        ]})
        .to_string(),
    )]);
    let catalog = list_models(&compat(&server), &lookup(Some(KEY))).unwrap();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.dropped, 1, "the unsafe id is counted, not shown");
    let cheap = catalog.models.iter().find(|m| m.id == "p/cheap").unwrap();
    assert!((cheap.price.unwrap().input_per_mtok - 1.0).abs() < 1e-9);
    let seen = &server.requests()[0];
    assert_eq!(seen.path, "/v1/models");
    assert_eq!(
        seen.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {KEY}").as_str())
    );
}

#[test]
fn duplicates_and_floods_are_bounded() {
    let many: Vec<_> = (0..MAX_MODELS + 50)
        .map(|n| json!({"id": format!("m{n}")}))
        .collect();
    let server = Server::start(vec![Reply::Json(200, json!({"data": many}).to_string())]);
    let catalog = list_models(&compat(&server), &lookup(Some(KEY))).unwrap();
    assert_eq!(catalog.models.len(), MAX_MODELS);
    assert!(catalog.truncated);
    let server = Server::start(vec![Reply::Json(
        200,
        json!({"data": [{"id": "same"}, {"id": "same"}]}).to_string(),
    )]);
    assert_eq!(
        list_models(&compat(&server), &lookup(Some(KEY)))
            .unwrap()
            .models
            .len(),
        1
    );
}

#[test]
fn a_missing_key_fails_before_any_request() {
    let server = Server::start(vec![]);
    let error = list_models(&google(&server), &lookup(None)).unwrap_err();
    assert!(error.to_string().contains("kellu keys set"), "{error}");
    assert!(server.requests().is_empty());
}

#[test]
fn a_provider_without_authentication_is_listed_without_a_header() {
    let server = Server::start(vec![Reply::Json(
        200,
        json!({"data": [{"id": "llama"}]}).to_string(),
    )]);
    let local = config(ProviderKind::OpenAiCompat, &server.url("/v1"), "x", None);
    assert_eq!(list_models(&local, &lookup(None)).unwrap().models.len(), 1);
    assert!(!server.requests()[0].headers.contains_key("authorization"));
}

#[test]
fn http_errors_are_reported_without_the_key() {
    for (status, retryable) in [(401, false), (403, false), (429, true), (503, true)] {
        let server = Server::start(vec![Reply::Json(
            status,
            json!({"error": {"message": format!("bad key {KEY}")}}).to_string(),
        )]);
        let error = list_models(&google(&server), &lookup(Some(KEY))).unwrap_err();
        assert!(!error.to_string().contains(KEY), "{error}");
        assert_eq!(error.status, status);
        assert_eq!(error.retryable, retryable, "HTTP {status}");
    }
}

#[test]
fn a_redirect_is_refused_so_the_key_never_follows_it() {
    let trap = Server::start(vec![]);
    let server = Server::start(vec![Reply::Redirect(trap.url("/steal"))]);
    let error = list_models(&google(&server), &lookup(Some(KEY))).unwrap_err();
    assert!(error.to_string().contains("redirect refused"), "{error}");
    assert!(trap.requests().is_empty());
}

#[test]
fn malformed_and_oversized_answers_are_refused() {
    for body in ["[]", "not json", "{}", "{\"data\": 5}", "{\"models\": {}}"] {
        let server = Server::start(vec![Reply::Json(200, body.to_owned())]);
        for config in [compat(&server), google(&server)] {
            let server = Server::start(vec![Reply::Json(200, body.to_owned())]);
            let config = kellu_providers::ProviderConfig {
                base_url: if config.kind == ProviderKind::Google {
                    server.url("/v1beta")
                } else {
                    server.url("/v1")
                },
                ..config
            };
            assert!(list_models(&config, &lookup(Some(KEY))).is_err(), "{body}");
        }
    }
    let server = Server::start(vec![Reply::Big(10_000)]);
    let limits = Limits {
        max_response_bytes: 1000,
        ..Limits::default()
    };
    let error = list_models_with(&compat(&server), &lookup(Some(KEY)), limits).unwrap_err();
    assert!(error.to_string().contains("too large"), "{error}");
}

#[test]
fn a_service_that_never_answers_times_out() {
    let server = Server::start(vec![Reply::Stall(Duration::from_secs(3))]);
    let mut slow = compat(&server);
    slow.timeout_s = 0.3;
    assert!(list_models(&slow, &lookup(Some(KEY))).is_err());
}
