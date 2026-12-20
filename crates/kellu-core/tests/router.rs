//! Router behavior with scripted fake providers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kellu_common::{KelluError, ProviderError};
use kellu_core::config::{Config, load_defaults, parse_config};
use kellu_core::ledger::{self, LEDGER_FILENAME, Ledger, Outcome};
use kellu_core::router::{Clock, Router, TaskKind};
use kellu_providers::{
    ChatRequest, ChatResponse, EventStream, Message, Provider, StreamEvent, ToolSpec,
};
use secrecy::SecretString;
use serde_json::json;

const USER: &str = r#"
[providers.a]
kind = "openai_compat"
base_url = "https://a.example.com/v1"
model = "m"
timeout_s = 5
[providers.b]
kind = "openai_compat"
base_url = "https://b.example.com/v1"
model = "m"
timeout_s = 5
[providers.c]
kind = "openai_compat"
base_url = "https://c.example.com/v1"
model = "m"
timeout_s = 5
[routing.general]
primary = "a"
backup = ["b", "c"]
[routing.code]
primary = "c"
backup = ["a"]
[router]
total_timeout_s = 100
"#;

fn config() -> Config {
    let user: toml::Table = USER.parse().unwrap();
    parse_config(&load_defaults().unwrap(), Some(&user), None).unwrap()
}

type ChatOutcome = Result<ChatResponse, ProviderError>;
type StreamScript = Vec<Result<StreamEvent, ProviderError>>;

struct Fake {
    name: String,
    tools: bool,
    chats: Mutex<VecDeque<ChatOutcome>>,
    streams: Mutex<VecDeque<StreamScript>>,
    calls: Arc<AtomicUsize>,
    clock: Option<(Arc<Mutex<f64>>, f64)>,
}

impl Provider for Fake {
    fn name(&self) -> &str {
        &self.name
    }

    fn supports_tools(&self) -> bool {
        self.tools
    }

    fn chat(&self, _request: &ChatRequest) -> ChatOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((time, step)) = &self.clock {
            *time.lock().unwrap() += step;
        }
        self.chats
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ProviderError::new(&self.name, "unscripted")))
    }

    fn stream(&self, _request: &ChatRequest) -> EventStream {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((time, step)) = &self.clock {
            *time.lock().unwrap() += step;
        }
        let script = self.streams.lock().unwrap().pop_front().unwrap_or_default();
        Box::new(script.into_iter())
    }
}

struct Harness {
    router: Router,
    calls: BTreeMap<String, Arc<AtomicUsize>>,
    time: Arc<Mutex<f64>>,
}

impl Harness {
    fn calls(&self, name: &str) -> usize {
        self.calls[name].load(Ordering::SeqCst)
    }
}

struct Spec {
    name: &'static str,
    tools: bool,
    chats: Vec<ChatOutcome>,
    streams: Vec<StreamScript>,
    advance: Option<f64>,
}

fn spec(name: &'static str) -> Spec {
    Spec {
        name,
        tools: true,
        chats: Vec::new(),
        streams: Vec::new(),
        advance: None,
    }
}

impl Spec {
    fn chat(mut self, outcome: ChatOutcome) -> Self {
        self.chats.push(outcome);
        self
    }
    fn stream(mut self, script: StreamScript) -> Self {
        self.streams.push(script);
        self
    }
    fn no_tools(mut self) -> Self {
        self.tools = false;
        self
    }
    fn advancing(mut self, seconds: f64) -> Self {
        self.advance = Some(seconds);
        self
    }
}

fn harness(specs: Vec<Spec>) -> Harness {
    harness_with(specs, config(), None)
}

fn harness_with(specs: Vec<Spec>, config: Config, ledger: Option<Arc<Ledger>>) -> Harness {
    let time = Arc::new(Mutex::new(0.0));
    let clock: Clock = {
        let time = Arc::clone(&time);
        Arc::new(move || *time.lock().unwrap())
    };
    let mut providers: BTreeMap<String, Box<dyn Provider>> = BTreeMap::new();
    let mut calls = BTreeMap::new();
    for spec in specs {
        let counter = Arc::new(AtomicUsize::new(0));
        calls.insert(spec.name.to_owned(), Arc::clone(&counter));
        providers.insert(
            spec.name.to_owned(),
            Box::new(Fake {
                name: spec.name.to_owned(),
                tools: spec.tools,
                chats: Mutex::new(spec.chats.into()),
                streams: Mutex::new(spec.streams.into()),
                calls: counter,
                clock: spec.advance.map(|step| (Arc::clone(&time), step)),
            }),
        );
    }
    let router = Router::new(config, providers, clock);
    let router = match ledger {
        Some(ledger) => router.with_ledger(ledger),
        None => router,
    };
    Harness {
        router,
        calls,
        time,
    }
}

fn answer(provider: &str, text: &str) -> ChatOutcome {
    Ok(ChatResponse {
        text: text.to_owned(),
        provider: provider.to_owned(),
        model: None,
        tool_calls: Vec::new(),
        finish_reason: None,
        usage: None,
    })
}

fn fail(provider: &str, reason: &str, status: u16, retryable: bool) -> ProviderError {
    ProviderError::new(provider, reason)
        .with_status(status)
        .retryable(retryable)
}

fn request() -> ChatRequest {
    ChatRequest::new(vec![Message::user("hi")]).unwrap()
}

fn with_tools() -> ChatRequest {
    request().with_tools(vec![ToolSpec {
        name: "t".to_owned(),
        description: "d".to_owned(),
        parameters: json!({"type": "object"}),
    }])
}

fn failures(error: KelluError) -> Vec<(String, u16, String, bool)> {
    let KelluError::AllProvidersFailed { failures, .. } = error else {
        panic!("not an all-providers-failed error: {error}");
    };
    failures
        .into_iter()
        .map(|f| (f.provider, f.status, f.message, f.retryable))
        .collect()
}

fn done(provider: &str, text: &str) -> Result<StreamEvent, ProviderError> {
    Ok(StreamEvent::Done(Box::new(answer(provider, text).unwrap())))
}

fn text(piece: &str) -> Result<StreamEvent, ProviderError> {
    Ok(StreamEvent::Text(piece.to_owned()))
}

#[test]
fn first_provider_answers_when_it_works() {
    let h = harness(vec![
        spec("a").chat(answer("a", "from a")),
        spec("b"),
        spec("c"),
    ]);
    let response = h.router.chat(TaskKind::General, &request()).unwrap();
    assert_eq!(
        (response.text.as_str(), h.calls("a"), h.calls("b")),
        ("from a", 1, 0)
    );
}

#[test]
fn retryable_error_falls_back_to_the_next_provider() {
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "slow", 503, true))),
        spec("b").chat(answer("b", "from b")),
        spec("c"),
    ]);
    assert_eq!(
        h.router.chat(TaskKind::General, &request()).unwrap().text,
        "from b"
    );
    assert_eq!((h.calls("a"), h.calls("b"), h.calls("c")), (1, 1, 0));
}

#[test]
fn non_retryable_error_also_falls_back() {
    // HTTP 402 (no balance) is not retryable on the same provider, yet another one may answer.
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "insufficient balance", 402, false))),
        spec("b").chat(answer("b", "from b")),
        spec("c"),
    ]);
    assert_eq!(
        h.router
            .chat(TaskKind::General, &request())
            .unwrap()
            .provider,
        "b"
    );
}

#[test]
fn all_failures_are_reported_in_order() {
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "one", 500, true))),
        spec("b").chat(Err(fail("b", "two", 402, false))),
        spec("c").chat(Err(fail("c", "three", 0, true))),
    ]);
    let error = h.router.chat(TaskKind::General, &request()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "all providers failed for task 'general': a: one; b: two; c: three"
    );
    assert_eq!(
        failures(error),
        vec![
            ("a".to_owned(), 500, "one".to_owned(), true),
            ("b".to_owned(), 402, "two".to_owned(), false),
            ("c".to_owned(), 0, "three".to_owned(), true),
        ]
    );
}

#[test]
fn missing_provider_is_recorded_and_skipped() {
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "down", 500, true))),
        spec("c").chat(answer("c", "from c")),
    ]);
    // "b" is in the configured chain but was never built.
    assert_eq!(
        h.router.chat(TaskKind::General, &request()).unwrap().text,
        "from c"
    );
    let h = harness(vec![spec("a").chat(Err(fail("a", "down", 500, true)))]);
    let list = failures(h.router.chat(TaskKind::General, &request()).unwrap_err());
    assert_eq!(
        list[1],
        (
            "b".to_owned(),
            0,
            "provider is not available".to_owned(),
            false
        )
    );
    assert_eq!(list.len(), 3);
}

#[test]
fn providers_without_tool_support_are_skipped_when_tools_are_requested() {
    let h = harness(vec![
        spec("a").no_tools().chat(answer("a", "no tools here")),
        spec("b").chat(answer("b", "from b")),
        spec("c"),
    ]);
    assert_eq!(
        h.router
            .chat(TaskKind::General, &with_tools())
            .unwrap()
            .provider,
        "b"
    );
    assert_eq!(h.calls("a"), 0);
    // Without tools, the first provider is used again.
    assert_eq!(
        h.router
            .chat(TaskKind::General, &request())
            .unwrap()
            .provider,
        "a"
    );
}

#[test]
fn nothing_is_tried_when_no_provider_supports_the_request() {
    let h = harness(vec![
        spec("a").no_tools(),
        spec("b").no_tools(),
        spec("c").no_tools(),
    ]);
    let list = failures(h.router.chat(TaskKind::General, &with_tools()).unwrap_err());
    assert_eq!(list.len(), 3);
    assert!(
        list.iter()
            .all(|(_, _, message, _)| message == "does not support tool calling")
    );
    assert_eq!(h.calls("a") + h.calls("b") + h.calls("c"), 0);
}

#[test]
fn task_selects_its_own_chain() {
    let h = harness(vec![
        spec("a").chat(answer("a", "A")),
        spec("b"),
        spec("c").chat(answer("c", "C")),
    ]);
    assert_eq!(h.router.chat(TaskKind::Code, &request()).unwrap().text, "C");
    assert_eq!(
        h.router.chat(TaskKind::General, &request()).unwrap().text,
        "A"
    );
    // `explain` keeps its packaged chain (gemma_direct, openrouter), which this harness did not build.
    let h = harness(vec![spec("a"), spec("b"), spec("c")]);
    let list = failures(h.router.chat(TaskKind::Explain, &request()).unwrap_err());
    let names: Vec<_> = list.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(names, ["gemma_direct", "openrouter"]);
}

#[test]
fn total_time_budget_stops_new_attempts() {
    // The first provider burns the whole 100 s budget before failing.
    let h = harness(vec![
        spec("a")
            .advancing(150.0)
            .chat(Err(fail("a", "slow", 504, true))),
        spec("b").chat(answer("b", "never asked")),
        spec("c"),
    ]);
    let list = failures(h.router.chat(TaskKind::General, &request()).unwrap_err());
    assert_eq!(h.calls("b"), 0);
    assert_eq!(list.len(), 2);
    assert_eq!(
        list[1],
        (
            "b".to_owned(),
            0,
            "total time budget exhausted".to_owned(),
            false
        )
    );
    assert!(*h.time.lock().unwrap() >= 100.0);
}

#[test]
fn from_config_builds_one_provider_per_configured_entry() {
    let lookup: kellu_providers::KeyLookup = Arc::new(|_| None::<SecretString>);
    let config = parse_config(&load_defaults().unwrap(), None, None).unwrap();
    let router = Router::from_config(config, &lookup, kellu_core::router::monotonic_clock());
    let names: Vec<_> = router.provider_names().collect();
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
}

#[test]
fn stream_returns_events_from_the_first_provider() {
    let h = harness(vec![
        spec("a").stream(vec![text("Hel"), text("lo"), done("a", "Hello")]),
        spec("b"),
        spec("c"),
    ]);
    let events: Vec<_> = h
        .router
        .stream(TaskKind::General, &request())
        .map(Result::unwrap)
        .collect();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0], StreamEvent::Text("Hel".to_owned()));
    assert!(matches!(&events[2], StreamEvent::Done(r) if r.text == "Hello"));
    assert_eq!((h.calls("a"), h.calls("b")), (1, 0));
}

#[test]
fn stream_fails_over_before_any_text_was_delivered() {
    let h = harness(vec![
        spec("a").stream(vec![Err(fail("a", "rate limited", 429, true))]),
        spec("b").stream(vec![text("ok"), done("b", "ok")]),
        spec("c"),
    ]);
    let events: Vec<_> = h
        .router
        .stream(TaskKind::General, &request())
        .map(Result::unwrap)
        .collect();
    assert_eq!(events[0], StreamEvent::Text("ok".to_owned()));
    assert_eq!((h.calls("a"), h.calls("b")), (1, 1));
}

#[test]
fn stream_does_not_fail_over_after_text_was_delivered() {
    let h = harness(vec![
        spec("a").stream(vec![
            text("partial"),
            Err(fail("a", "connection lost", 0, true)),
        ]),
        spec("b").stream(vec![text("from b"), done("b", "from b")]),
        spec("c"),
    ]);
    let items: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].as_ref().unwrap(),
        &StreamEvent::Text("partial".to_owned())
    );
    assert!(matches!(&items[1], Err(KelluError::Provider(e)) if e.reason == "connection lost"));
    assert_eq!(
        h.calls("b"),
        0,
        "switching providers would contradict what the user saw"
    );
}

#[test]
fn stream_reports_all_failures() {
    let h = harness(vec![
        spec("a").stream(vec![Err(fail("a", "one", 500, true))]),
        spec("b").stream(vec![Err(fail("b", "two", 402, false))]),
        spec("c").stream(vec![Err(fail("c", "three", 0, true))]),
    ]);
    let mut stream = h.router.stream(TaskKind::General, &request());
    let error = stream.next().unwrap().unwrap_err();
    assert_eq!(
        error.to_string(),
        "all providers failed for task 'general': a: one; b: two; c: three"
    );
    assert!(
        stream.next().is_none(),
        "the stream ends after the final error"
    );
}

#[test]
fn stream_that_never_finishes_counts_as_a_failure() {
    // No events at all: counts as a failure and the next provider is tried.
    let h = harness(vec![
        spec("a").stream(vec![]),
        spec("b").stream(vec![text("ok"), done("b", "ok")]),
        spec("c"),
    ]);
    let events: Vec<_> = h
        .router
        .stream(TaskKind::General, &request())
        .map(Result::unwrap)
        .collect();
    assert_eq!(events.len(), 2);
    // Text without a final event: the user already saw text, so the error is raised.
    let h = harness(vec![
        spec("a").stream(vec![text("cut off")]),
        spec("b"),
        spec("c"),
    ]);
    let items: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert!(
        matches!(&items[1], Err(KelluError::Provider(e)) if e.reason == "stream ended without a final event")
    );
    assert_eq!(h.calls("b"), 0);
}

#[test]
fn stream_stops_starting_providers_when_the_time_budget_is_spent() {
    let h = harness(vec![
        spec("a")
            .advancing(150.0)
            .stream(vec![Err(fail("a", "slow", 504, true))]),
        spec("b").stream(vec![text("never"), done("b", "never")]),
        spec("c"),
    ]);
    let items: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert_eq!(items.len(), 1);
    let error = items.into_iter().next().unwrap().unwrap_err();
    let list = failures(error);
    assert_eq!(list[1].2, "total time budget exhausted");
    assert_eq!(h.calls("b"), 0);
}

fn counted(provider: &str, text: &str, prompt: u64, completion: u64) -> ChatOutcome {
    let mut response = answer(provider, text).unwrap();
    response.usage = Some(kellu_providers::Usage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(completion),
    });
    Ok(response)
}

#[test]
fn answers_are_counted_as_the_service_reported_them() {
    let h = harness(vec![
        spec("a")
            .chat(counted("a", "one", 10, 3))
            .chat(counted("a", "two", 20, 4)),
        spec("b"),
        spec("c"),
    ]);
    assert!(h.router.usage().is_empty());
    h.router.chat(TaskKind::General, &request()).unwrap();
    h.router.chat(TaskKind::General, &request()).unwrap();
    let usage = h.router.usage();
    assert_eq!(usage.total.requests, 2);
    assert_eq!(
        (usage.total.prompt_tokens, usage.total.completion_tokens),
        (30, 7)
    );
    assert_eq!(usage.models.len(), 1);
    assert_eq!(usage.models[0].0, "a/m");
}

#[test]
fn a_failed_attempt_is_not_counted_and_the_provider_that_answered_is() {
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "rate limited", 429, true))),
        spec("b").chat(counted("b", "ok", 7, 2)),
        spec("c"),
    ]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    let usage = h.router.usage();
    assert_eq!(usage.total.requests, 1);
    assert_eq!(usage.models, [("b/m".to_owned(), usage.total)]);
}

#[test]
fn a_request_that_fails_everywhere_counts_nothing() {
    let h = harness(vec![
        spec("a").chat(Err(fail("a", "down", 500, false))),
        spec("b").chat(Err(fail("b", "down", 500, false))),
        spec("c").chat(Err(fail("c", "down", 500, false))),
    ]);
    assert!(h.router.chat(TaskKind::General, &request()).is_err());
    assert!(h.router.usage().is_empty());
}

#[test]
fn an_answer_without_counts_is_flagged_not_invented() {
    let h = harness(vec![
        spec("a").chat(answer("a", "hi")),
        spec("b"),
        spec("c"),
    ]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    let usage = h.router.usage();
    assert_eq!(
        (
            usage.total.requests,
            usage.total.unreported,
            usage.total.prompt_tokens
        ),
        (1, 1, 0)
    );
}

#[test]
fn a_stream_is_counted_once_when_it_finishes_and_not_when_it_breaks() {
    let mut finished = done("a", "hello");
    if let Ok(StreamEvent::Done(response)) = &mut finished {
        response.usage = Some(kellu_providers::Usage {
            prompt_tokens: Some(12),
            completion_tokens: Some(5),
        });
    }
    let h = harness(vec![
        spec("a").stream(vec![text("hel"), finished]).stream(vec![
            text("part"),
            Err(fail("a", "connection lost", 0, true)),
        ]),
        spec("b"),
        spec("c"),
    ]);
    let _: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert_eq!(h.router.usage().total.requests, 1);
    assert_eq!(h.router.usage().total.prompt_tokens, 12);
    let _: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert_eq!(
        h.router.usage().total.requests,
        1,
        "a broken stream is not an answer"
    );
}

#[test]
fn the_estimate_is_calibrated_by_what_the_service_reports() {
    let mut specs = spec("a");
    for _ in 0..5 {
        // "hi" is estimated at 1 token; the service says 2.
        specs = specs.chat(counted("a", "x", 2, 1));
    }
    let h = harness(vec![specs, spec("b"), spec("c")]);
    for i in 0..5 {
        assert_eq!(
            h.router.calibration_milli(TaskKind::General),
            1000,
            "after {i}"
        );
        h.router.chat(TaskKind::General, &request()).unwrap();
    }
    assert_eq!(h.router.calibration_milli(TaskKind::General), 2000);
    assert_eq!(
        h.router.calibration_milli(TaskKind::Code),
        1000,
        "another route, another model"
    );
}

#[test]
fn the_summary_holds_numbers_and_names_only() {
    let h = harness(vec![
        spec("a").chat(counted("a", "SECRET-ANSWER", 10, 3)),
        spec("b"),
        spec("c"),
    ]);
    let request = ChatRequest::new(vec![Message::user("SECRET-PROMPT")]).unwrap();
    h.router.chat(TaskKind::General, &request).unwrap();
    let shown = h.router.usage().lines().join("\n");
    assert!(!shown.contains("SECRET"), "{shown}");
}

#[test]
fn a_cache_hit_is_counted_apart_from_model_requests() {
    let h = harness(vec![spec("a"), spec("b"), spec("c")]);
    h.router.note_cache_hit(TaskKind::General, 40);
    let usage = h.router.usage();
    assert_eq!(
        (
            usage.total.requests,
            usage.cache_hits,
            usage.cache_saved_tokens
        ),
        (0, 1, 40)
    );
}

const PRICED: &str = r#"
[providers.a]
kind = "openai_compat"
base_url = "https://a.example.com/v1"
model = "m"
timeout_s = 5
price_unit = "credits"
price_input_per_mtok = 1
price_output_per_mtok = 3
[providers.b]
kind = "openai_compat"
base_url = "https://b.example.com/v1"
model = "m"
timeout_s = 5
[routing.general]
primary = "a"
backup = ["b"]
"#;

fn ledgered(specs: Vec<Spec>) -> (Harness, tempfile::TempDir) {
    let user: toml::Table = PRICED.parse().unwrap();
    let config = parse_config(&load_defaults().unwrap(), Some(&user), None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(dir.path(), Arc::new(|| 1_700_000_000)).unwrap();
    (harness_with(specs, config, Some(Arc::new(ledger))), dir)
}

#[test]
fn an_answer_is_recorded_with_its_cost_in_the_services_unit() {
    let (h, dir) = ledgered(vec![
        spec("a").chat(counted("a", "x", 1000, 100)),
        spec("b"),
    ]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    let loaded = ledger::load(dir.path()).unwrap();
    assert_eq!(loaded.entries.len(), 1);
    let entry = &loaded.entries[0];
    assert_eq!(
        (
            entry.provider.as_str(),
            entry.model.as_str(),
            entry.task.as_str()
        ),
        ("a", "m", "general")
    );
    assert_eq!((entry.prompt, entry.completion), (Some(1000), Some(100)));
    assert_eq!(entry.outcome, Outcome::Answered);
    // 1000 * 1 + 100 * 3 millionths of a credit.
    assert_eq!(
        (entry.cost_micro, entry.unit.as_deref()),
        (Some(1300), Some("credits"))
    );
    assert_eq!(entry.ts, 1_700_000_000);
}

#[test]
fn latency_is_measured_with_the_routers_clock() {
    let (h, dir) = ledgered(vec![
        spec("a").advancing(2.5).chat(counted("a", "x", 1, 1)),
        spec("b"),
    ]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    assert_eq!(
        ledger::load(dir.path()).unwrap().entries[0].latency_ms,
        2500
    );
}

#[test]
fn a_provider_without_a_price_is_recorded_as_unknown_not_free() {
    let (h, dir) = ledgered(vec![
        spec("a").chat(Err(fail("a", "down", 500, false))),
        spec("b").chat(counted("b", "x", 50, 5)),
    ]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    let entry = &ledger::load(dir.path()).unwrap().entries[0];
    assert_eq!(entry.provider, "b");
    assert_eq!((entry.cost_micro, entry.unit.as_deref()), (None, None));
}

#[test]
fn an_answer_without_counts_has_no_cost_even_with_a_price() {
    let (h, dir) = ledgered(vec![spec("a").chat(answer("a", "x")), spec("b")]);
    h.router.chat(TaskKind::General, &request()).unwrap();
    let entry = &ledger::load(dir.path()).unwrap().entries[0];
    assert_eq!(
        (entry.prompt, entry.completion, entry.cost_micro),
        (None, None, None)
    );
}

#[test]
fn failures_and_refusals_leave_no_entry() {
    let (h, dir) = ledgered(vec![
        spec("a").chat(Err(fail("a", "down", 500, false))),
        spec("b").chat(Err(fail("b", "down", 500, false))),
    ]);
    assert!(h.router.chat(TaskKind::General, &request()).is_err());
    assert!(ledger::load(dir.path()).unwrap().entries.is_empty());
}

#[test]
fn a_stream_is_recorded_once_when_it_finishes() {
    let mut finished = done("a", "hello");
    if let Ok(StreamEvent::Done(response)) = &mut finished {
        response.usage = Some(kellu_providers::Usage {
            prompt_tokens: Some(10),
            completion_tokens: Some(2),
        });
    }
    let (h, dir) = ledgered(vec![
        spec("a")
            .stream(vec![text("he"), finished])
            .stream(vec![text("x"), Err(fail("a", "lost", 0, true))]),
        spec("b"),
    ]);
    let _: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    let _: Vec<_> = h.router.stream(TaskKind::General, &request()).collect();
    assert_eq!(ledger::load(dir.path()).unwrap().entries.len(), 1);
}

#[test]
fn a_cache_hit_is_recorded_as_such_with_the_tokens_it_saved() {
    let (h, dir) = ledgered(vec![spec("a"), spec("b")]);
    h.router.note_cache_hit(TaskKind::Explain, 120);
    let entry = &ledger::load(dir.path()).unwrap().entries[0];
    assert_eq!(entry.outcome, Outcome::Cached);
    assert_eq!(
        (entry.prompt, entry.completion, entry.cost_micro),
        (Some(120), None, None)
    );
    assert_eq!(entry.task, "explain");
}

#[test]
fn the_record_holds_no_text_and_a_ledger_that_cannot_write_does_not_break_requests() {
    let (h, dir) = ledgered(vec![
        spec("a").chat(counted("SECRET-ANSWER", "SECRET-ANSWER", 1, 1)),
        spec("b"),
    ]);
    let request = ChatRequest::new(vec![Message::user("SECRET-PROMPT")]).unwrap();
    h.router.chat(TaskKind::General, &request).unwrap();
    let text = std::fs::read_to_string(dir.path().join(LEDGER_FILENAME)).unwrap();
    assert!(!text.contains("SECRET"), "{text}");

    // Take the directory away: the next answer is still delivered.
    std::fs::remove_dir_all(dir.path()).unwrap();
    let (h2, _keep) = ledgered(vec![spec("a").chat(counted("a", "fine", 1, 1)), spec("b")]);
    drop(_keep);
    assert_eq!(
        h2.router.chat(TaskKind::General, &request).unwrap().text,
        "fine"
    );
}

fn capped_config() -> Config {
    let text = format!(
        "{USER}[models.a]\nmax_output_tokens = 512\n[models.b]\nmax_output_tokens = 4096\n"
    );
    let user: toml::Table = text.parse().unwrap();
    parse_config(&load_defaults().unwrap(), Some(&user), None).unwrap()
}

#[test]
fn an_entry_whose_declared_cap_is_below_the_answer_asked_for_is_skipped_without_a_call() {
    let h = harness_with(
        vec![
            spec("a").chat(answer("a", "from a")),
            spec("b").chat(answer("b", "from b")),
            spec("c"),
        ],
        capped_config(),
        None,
    );
    let big = request().with_max_tokens(1024);
    assert_eq!(
        h.router.chat(TaskKind::General, &big).unwrap().provider,
        "b"
    );
    assert_eq!(
        h.calls("a"),
        0,
        "no request is spent on a model that cannot answer in full"
    );
    // A request that fits (or does not say) still goes to the first.
    let small = request().with_max_tokens(512);
    assert_eq!(
        h.router.chat(TaskKind::General, &small).unwrap().provider,
        "a"
    );
    // Unknown caps never block: `c` declares none.
    let h = harness_with(
        vec![spec("c").chat(answer("c", "ok"))],
        capped_config(),
        None,
    );
    assert_eq!(h.router.chat(TaskKind::Code, &big).unwrap().provider, "c");
}

#[test]
fn when_every_entry_is_too_small_the_failure_says_why() {
    let h = harness_with(vec![spec("a"), spec("b")], capped_config(), None);
    let huge = request().with_max_tokens(100_000);
    let list = failures(h.router.chat(TaskKind::General, &huge).unwrap_err());
    assert!(
        list.iter()
            .any(|(name, _, msg, _)| name == "a" && msg.contains("capped at 512")),
        "{list:?}"
    );
    assert_eq!(h.calls("a") + h.calls("b"), 0);
}
