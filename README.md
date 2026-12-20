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

# Kellu

[English](README.md) · [Español](README.es.md)

**Secure and modular AI assistant for the Kate editor that thinks before spending tokens.**

> **Status: pre-0.1.0.** Being rebuilt in Rust with a security-first design. Milestones M0 to M6 are done (workspace, strict configuration, private logs and sessions, `kellu doctor`, `kellu config`, model providers and the router with parity against the prototype, the security layer: keyring vault, redaction, deny globs, scope, grants, permissions and audit log, the bubblewrap sandbox with its escape tests, and the tools: a registry with a mandatory risk per tool, proposed changes that only the core applies after you approve them, sandboxed commands and hardened git, and the frontends: a terminal chat and a Kate LSP server for hover and completion). The model can explain and complete code and chat, but it does not call the tools yet (the agent loop is 0.5.0). The earlier Python and Ruby prototypes live on the `original-python` and `kellu-prototype-ruby` branches and are the behavioral reference for the port. APIs, commands and configuration will change. Not yet released. Security model: see [SECURITY.md](SECURITY.md).

---

## What is Kellu?

Kellu brings AI assistance to [Kate](https://kate-editor.org/) without a heavy graphical stack. It is not just another LLM chat. A small, headless core decides **whether** a model is needed, redacts what leaves your machine, routes each task to the right provider with fallback, runs any process-spawning tool inside a sandbox, and talks to the editor through thin frontends.

## Principles

- **Security first, fail closed.** If a protection is unavailable (for example no sandbox backend), the dangerous capability is disabled instead of running unprotected.
- **Least privilege.** Keys live in the system keyring, separated by tiers. The model never sees secrets. Tools run with the minimum access required.
- **Untrusted by default.** Files, web pages and stored snippets are data, never instructions.
- **Decision cascade.** Rules, then memory, and the LLM as last resort. You can always force a model.
- **Modular and frugal.** A minimal, audited dependency set (pure Rust where possible), optional features, replaceable providers, stores and frontends.
- **Terminal first.** Validate the core before adding any GUI.
- **Adaptable.** Runs on a modest laptop with cloud providers, or on a workstation with local models.

## Version plan

| Version | Focus | Content |
|---|---|---|
| **0.1.0** | Secure base | Modular core, unified providers (OpenAI-compatible, Gemini and Gemma through Google; OpenRouter, DeepSeek and xAI Grok out of the box), keyring vault with tiers, redaction and deny globs, risk-based permissions, **sandbox** (bubblewrap), tools (files, sandboxed shell, git), terminal REPL, LSP for Kate (hover and completion), `kellu doctor` |
| **0.2.0** | Control | Real model catalog per service, enable or disable providers and models, per-provider parameters, router health, AI on/off switch, token and cost management (budget planner, usage ledger with caps, `kellu usage`), exact-match cache, LSP robustness |
| **0.3.0** | Local | Project symbol index, local prediction and hover without a model, cascade rules stage |
| **0.4.0** | Prose | LSP diagnostics, Markdown regions, LanguageTool |
| **0.5.0** | Agent | Agent loop with tools and confirmations, context injection, model-based diagnostics and quick fixes, `kellu-projects` |
| **0.6.0** | Memory | Store of accepted solutions (SQLite by default, PostgreSQL + pgvector optional), memory stage |
| **0.7.0** | Interoperability | Local OpenAI-compatible gateway, ACP agent mode |
| **0.8.0** | Adaptation | Local runtime detection (Ollama, LM Studio, llama.cpp), hardware profiles, MCP server and client |
| **0.9.0** | Hardening | External security review, fuzzing, packaging |
| **1.0.0** | Stable | Stable contracts, closed review, installable by others. See [docs/ROADMAP.md](docs/ROADMAP.md) |
| **Later** | | GUI via existing Kate plugins; Landlock, macOS and Windows sandbox backends |

0.1.0 **intentionally does not include an autonomous agent loop**: tools, permissions and the sandbox are validated separately before a model can trigger them.

## Architecture

```mermaid
flowchart LR
    subgraph FE["Frontends"]
        direction TB
        T["Terminal"]
        K["Kate (LSP)"]
        G["Gateway*"]:::later
        A["ACP*"]:::later
        M["MCP*"]:::later
    end
    subgraph CORE["Kellu core (trusted: keys, network)"]
        direction LR
        S["scope"] --> R["rules*"]:::later --> Mem["memory*"]:::later --> San["sanitizer"] --> Rt["router"]
        Rt --> P["provider"]
        Rt --> Tl["tools<br/>risk levels, permissions"]
    end
    FE --> S
    Tl --> SB["sandbox (bubblewrap)<br/>shell, tests, formatters"]
    Tl --> H["host side, with confirmation<br/>git and gh writes"]
    classDef default fill:#14253D,stroke:#C8A66A,color:#F4F0E7
    classDef later fill:#F4F0E7,stroke:#B87355,color:#14253D,stroke-dasharray:4 3
    style FE fill:none,stroke:#B87355
    style CORE fill:none,stroke:#C8A66A
```

Dashed nodes marked `*` arrive after 0.1.0.

The core has no UI and no side effects on import. Frontends, providers and stores are replaceable adapters. Dependency direction: `frontends → core → tools → sandbox → security → common`, with `providers` and `projects` also below `core` (see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)). A test enforces it.

## Security at a glance

- **Sandbox.** Process-spawning tools run under bubblewrap: no network by default, read-only system, only a staging copy of the project mounted (the real project is never writable), scrubbed environment, no access to `~/.ssh`, `~/.gnupg` or the keyring bus.
- **Key tiers.** `provider` keys are available in the normal flow. `infra` and `db` secrets (cloud, DNS, databases) are not reachable by the assistant unless explicitly enabled with confirmation.
- **Risk levels.** Every tool is `read`, `write`, `destructive` or `network`. Destructive actions require typed confirmation. Git and GitHub writes run on the host, never inside the sandbox.
- **Data egress.** Deny globs (`.env`, keys, certificates) and secret redaction run before anything is sent to a provider. Per-project local-only mode is planned.
- **Memory safety is not isolation.** Rust prevents a class of bugs in Kellu itself; what restricts tools is the sandbox.

Details, threat model and limits: [SECURITY.md](SECURITY.md).

## Decision cascade (design, 0.2.0–0.6.0)

1. **Rules.** Deterministic handling that needs no model (stack detection, git status, known commands).
2. **Memory.** Looks up previously accepted solutions. Reused only if you accepted them or tests passed, similarity is above threshold, and they have not expired. Reused answers are labeled "from memory".
3. **LLM.** Routes by task type to the best provider, with fallback. Force a model with `--model` or an equivalent option.

## Projects and scopes

Projects are discovered under a configurable root and grouped into macro-project, repository and sub-project. Each scope can define rules, preferred providers, resource limits and a privacy mode (for example local-only).

## Agents and extensions

Kellu will speak the open protocols for agents and tools (ACP and MCP, between 0.7.0 and 0.8.0). Agents and MCP servers, whether first-party or third-party, are treated as **untrusted extensions**: they run as sandboxed processes with a scrubbed environment, are enabled only through an explicit per-server allowlist, and every tool they expose needs a declared risk level. There is no per-agent code inside the core; one generic client serves all of them.

Ideas under evaluation, as separate repositories and not part of 0.1.0:

- **kellu-crawler**: focused web crawler for project and research use
- **kellu-ocr**: text extraction (OCR) for old scanned PDFs and similar documents

Results would be delivered to the terminal or as files; delivery inside Kate depends on what its LSP client can display.

## Project layout

```
kellu/
├── Cargo.toml  Cargo.lock  rust-toolchain.toml  deny.toml
├── LICENSE  README.md  README.es.md  SECURITY.md  CHANGELOG.md  HANDOFF.md
├── crates/
│   ├── kellu-common/      # errors, XDG paths, private files, text helpers, endpoint rules, UTC stamps
│   ├── kellu-providers/   # types, HTTP transport, OpenAI-compatible and Google clients, registry
│   ├── kellu-core/        # config, log, session, router (no side effects at startup)
│   ├── kellu-security/    # vault, redaction, deny globs, permissions, scope, grants, audit
│   ├── kellu-sandbox/     # bubblewrap, policy derived from the Grant, staging, limits
│   ├── kellu-projects/    # (M5) discovery, stack detection, scopes
│   ├── kellu-tools/       # registry with mandatory risk level; proposals and apply; files, shell, git, gh
│   └── kellu-frontends/   # REPL, LSP, terminal theme (later: gateway, ACP, MCP server)
├── kellu/                 # binary crate: CLI, doctor
├── docs/                  # ARCHITECTURE.md, PORTING.md, porting/, design notes
└── packaging/             # desktop entry
```

Crates are added **when their milestone starts**, not before. Present today: `kellu-common` (M0), `kellu-core` and `kellu-providers` (M1; clients, transport and router since M2), `kellu-security` (M3), `kellu-sandbox` (M4) `kellu-tools` (M5) and `kellu-frontends` (M6). Still to come: `kellu-projects`, and later a `kellu-memory` crate (0.6.0, SQLite and optional pgvector). The decision cascade lives in `kellu-core` (0.2.0 to 0.6.0) and the MCP client in `kellu-tools` (0.8.0). The dependency direction is enforced by Cargo (a cycle does not compile) and by a test over `cargo metadata`. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/PORTING.md](docs/PORTING.md).

## Quick start

> Commands describe the **target interface** and may change before 0.1.0. Today `kellu --version`, `kellu doctor`, `kellu config path|check|show`, `kellu keys list|set|rm|cleanup-legacy`, `kellu providers test`, `kellu ai on|off|status`, `kellu tools`, `kellu chat` (or plain `kellu` in a terminal) and `kellu lsp` work.

Requirements (Linux first): a Rust toolchain to build from source, `libsecret-tools` (`secret-tool`), `bubblewrap` and `busctl` (part of systemd; only needed to list keys). On Debian/Ubuntu:

```
sudo apt install libsecret-tools bubblewrap
```

Some distributions restrict unprivileged user namespaces (e.g. Ubuntu 24.04); `kellu doctor` tells you whether the sandbox can run.

```
# Once published
cargo install --locked kellu

# Development
git clone https://github.com/<your-user>/kellu.git
cd kellu
cargo build --release       # binary in target/release/kellu
cargo test --workspace

kellu doctor                 # checks configuration, keyring tooling and bubblewrap
kellu config show            # providers, routes and key names (never values)
kellu keys set openrouter    # secret read from stdin (hidden on a terminal), stored in your keyring, never printed
kellu keys list              # names and tiers, never values
kellu providers test         # one tiny request per provider: endpoint, model and key
kellu chat                   # terminal chat (plain `kellu` does the same in a terminal)
kellu ai off                 # nothing is sent to any model until `kellu ai on` (no restart needed)
kellu ai status              # is the AI on right now, and if not, why
kellu tools                  # the tools and the risk of each
```

If you have entries under the previous keyring schema (attribute `kai`), `kellu keys cleanup-legacy` lists them (names only) and `--apply` deletes only those that already exist under the new schema. Copying old entries is not automated.

### Use it inside Kate (LSP)

In Kate: *Settings → Configure Kate → LSP Client → User Server Settings*. Example:

```json
{
  "servers": {
    "kellu": {
      "command": ["/home/YOU/.cargo/bin/kellu", "lsp"],
      "highlightingModeRegex": "^(Rust|Python|Markdown|YAML|JSON|TOML|Bash|C|C\\+\\+|JavaScript|TypeScript)$"
    }
  }
}
```

Use the absolute path: Kate started from a menu often lacks `~/.cargo/bin` in its `PATH`. Kate picks a server by the document's *highlighting mode*, so list the modes you want; do not use `.*`, which would send every kind of file to a provider. The key `kellu` is a name of your own: a key such as `python` or `rust` would *replace* Kate's built-in server for that language. Restart Kate (or the server) after editing this or `config.toml`.

Verified on a real Kate: hover and completion on Rust files. The other modes in the list use the same mechanism but have not been tried, and whether Kate can run Kellu next to another server on the same document (for example `rust-analyzer`) has not been verified.

Hover and completion are **off by default**: Kate asks for them on its own (a mouse pause, a typed identifier) and each one sends code around the cursor to your provider (redacted, never from denied files or files outside the project). Turn them on in `config.toml`:

```toml
[lsp]
hover = true
completion = true
```

**The AI switch.** `kellu ai off` stops everything that would go to a model, at once, even in a Kate that is already running; `kellu ai on` undoes it. For something more lasting, `config.toml` has an `[ai]` section: `enabled = false` is the master switch, `disabled_languages = ["markdown"]` switches it off for those language ids, and `disabled_globs = ["notes/**"]` for files whose path inside the project matches (same syntax as the deny rules). A project can switch the AI off for itself with `"kellu": {"ai": false}` in its Kate settings, never on. With the AI off, hover and completion simply answer with nothing.

**What it costs.** `kellu chat` shows the tokens of the session with `/usage`, and `kellu lsp` prints them when the editor closes it. Every model request is also kept in a private local record (`usage.tsv` in `~/.local/state/kellu/`) with the token counts the service reported, latency and cost, and never any text; `kellu usage --days 30` summarises it by day and by provider/model. Costs are informative and in each service's own unit: give a provider `price_unit = "credits"`, `price_input_per_mtok = 0.5` and `price_output_per_mtok = 2` in `config.toml` and it is priced; with no price the cost is shown as unknown, never as zero. `[usage] ledger = false` keeps nothing.

**Which models can I use?** `kellu models google` asks the service which models your key can really use (one request, no tokens spent) and shows their limits, retirement dates and, where the service reports them, prices; `--filter flash` narrows the list. `--type image|speech|...` and `--free` pick by kind and by listed cost. To assign models to tasks without editing files: `kellu route use code google/gemini-3.5-flash-lite groq --free-first`, `kellu route profile groq --free --max-out 8192` and `kellu route show` (your choices go to `preferences.toml`; free and answer limits are what you declare, never guessed). See `docs/CATALOGS.md` for what each service documents.

The file must live in a project (a `.git` directory, `Cargo.toml` or similar below your home directory); Kate sends your home directory as the root when it finds no project, and Kellu then looks for the project of each file. Replies are synchronous, so a slow provider makes Kate wait.

In 0.1.0 Kellu’s LSP server provides **hover** and **completion**; diagnostics and quick-fix suggestions arrive with LanguageTool in 0.4.0 and the agent work in 0.5.0. Chat, diff previews and ghost text need other frontends (see [docs/design/lsp-capabilities.md](docs/design/lsp-capabilities.md)). Check Kate’s LSP client documentation for the exact format on your version.

## Configuration

| Path | Purpose |
|---|---|
| `~/.config/kellu/` | Providers, routing, scopes, sandbox policy |
| `~/.local/state/kellu/` | Session logs, history (redacted, mode 0700) |
| `~/.cache/kellu/` | Caches |

Configuration is a single TOML file, `~/.config/kellu/config.toml`, merged over packaged defaults. It never holds secrets (use the keyring), endpoints must use HTTPS (plain HTTP only for localhost), unknown keys are errors, and the file must be owned by you and not writable by group or others. Inspect it with `kellu config path`, `kellu config check` and `kellu config show`. Error messages name the offending key and never print its value.

```toml
[routing.code]
primary = "deepseek"
backup = ["openrouter"]

[routing.general]
primary = "google"
backup = ["deepseek", "openrouter"]
```

## Hardware profiles (design target)

| Profile | Target | What runs |
|---|---|---|
| `minimal` | any machine | core + terminal, cloud providers, SQLite |
| `standard` | typical laptop | plus LSP and MCP, small local model for completion |
| `full` | ample RAM or GPU | plus Kate plugin integration, larger local models, PostgreSQL + pgvector |

## Milestones toward 0.1.0

M0 to M2 were first implemented in the Python prototype and are being ported with behavior parity (see [docs/PORTING.md](docs/PORTING.md) and [docs/porting/PARITY.md](docs/porting/PARITY.md)).

- [x] **M0** Repository, Cargo workspace, XDG paths, CI, tests, license, `SECURITY.md`
- [x] **M1** Config with packaged defaults, errors, logging, sessions; no side effects at startup
- [x] **M2** Providers: OpenAI-compatible client (streaming, tools), Google, router with timeouts and fallback
- [x] **M3** `kellu keys` with tiers, `kellu providers test`, scrubbed environment, deny globs, redaction v1, risk-based permissions, scope and grants, audit log
- [x] **M4** Sandbox: bubblewrap with a policy derived from the `Grant`, staging copy, resource limits, `kellu doctor`, escape tests against real bubblewrap
- [x] **M5** Tools with declared schemas and risk levels: files, sandboxed shell, read-only git; git/gh writes on host with confirmation
- [x] **M6** Terminal REPL on top of the core; LSP for Kate (hover, completion)
- [ ] **M7** Documentation and 0.1.0 tag

## Related projects

Kellu is independent, but is designed to interoperate with other AI efforts for Kate rather than replace them:

- [KateAI](https://github.com/ObiWindu/KateAI) — Kate plugin with a full agent GUI experience.
- [kate-agents](https://github.com/Mte90/kate-agents) — Kate plugin that brings Zed-style agents into the editor.

Interoperability is a goal, not an existing integration. No endorsement by their authors is implied.

## About the name

*Kellu* means "helper" in Mapudungun, the language of the Mapuche people. The name reflects the project’s purpose: an assistant that helps, quietly, inside the tools you already use.

## Contributing

The project is young and the architecture is still moving, so open an issue before large changes. Especially welcome: security review, sanitization, provider abstractions, LSP integration, and data schemas for development-oriented memory. **Report vulnerabilities privately**, as described in [SECURITY.md](SECURITY.md).

## License

MIT. See [LICENSE](LICENSE).

## Disclaimer

Kate is a text editor developed by the KDE community. Kellu is an independent project and is not affiliated with, sponsored by, or endorsed by KDE. AI-generated output can be incorrect: review suggestions before applying them.
