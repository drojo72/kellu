<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="/assets/branding/svg/kellu-logo-color-dark.svg">
    <img alt="Kellu" src="/assets/branding/svg/kellu-logo-color-light.svg" width="350">
  </picture>
</p>
<p align="center">
    <em>Local-first, modular AI assistant & LSP CLI built with Rust</em>
</p>

---

# Changelog

All notable changes to this project are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.0] - 2026-12-19 "Control"

Providers, models, tokens and cost. A token spent is the last resort: the AI switch, the exact
cache and the budget planner come before the router.

**Not in this release (moved to the 0.2.x tail, nothing half done):** the on-disk catalog cache,
router health (cooldown of a failing primary), LSP worker thread, `$/cancelRequest` and
`window/showMessage`, advanced provider settings (reasoning level, rate limits), project-level
enable/disable, cost policies and daily caps, prompt presets, `kellu bench`.

#### Added
- **AI switch.** `[ai]` in `config.toml` (`enabled`, `disabled_languages`, `disabled_globs`, strict
  keys, validated like the deny rules) and `kellu ai on|off|status`, which creates or removes a
  private flag file in the state directory. `kellu-core::switch::AiSwitch` is the first check of
  every `Assistant` request, before the cache and the planner; `KelluError::AiOff` says why. A
  project can switch it off (`"kellu": {"ai": false}`), never on. It fails closed. In the LSP an
  off request answers with no data and no log noise, and is not remembered, so turning the AI on
  again works at once. `kellu config show` shows the section; `kellu lsp` does not advertise hover
  or completion when the configuration has the AI off.
- `Snippet::path` (the document's path inside its project; only the switch reads it).
- `kellu-core::plan`: token budget planning with no model call. A deliberately pessimistic token
  estimate (ASCII a quarter token per character, anything else half), loss-free compaction (blank
  runs, trailing spaces; never the line being typed) and a window narrowing that shrinks both sides
  of the cursor together.
- `kellu-core::cache`: exact-match answer cache, in memory, with TTL, entry and byte caps. The key
  is a SHA-256 of task, route, sampling settings and the redacted messages; only the key and the
  cleaned answer are kept, never the prompt. Failures and empty answers are never cached.
- `Assistant` uses both: a repeated hover or completion costs no tokens; a prompt over
  `Limits::prompt_tokens` (default 4000) is compacted (blank runs first, then the code farthest from
  the cursor) and, if it still does not fit, refused with the new `KelluError::PromptTooLarge`
  before anything is sent. The chat drops its oldest turns for the token budget and refuses a newest
  message that alone does not fit.
- `Router::clock` and `Router::route_fingerprint`.
- **Token counter.** `kellu-core::usage` counts, in the `Router` (the one place every answer passes,
  plain or streamed), the prompt and answer tokens **as the service reported them**, per
  `provider/model` and in total, flagging answers that came back without a count. Cache hits are
  counted apart, with the estimated prompt they did not send. Numbers only: never a prompt, an
  answer or a key. Session memory only; the persistent ledger is the next step. `/usage` in
  `kellu chat` shows it; `kellu lsp` prints it to stderr when the editor exits.
- **Calibrated estimate.** The planner's pessimistic estimate is scaled per model by the measured
  ratio of reported to estimated prompt tokens (needs 5 samples, bounded to 0.5x-3x, old samples
  fade), so a model that counts Spanish or code differently is planned with its own number.
  `plan::estimate_request` and `plan::scale_tokens`.
- **Usage ledger and `kellu usage`.** `kellu-core::ledger` keeps a private record of every model
  request in `usage.tsv` in the state directory: provider, model and task (names from the
  configuration), the token counts the service reported, latency, outcome (`ok` or `cache`) and the
  cost. Same kind of file as the log: 0600 in a 0700 directory, no symlinks, rotated at 1 MiB with
  five generations kept. It never holds a prompt, an answer, a path or a key; names are cleaned so
  they cannot break or forge a line. The format is versioned tab-separated text (`v1`), so it needs
  no new dependency. Writing is best effort (a failure is logged and never reaches the request);
  reading refuses a symlink, a file that is not yours or is writable by others, and a file over
  4 MiB, and skips and counts lines it does not understand.
- **Informative cost, in the service's own unit.** Optional per-provider keys `price_unit`,
  `price_input_per_mtok` and `price_output_per_mtok` (all three or none; the unit is a short plain
  word such as `USD` or `credits`; strict bounds). The cost is computed when the answer arrives,
  from the counts the service reported, stored in millionths of the unit, and never converted. No
  price, or an answer without counts, is recorded and shown as **unknown, never zero**.
- `kellu usage [--days N]` (default 30, 1 to 3650): totals, by day (UTC) and by provider/model,
  cache hits with the prompt tokens they did not send, and answers that came back without counts.
  `kellu config show` lists the prices and whether the record is on.
- `[usage] ledger = true|false` (default true) keeps or stops the record.
- **Slow (thinking) models.** `kellu route profile ENTRY --timeout SECONDS` (or `timeout_s` under
  `[models."provider/model"]`, 1 to 300) sets how long Kellu waits for that entry alone; the rest
  keep the provider's. `kellu providers test NAME --prompt TEXT [--max-out N] [--timeout S]` asks a
  real question (needs a name: it spends tokens) and prints how it stopped, the token counts and
  the start of the answer, so a model that thinks first can be seen working. The default one-word
  probe allows 8 answer tokens, which a thinking model can spend before it says anything.
- **`kellu route`: choose which models serve each task.** `route show` prints, per task
  (`general`, `code`, `explain`), the order models are tried and what is known about each (free or
  paid or price unknown, answer limit); `route use ROUTE ENTRY... [--free-first]` sets the chain;
  `route reset [ROUTE]` goes back to `config.toml` and the defaults; `route profile ENTRY [--free |
  --paid] [--max-out TOKENS] [--disable | --enable]` records what you know about a model. An entry
  is a provider (`groq`) or a model of one (`google/gemini-3.5-flash-lite`: same endpoint and key,
  another model, counted apart in `kellu usage`). The same can be written by hand in `config.toml`
  (`[routing.X] free_first = true`, `[models."google/x"]`).
  - **Free is what you declare** (`--free`, or a price of zero), never a guess; no price is
    "unknown", not free. `free_first` moves the free entries to the front and keeps the written
    order inside each group.
  - **Viable is decided per request**: an entry whose declared answer limit is below the tokens the
    request asks for is skipped without a call and the failure says why.
  - Choices live in `preferences.toml` next to `config.toml` (private, replaced whole, never half
    written; refused if a symlink or writable by others) and win over `config.toml`. A change is
    validated as the whole configuration it would produce before anything is written. Nothing here
    talks to a service. `kellu models` and `providers test` without a name skip model entries.
  - `toml` gains its `display` feature (no new crate) to write the file.
- **`kellu models --type KIND` and `--free`.** Models are classified as text, image, video, speech,
  music, embedding or safety (guard) models: by the modalities OpenRouter declares, otherwise by a
  hint in the id (only a hint; `unknown` is shown as such and treated as text). `--type` picks one
  kind or `all`; `--free` keeps only models the service itself lists at zero cost (no price listed
  is *not* free; services without prices, such as Google, say so). A model whose reported output
  cap is below what Kellu asks for (1024 tokens) or whose context cannot hold a request is flagged
  `!`; a limit the service did not report is never flagged. Replaces the `chat` flag.
- **`kellu models` hides Google image, speech and music models by name.** Google lists them with the
  same `generateContent` method as the text models, so the method alone claimed they answered text
  (seen on a real key: `lyria-*`, `*-tts`, `*-image`, `gemini-live-*`). `--all` still shows them.
  Token counts of about a million print as `1M` instead of `1048k`. `docs/CATALOGS.md` notes that
  Groq also sends prices (unit assumed) and that a listing is not access.
- **`kellu models [provider] [--filter TEXT] [--all]`.** Asks each service which models the key can
  use, live (one `GET`, no tokens spent): Google by `models.list` (with pages), the rest by
  `GET /models`. Shows context and output limits, whether the model answers text, the retirement
  date when the service gives one, OpenRouter's own prices, and marks the configured model (and says
  when it is not in the listing). Nothing is written to the configuration; you copy the id you want
  into `model = "..."`. The listing is untrusted data: validated ids, cleaned labels, bounded size,
  no redirects, no key in URLs or errors. `Transport::get_json` shares the hardened path of the POSTs.
  What each service documents is in `docs/CATALOGS.md`.

#### Fixed
- **Redaction ran after the window was cut**, so a secret straddling the edge of the window (or a
  private key whose `BEGIN` line was cut off) went out as an unredacted fragment. A wide span
  (100 000 characters) is now redacted first and the window is cut afterwards. Covered by two
  negative tests that fail without the fix.

#### Changed
- Workspace version is `0.2.0-dev.7` (the number follows the step, so a stale binary is easy to spot).
- The LSP hover test now distinguishes the server's per-version cache from the assistant's
  exact-match cache: the same text in a new version costs no provider call.

## [0.1.0]

Tagged `v0.1.0`. Its `Cargo.toml` still says `0.1.0-dev.0`: the version number was not bumped
before tagging, and `0.2.0` is the first release whose binary reports its own version.

### Changed
- Packaged routes: `code` and `explain` now start with `gemma_direct` (the old primaries failed on
  balance or demand and made the first hover take seconds). Provider `groq` uses
  `llama-3.1-8b-instant`: `llama-3.3-70b-versatile` was retired and answered 404 (id not yet
  confirmed with a real call).

### Added
- Packaged provider `groq` (OpenAI-compatible, `llama-3.3-70b-versatile`); the `general` route is
  now `gemma_direct` -> `groq` -> `openrouter` (provisional, for testing).

### Fixed
- The redactor no longer hides long lowercase model ids such as `anthropic/claude-3.5-sonnet`.
- `kellu providers test` caps each probe at the provider's `timeout_s` and shows progress.
- The OpenRouter default model is `openrouter/free`.

### Changed
- The project is being rewritten in pure Rust. The Python prototype (milestones M0 to M2, 185 test
  cases) and the Ruby prototype are preserved on the `original-python` and `kellu-prototype-ruby`
  branches as behavioral references for the port.

### Added
- **M3** (new work, not part of the prototype port):
  - `kellu-security`: keyring vault with tiers deduced from the entry name (a provider's
    `keyring_name` can only resolve into `ai_*`; `infra` and `db` secrets can be stored, listed
    and removed but have no read path), scrubbed child environments (allowlist), redactor v1
    (token formats, private key blocks, assignments, known values, entropy), deny globs, project
    scope opened with `openat2` (`BENEATH`, `NO_SYMLINKS`) that refuses `/`, the home directory
    and its ancestors, `Grant` (read-only by default, per-proposal writes with the hash the user
    saw, network off, expiry), risk-based permissions, and a hash-chained append-only audit log.
  - CLI: `kellu keys list|set|rm|cleanup-legacy` (secrets only through stdin, hidden on a
    terminal) and `kellu providers test`. `kellu doctor` checks `busctl`.
  - Keyring access: `secret-tool` for store, lookup and clear; listing goes through the Secret
    Service over D-Bus with `busctl` and never requests a secret value. Verified against a real
    gnome-keyring (`kellu/tests/real-keyring.sh`).
  - `kellu-core`: sessions redact secrets by default (they used the identity function before).
  - Dependencies: `sha2` (and six RustCrypto crates below it), `zeroize` (already in the tree),
    `rustix` features `stdio` and `termios`.
- **M7** (LSP fix): when Kate sends the home directory as the project root (it does so when it
  finds no project), the server no longer disables itself for good: each document uses the
  project it lives in (the nearest directory with a marker such as `.git`, never the home directory
  or an ancestor). A valid root from the client is never widened. Before this, hover and completion
  returned nothing in that case and the only trace was a line in the private log.
- **M7** (LSP diagnostics): when hover or completion return nothing, the server now writes the
  reason once per cause to the private log (`lsp: hover: ...`): document refused (and why), empty
  model answer, or failed model request. Only paths and reasons are logged, never document text.
- **M7** (token budget): hover and completion request up to 1024 tokens (were 300 and 256). A
  model that reasons before answering (seen with the `openrouter/free` fallback) used the whole
  budget thinking and returned an empty answer with finish reason `length`. The answer is still cut
  to 4000 characters and the prompt still asks for a few sentences.
- **M7** (empty answers): when the model answers with nothing, the private log also names the
  provider, the finish reason and the tokens generated (never any text), to tell a model that spent
  its budget thinking from one that simply had nothing to say.
- **M7** (documentation): the Kate example in the READMEs now uses a key of its own
  (`kellu`, an absolute path and a list of highlighting modes: a key such as `python` replaces Kate's
  built-in server) and says what was verified (hover and completion on Rust files in a real Kate);
  HANDOFF records the design criteria and the plan for a Markdown grammar checker after 0.1.0.
- **M6** (new work):
  - `kellu-frontends` (new crate): the terminal REPL, the Kate LSP server and the terminal theme.
    `kellu chat` (also plain `kellu` when run in a terminal) streams answers; `kellu lsp` serves
    hover and completion on standard input and output. Hand-written JSON-RPC framing over
    `serde_json`: no `lsp-server` or `lsp-types` (no new external dependency).
  - `kellu-core::assist`: the single place where editor text becomes a model request: a bounded
    window around the cursor, secrets redacted, the text fenced as untrusted data (a hostile
    `</kellu-code>` is broken), control characters and fences removed from the answer, and the
    conversation of the REPL bounded and redacted on its way out.
  - `[lsp]` configuration: `hover` and `completion`, both **off by default** (an editor asks for
    them by itself, and each one sends code to a provider). A project (`.kateproject`) can switch a
    feature off through `initializationOptions`, never on.
  - LSP rules: only `file:` URIs; the document must be inside the project scope (refused: `/`, the
    home directory and its ancestors, a root without a project marker), pass the deny globs, and
    not be, or sit behind, a symlink; the check is repeated for every request. Hover answers are
    plain text; completion is one plain-text edit (never snippet syntax) and has no trigger
    characters. Full-text sync; documents over 2 MiB or past 64 are not kept; answers are cached
    per document version.
  - Terminal theme: `<*>` (ASCII), `‹ ◆ ›` (Unicode) or color; `NO_COLOR`, `TERM=dumb`, an unset
    `TERM`, a non-UTF-8 locale and output that is not a terminal lower the level.
  - `kellu chat` and `kellu lsp` start without a keyring (providers that need a key fail with a
    clear error). `kellu lsp` writes warnings to the private log, never to the protocol stream.
- **M5** (new work):
  - `kellu-tools` (new crate): a registry in which every tool declares its risk (a required
    argument of `ToolSpec::new`, pinned per tool by a test) and where the requirement for that risk
    is enforced before the tool runs; what a tool returns is redacted, stripped of control
    characters and bounded. Tools: `list_files`, `read_file`, `search_text`, `propose_edit`,
    `propose_create`, `propose_delete`, `run_command` (sandbox), `git_status`, `git_diff`,
    `git_log`, `git_commit`, `git_push`, `gh_pr_create`.
  - Proposals: edits are resolved to byte offsets against the SHA-256 of the file the user is
    shown, so approving some hunks is a plain selection. Only `apply` writes, through a directory
    descriptor opened beneath the project root: it rechecks every hash, keeps a private backup of
    the originals, writes through a temporary file and an atomic rename, and undoes what it did if
    a later step fails. Deleting needs the path typed.
  - `run_command` runs on the staging copy without network (even when the session allows network
    for `git push`); with `write_back` its changes return as a proposal.
  - Git and `gh` run on the host with a scrubbed environment; reads switch off every setting a
    repository could use to run a program, refuse a repository whose `.git/config` names a filter
    driver, and hide files the deny list hides. There is no force push, `--amend`, branch deletion
    or hook execution.
  - `kellu tools` lists the tools with their risk; `kellu doctor` also looks for `gh`.
  - `kellu-security`: `Scope::open_dir`, `Grant::without_network`. `kellu-sandbox`: `run_host`
    (the same timeout and output cap for the few commands that cannot run in the sandbox).
  - No new external dependencies; `Cargo.lock` only gains the crate.
- **M4** (new work):
  - `kellu-sandbox`: a policy derived from one `Grant` (readable files, network, profile `read-only`
    or `workspace-write`, limits, scrubbed environment), a staging copy of the granted files made
    through the `openat2` scope (private, size capped, deleted on drop) with `changes()` to report
    what a tool modified, created, deleted or left unsafe, the bubblewrap command line (an `argv`
    list, no shell, explicit `--unshare-user`, `--disable-userns`, all capabilities dropped, empty
    `/home` and `/tmp`), resource limits through `prlimit` inside the sandbox, a wall-clock timeout
    that kills the process group, an output cap and a probe of the host.
  - `kellu doctor` checks that bubblewrap can build the sandbox with Kellu's exact options, its
    version against 0.12.0 (a warning that names the advisory and the switch), that `prlimit` works
    inside the sandbox and that the kernel has `openat2`.
  - `config.toml`: `[sandbox] require_patched_bwrap` (default `false`).
  - `kellu-security`: `openat2_available()`.
  - No new external dependencies.
- **M2** (parity with the Python prototype; completes the port, 137 of 137 test functions mapped):
  - `kellu-providers`: provider-neutral types, the `Provider` trait, an OpenAI-compatible client
    (chat, streaming, tool calls), a Google client (Gemini and Gemma, streaming), a registry and a
    hardened HTTP transport on `ureq` with `rustls`.
  - `kellu-core`: the router (`classify_task` with accent folding, fallback along the configured
    chain, tool-support skipping, a total time budget) and its stream variant, which fails over
    only before any text was delivered. An HTTP 402 (no balance) falls back to the next provider.
  - `kellu-common`: `KelluError::AllProvidersFailed` and `ProviderFailure`.
  - Dependencies: `ureq`, `serde_json`, `secrecy` (22 more crates in the tree, including `ring`).
    `deny.toml` allows `CDLA-Permissive-2.0` for the bundled CA list.
- **M1** (parity with the Python prototype):
  - `kellu-core`: strict configuration over the packaged `defaults.toml` (secret-looking keys,
    plain http, URL credentials, unknown keys and unsafe files are rejected; errors name the key
    and never echo values), a private rotating log behind the `log` facade, and Markdown session
    logs.
  - `kellu-providers`: provider configuration types only (clients and the router arrive in M2).
  - `kellu-common`: text helpers (control and format character stripping, truncation, the
    redactor hook), endpoint rules, UTC timestamps and `read_trusted_file`.
  - `kellu config path|check|show`, and a configuration check in `kellu doctor`.
- **M0**: Cargo workspace (`kellu-common`, `kellu`), toolchain pinned to Rust 1.91.1 (edition 2024),
  `deny.toml`, CI workflow, the architecture test, `kellu --version`, `kellu doctor`, XDG paths,
  private files and directories, and the error types.
- `docs/PORTING.md`, `docs/porting/python-tests.txt` and `docs/porting/PARITY.md`: module mapping,
  invariants to preserve, proposed dependencies, the reference tests and their Rust counterparts.
- Design notes: permissions and sandbox, and what Kellu can do through Kate's LSP client.
- Cargo workspace architecture in `docs/ARCHITECTURE.md`.
- `HANDOFF.md`: state, decisions and open items of the port.

### Security
- Provider transport: redirects are refused and never followed; keys travel only in headers (never
  in URLs), are held in `secrecy` types, are validated against header injection and are scrubbed
  from every error and log message; endpoints are rechecked by the transport; response, SSE line
  and total-duration limits; every request is capped at 600 seconds (the prototype capped streams
  only). Plain-http endpoints never use a proxy from the environment (a proxy would see the key
  in cleartext); tool-call ids and provider labels are sanitized.
- Log records are written one per line: newlines in a message are escaped, so a message cannot
  forge further log entries (the Python prototype kept raw newlines).
- Files read as configuration are opened without blocking, so a FIFO placed at the path cannot hang
  the process.
- A session label is redacted before it is turned into a file name.
