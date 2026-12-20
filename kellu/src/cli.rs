//! Command-line parsing and dispatch.
//!
//! Exit codes: 0 ok, 1 error, 2 usage (clap).

use std::ffi::OsString;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

use std::sync::Arc;

use clap::{CommandFactory, Parser, Subcommand};
use kellu_common::app::{DISPLAY_NAME, NAME};
use kellu_core::config::{self, Config};
use kellu_providers::{KeyLookup, Provider, ProviderConfig, build_provider_capped};
use kellu_security::{SecretToolStore, Vault};
use secrecy::SecretString;

use kellu_frontends::theme::Theme;

use crate::{
    ai_cmd, doctor, frontends_cmd, input, keys, models_cmd, providers_cmd, route_cmd, tools_cmd,
    usage_cmd,
};

/// Success.
pub const EXIT_OK: u8 = 0;
/// A runtime error or a failed check.
pub const EXIT_ERROR: u8 = 1;

#[derive(Debug, Parser)]
#[command(
    name = NAME,
    version,
    about = format!("{DISPLAY_NAME}: a secure, modular AI assistant for the Kate editor.")
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check the environment (config, keyring and sandbox tooling)
    Doctor,
    /// Inspect the configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Manage API keys in the OS keyring (values are never printed)
    Keys {
        #[command(subcommand)]
        action: KeysAction,
    },
    /// Check the configured model providers
    Providers {
        #[command(subcommand)]
        action: ProvidersAction,
    },
    /// List the models each service says your key can use (one request each, no tokens spent)
    Models {
        /// Provider name from the configuration (default: all of them)
        name: Option<String>,
        /// Only models whose id or name contains this text
        #[arg(long)]
        filter: Option<String>,
        /// Show every model of every type, with no length limit
        #[arg(long)]
        all: bool,
        /// Kind of model: text (default), image, video, speech, music, embedding, safety, all
        #[arg(long = "type", value_name = "KIND")]
        kind: Option<String>,
        /// Only models the service itself lists at zero cost
        #[arg(long)]
        free: bool,
    },
    /// Choose which models serve each kind of task, and say what you know about them
    Route {
        #[command(subcommand)]
        action: RouteAction,
    },
    /// List the tools the assistant may use and what each needs from you
    Tools,
    /// Switch the AI on or off without editing the configuration or restarting the editor
    Ai {
        #[command(subcommand)]
        action: AiAction,
    },
    /// Show what was spent: tokens and cost by day and by provider/model, from the local record
    Usage {
        /// How many days back to show
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=3650))]
        days: u32,
    },
    /// Chat in the terminal (also what plain `kellu` does when run in a terminal)
    Chat,
    /// Run the language server for Kate on standard input and output (hover and completion)
    Lsp,
}

#[derive(Debug, Subcommand)]
enum KeysAction {
    /// List stored keys with their tier (never values)
    List,
    /// Store a key; the value is read from standard input (hidden on a terminal), never from
    /// arguments. NAME is a provider's short name (`openrouter`) or a full entry name.
    Set {
        /// Provider short name or full entry name
        name: String,
    },
    /// Remove a key
    Rm {
        /// Provider short name or full entry name
        name: String,
    },
    /// Find entries left by the earlier prototype; with --apply, delete those already migrated
    CleanupLegacy {
        /// Delete the entries that already exist as Kellu entries
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ProvidersAction {
    /// Send one tiny request to each provider (or just NAME) to check endpoint, model and key
    Test {
        /// Provider name from the configuration
        name: Option<String>,
        /// Ask this instead of the one-word probe (a longer question shows a slow or thinking
        /// model at work); the start of the answer is printed
        #[arg(long)]
        prompt: Option<String>,
        /// Answer size to allow, in tokens (default 8; thinking models need far more)
        #[arg(long, value_name = "TOKENS", value_parser = clap::value_parser!(u32).range(1..=8192))]
        max_out: Option<u32>,
        /// Seconds to wait (default: the provider's own)
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..=300))]
        timeout: Option<u32>,
    },
}

#[derive(Debug, Subcommand)]
enum RouteAction {
    /// Show, per task, the models in the order they are tried, with what is known about each
    Show,
    /// Set the models of a task (general, code, explain), first choice first
    Use {
        /// The task route
        route: String,
        /// Providers (`groq`) or models of a provider (`google/gemini-3.5-flash-lite`)
        #[arg(required = true)]
        entries: Vec<String>,
        /// Try the models you declared free first, then the rest in the order given
        #[arg(long)]
        free_first: bool,
    },
    /// Forget your choice for a task (or for all of them): back to config.toml and the defaults
    Reset {
        /// The task route (default: all)
        route: Option<String>,
    },
    /// Declare what you know about a model: free or paid, its answer limit, in use or not
    Profile {
        /// A provider or `provider/model`
        entry: String,
        /// It costs nothing to use (you know it from the service's own terms)
        #[arg(long, conflicts_with = "paid")]
        free: bool,
        /// It is not free (also overrides a zero price)
        #[arg(long)]
        paid: bool,
        /// The largest answer it gives, in tokens: a request for more skips it
        #[arg(long, value_name = "TOKENS")]
        max_out: Option<u32>,
        /// Seconds to wait for it: models that think first need longer than the provider's default
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..=300))]
        timeout: Option<u32>,
        /// Take it out of every route
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
        /// Put it back
        #[arg(long)]
        enable: bool,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
enum AiAction {
    /// Show whether anything can be sent to a model right now, and why not
    Status,
    /// Turn the AI on again
    On,
    /// Turn the AI off: nothing is sent to any model until `kellu ai on`
    Off,
}

#[derive(Debug, Clone, Copy, Subcommand)]
enum ConfigAction {
    /// Print the user configuration file location
    Path,
    /// Validate the effective configuration
    Check,
    /// Show providers and routes (never secrets)
    Show,
}

pub(crate) fn say(out: &mut dyn Write, text: &str) {
    // A closed pipe (`kellu doctor | head`) must not crash the process.
    let _ = writeln!(out, "{text}");
}

fn load() -> kellu_common::Result<Config> {
    config::load_config(None)
}

/// Builds the vault when a command needs it (nothing touches the keyring before that).
pub type VaultFactory = Box<dyn Fn() -> kellu_common::Result<Vault>>;
/// Reads a secret from the user: prompt, then the stream for the prompt.
pub type SecretReader = Box<dyn Fn(&str, &mut dyn Write) -> kellu_common::Result<SecretString>>;
/// Builds a provider client from its configuration.
pub type ProviderBuilder = Box<dyn Fn(&ProviderConfig, &KeyLookup) -> Box<dyn Provider>>;

/// Asks a service which models its key can use.
pub type ModelLister = Box<
    dyn Fn(
        &ProviderConfig,
        &KeyLookup,
    ) -> Result<kellu_providers::catalog::Catalog, kellu_common::ProviderError>,
>;

/// Probes the sandbox given the paths of `bwrap` and, if found, `prlimit`.
pub type ProbeBox = Box<dyn Fn(&Path, Option<&Path>) -> kellu_sandbox::Probe>;
/// Standard input for the interactive commands.
pub type InputFactory = Box<dyn Fn() -> Box<dyn BufRead>>;

/// Everything the commands reach outside the process through, so tests can replace it.
pub struct Services {
    pub vault: VaultFactory,
    pub read_secret: SecretReader,
    /// Builds the client `providers test` uses: same as `build_provider` but with a short total cap.
    pub build_probe: ProviderBuilder,
    /// Asks a service which models its key can use (`kellu models`).
    pub list_models: ModelLister,
    pub load: Box<dyn Fn() -> kellu_common::Result<Config>>,
    /// Probes bubblewrap (and `prlimit`) for `kellu doctor`.
    pub probe: ProbeBox,
    /// Builds the clients the assistant talks through (the full per-provider timeout).
    pub build_assistant_provider: ProviderBuilder,
    /// Standard input for `kellu chat` and `kellu lsp`.
    pub stdin: InputFactory,
    /// The terminal theme for `kellu chat`.
    pub theme: Box<dyn Fn() -> Theme>,
    /// Whether standard input and output are both terminals: bare `kellu` chats only then.
    pub interactive: Box<dyn Fn() -> bool>,
    /// The user's home directory (a project root that contains it is refused).
    pub home: Box<dyn Fn() -> kellu_common::Result<std::path::PathBuf>>,
    /// Where the flag file of `kellu ai off` lives. Resolving it creates nothing.
    pub ai_flag: Box<dyn Fn() -> kellu_common::Result<std::path::PathBuf>>,
    /// The configuration file; the preferences file lives next to it. Resolving it creates nothing.
    pub config_file: Box<dyn Fn() -> kellu_common::Result<std::path::PathBuf>>,
    /// The state directory (the usage record lives there). Resolving it creates nothing.
    pub state_dir: Box<dyn Fn() -> kellu_common::Result<std::path::PathBuf>>,
    /// Seconds since the Unix epoch.
    pub wall_clock: kellu_core::ledger::WallClock,
}

impl Services {
    /// The real keyring (`secret-tool` from `PATH`), standard input and network providers.
    pub fn real() -> Self {
        Self {
            vault: Box::new(|| {
                let program = doctor::find_in_path("secret-tool").ok_or_else(|| {
                    kellu_common::KelluError::config(
                        "secret-tool not found; install libsecret-tools (run `kellu doctor`)",
                    )
                })?;
                // `busctl` is only needed to list keys; without it everything else still works.
                let store = SecretToolStore::new(program);
                let store = match doctor::find_in_path("busctl") {
                    Some(busctl) => store.with_busctl(busctl),
                    None => store,
                };
                Ok(Vault::new(Arc::new(store)))
            }),
            read_secret: Box::new(input::read_secret),
            build_probe: Box::new(|config, lookup| {
                let cap = std::time::Duration::try_from_secs_f64(config.timeout_s)
                    .unwrap_or(std::time::Duration::from_secs(60));
                build_provider_capped(config, lookup, cap)
            }),
            list_models: Box::new(kellu_providers::catalog::list_models),
            load: Box::new(load),
            config_file: Box::new(config::user_config_path),
            probe: Box::new(|bwrap, prlimit| {
                kellu_sandbox::probe(bwrap, prlimit, &kellu_sandbox::SystemLayout::host())
            }),
            build_assistant_provider: Box::new(|config, lookup| {
                kellu_providers::build_provider(config, lookup)
            }),
            stdin: Box::new(|| Box::new(std::io::stdin().lock())),
            theme: Box::new(|| {
                Theme::detect(
                    &|name| std::env::var(name).ok(),
                    std::io::stdout().is_terminal(),
                )
            }),
            interactive: Box::new(|| {
                std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
            }),
            home: Box::new(kellu_security::scope::home_dir),
            ai_flag: Box::new(|| {
                kellu_common::paths::state_dir().map(|dir| dir.join(kellu_core::switch::FLAG_FILE))
            }),
            state_dir: Box::new(kellu_common::paths::state_dir),
            wall_clock: kellu_core::ledger::system_clock(),
        }
    }
}

fn config_path(out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    match config::user_config_path() {
        Ok(path) => {
            say(out, &path.display().to_string());
            if !path.exists() {
                say(err, "(file does not exist; packaged defaults are in use)");
            }
            EXIT_OK
        }
        Err(error) => {
            say(err, &format!("error: {error}"));
            EXIT_ERROR
        }
    }
}

fn config_check(out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    match load() {
        Ok(config) => {
            let source = config.source().map_or_else(
                || "packaged defaults only".to_owned(),
                |p| p.display().to_string(),
            );
            say(
                out,
                &format!(
                    "ok: {} providers, {} routes ({source})",
                    config.providers().len(),
                    config.routing().len()
                ),
            );
            EXIT_OK
        }
        Err(error) => {
            say(err, &format!("error: {error}"));
            EXIT_ERROR
        }
    }
}

fn config_show(out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let config = match load() {
        Ok(config) => config,
        Err(error) => {
            say(err, &format!("error: {error}"));
            return EXIT_ERROR;
        }
    };
    say(out, "providers:");
    for (name, provider) in config.providers() {
        let key = match &provider.keyring_name {
            Some(keyring) => match kellu_security::tier::provider_entry(keyring) {
                Ok(entry) => format!("keyring: {entry}"),
                Err(_) => "keyring: invalid name".to_owned(),
            },
            None => "no key".to_owned(),
        };
        say(
            out,
            &format!(
                "  {name:<13} {:<14} {}  {}  ({key})",
                provider.kind.as_str(),
                provider.model,
                provider.base_url
            ),
        );
    }
    let priced: Vec<String> = config
        .providers()
        .keys()
        .filter_map(|name| {
            config.price(name).map(|price| {
                format!(
                    "  {name:<13} {} per million prompt tokens, {} per million answer tokens ({})",
                    kellu_core::ledger::format_micro(
                        (price.input_per_mtok * 1_000_000.0).ceil() as u64
                    ),
                    kellu_core::ledger::format_micro(
                        (price.output_per_mtok * 1_000_000.0).ceil() as u64
                    ),
                    kellu_common::text::strip_control_chars(&price.unit)
                )
            })
        })
        .collect();
    if priced.is_empty() {
        say(out, "prices: none set (costs are shown as unknown)");
    } else {
        say(out, "prices:");
        for line in priced {
            say(out, &line);
        }
    }
    say(out, "routes:");
    for (task, route) in config.routing() {
        let chain: Vec<_> = route.chain().collect();
        say(out, &format!("  {task:<13} {}", chain.join(" -> ")));
    }
    say(
        out,
        &format!(
            "router: total time budget {}s",
            config.router().total_timeout_s
        ),
    );
    say(
        out,
        &format!(
            "ai: {} (off for {} language(s) and {} glob(s)); `kellu ai status` shows the live state",
            if config.ai().enabled { "on" } else { "off" },
            config.ai().disabled_languages.len(),
            config.ai().disabled_globs.len()
        ),
    );
    say(
        out,
        &format!(
            "usage record: {}; `kellu usage` shows it",
            if config.usage().ledger { "on" } else { "off" }
        ),
    );
    EXIT_OK
}

/// Run the CLI with the real services and return the process exit code.
pub fn run<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    run_with(args, out, err, &Services::real())
}

/// Run the CLI over `services` and return the process exit code.
pub fn run_with<I, T>(args: I, out: &mut dyn Write, err: &mut dyn Write, services: &Services) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let text = error.render().to_string();
            if error.use_stderr() {
                let _ = write!(err, "{text}");
            } else {
                let _ = write!(out, "{text}");
            }
            return u8::try_from(error.exit_code()).unwrap_or(EXIT_ERROR);
        }
    };
    let command = match cli.command {
        Some(command) => command,
        None if (services.interactive)() => Command::Chat,
        None => {
            say(out, &Cli::command().render_help().to_string());
            return EXIT_OK;
        }
    };
    match command {
        Command::Doctor => doctor::run(
            &doctor::find_in_path,
            &*services.load,
            &*services.probe,
            out,
        ),
        Command::Keys { action } => {
            let vault = match (services.vault)() {
                Ok(vault) => vault,
                Err(error) => {
                    say(err, &format!("error: {error}"));
                    return EXIT_ERROR;
                }
            };
            match action {
                KeysAction::List => keys::list(&vault, out, err),
                KeysAction::Set { name } => keys::set(&vault, &name, services, out, err),
                KeysAction::Rm { name } => keys::remove(&vault, &name, out, err),
                KeysAction::CleanupLegacy { apply } => {
                    keys::cleanup_legacy(&vault, apply, out, err)
                }
            }
        }
        Command::Providers {
            action:
                ProvidersAction::Test {
                    name,
                    prompt,
                    max_out,
                    timeout,
                },
        } => {
            let config = match (services.load)() {
                Ok(config) => config,
                Err(error) => {
                    say(err, &format!("error: {error}"));
                    return EXIT_ERROR;
                }
            };
            let vault = match (services.vault)() {
                Ok(vault) => vault,
                Err(error) => {
                    say(err, &format!("error: {error}"));
                    return EXIT_ERROR;
                }
            };
            let probe = providers_cmd::Probe {
                prompt: prompt.as_deref(),
                max_out,
                timeout,
            };
            providers_cmd::test(&config, name.as_deref(), &probe, &vault, services, out, err)
        }
        Command::Models {
            name,
            filter,
            all,
            kind,
            free,
        } => {
            let config = match (services.load)() {
                Ok(config) => config,
                Err(error) => {
                    say(err, &format!("error: {error}"));
                    return EXIT_ERROR;
                }
            };
            let vault = match (services.vault)() {
                Ok(vault) => vault,
                Err(error) => {
                    say(err, &format!("error: {error}"));
                    return EXIT_ERROR;
                }
            };
            let query = models_cmd::Query {
                only: name.as_deref(),
                filter: filter.as_deref(),
                all,
                kind: kind.as_deref(),
                free,
            };
            models_cmd::list(&config, &query, &vault, services, out, err)
        }
        Command::Route { action } => match action {
            RouteAction::Show => route_cmd::show(services, out, err),
            RouteAction::Use {
                route,
                entries,
                free_first,
            } => route_cmd::use_models(services, &route, &entries, free_first, out, err),
            RouteAction::Reset { route } => route_cmd::reset(services, route.as_deref(), out, err),
            RouteAction::Profile {
                entry,
                free,
                paid,
                max_out,
                timeout,
                disable,
                enable,
            } => route_cmd::profile(
                services,
                &entry,
                kellu_core::prefs::ProfileEdit {
                    free: if free {
                        Some(true)
                    } else if paid {
                        Some(false)
                    } else {
                        None
                    },
                    max_output_tokens: max_out,
                    timeout_s: timeout,
                    enabled: if disable {
                        Some(false)
                    } else if enable {
                        Some(true)
                    } else {
                        None
                    },
                },
                out,
                err,
            ),
        },
        Command::Ai { action } => match action {
            AiAction::Status => ai_cmd::status(services, out, err),
            AiAction::On => ai_cmd::on(services, out, err),
            AiAction::Off => ai_cmd::off(services, out, err),
        },
        Command::Usage { days } => usage_cmd::show(services, days, out, err),
        Command::Tools => tools_cmd::list(out, err),
        Command::Chat => frontends_cmd::chat(services, out, err),
        Command::Lsp => frontends_cmd::lsp(services, out, err),
        Command::Config { action } => match action {
            ConfigAction::Path => config_path(out, err),
            ConfigAction::Check => config_check(out, err),
            ConfigAction::Show => config_show(out, err),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use kellu_common::ProviderError;
    use kellu_providers::{ChatRequest, ChatResponse, EventStream, StreamEvent};
    use kellu_security::{MemoryStore, SecretStore};
    use secrecy::ExposeSecret;

    use super::*;

    /// The fake wall clock of the tests: 2023-11-14.
    const NOW: i64 = 1_700_000_000;

    /// `(keyring_name asked for, secret found)` per provider call.
    type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

    struct Fake {
        name: String,
        outcome: Result<(), ProviderError>,
        keyring_name: Option<String>,
        lookup: KeyLookup,
        seen: Seen,
    }

    impl Provider for Fake {
        fn name(&self) -> &str {
            &self.name
        }
        fn supports_tools(&self) -> bool {
            false
        }
        fn chat(&self, _: &ChatRequest) -> Result<ChatResponse, ProviderError> {
            if let Some(key) = &self.keyring_name {
                let found = (self.lookup)(key).map(|s| s.expose_secret().to_owned());
                self.seen.lock().unwrap().push((key.clone(), found));
            }
            self.outcome.clone().map(|()| ChatResponse {
                text: "ok".to_owned(),
                provider: self.name.clone(),
                model: None,
                tool_calls: Vec::new(),
                finish_reason: None,
                usage: None,
            })
        }
        fn stream(&self, _: &ChatRequest) -> EventStream {
            match &self.outcome {
                Ok(()) => Box::new(
                    vec![
                        Ok(StreamEvent::Text("ok".to_owned())),
                        Ok(StreamEvent::Done(Box::new(ChatResponse {
                            text: "ok".to_owned(),
                            provider: self.name.clone(),
                            model: None,
                            tool_calls: Vec::new(),
                            finish_reason: None,
                            usage: None,
                        }))),
                    ]
                    .into_iter(),
                ),
                Err(error) => Box::new(std::iter::once(Err(error.clone()))),
            }
        }
    }

    struct Harness {
        store: Arc<MemoryStore>,
        seen: Seen,
        services: Services,
        /// Keeps the directory of the AI flag file alive.
        flag_dir: tempfile::TempDir,
    }

    fn defaults() -> kellu_common::Result<Config> {
        config::load_config(Some(Path::new("/nonexistent/kellu-test/config.toml")))
    }

    fn fake_builder(
        failing: &'static [(&'static str, &'static str)],
        seen: Seen,
    ) -> ProviderBuilder {
        Box::new(move |config, lookup| {
            let outcome = failing
                .iter()
                .find(|(name, _)| *name == config.name)
                .map_or(Ok(()), |(_, reason)| {
                    Err(ProviderError::new(&config.name, *reason).with_status(401))
                });
            Box::new(Fake {
                name: config.name.clone(),
                outcome,
                keyring_name: config.keyring_name.clone(),
                lookup: Arc::clone(lookup),
                seen: Arc::clone(&seen),
            })
        })
    }

    fn harness(failing: &'static [(&'static str, &'static str)], typed: &'static str) -> Harness {
        let store = Arc::new(MemoryStore::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (vault_store, seen_for_builder) = (Arc::clone(&store), Arc::clone(&seen));
        let flag_dir = tempfile::tempdir().unwrap();
        let state = flag_dir.path().join("state");
        let flag = state.join(kellu_core::switch::FLAG_FILE);
        let services = Services {
            vault: Box::new(move || Ok(Vault::new(Arc::clone(&vault_store) as Arc<_>))),
            read_secret: Box::new(move |_, _| Ok(SecretString::from(typed.to_owned()))),
            build_probe: fake_builder(failing, Arc::clone(&seen_for_builder)),
            list_models: Box::new(fake_catalog),
            load: Box::new(defaults),
            config_file: {
                let path = flag_dir.path().join("config.toml");
                Box::new(move || Ok(path.clone()))
            },
            probe: Box::new(|_, _| kellu_sandbox::Probe {
                version: Some(kellu_sandbox::FIRST_PATCHED),
                isolation: Ok(()),
                prlimit: true,
                openat2: true,
            }),
            build_assistant_provider: fake_builder(failing, Arc::clone(&seen_for_builder)),
            stdin: Box::new(|| Box::new(std::io::Cursor::new(Vec::new()))),
            theme: Box::new(|| Theme::at(kellu_frontends::theme::Level::Ascii)),
            interactive: Box::new(|| false),
            home: Box::new(|| Ok(std::path::PathBuf::from("/nonexistent/kellu-home"))),
            ai_flag: Box::new(move || Ok(flag.clone())),
            state_dir: Box::new(move || Ok(state.clone())),
            wall_clock: Arc::new(|| NOW),
        };
        Harness {
            store,
            seen,
            services,
            flag_dir,
        }
    }

    fn run_args(h: &Harness, args: &[&str]) -> (u8, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let argv = std::iter::once("kellu").chain(args.iter().copied());
        let code = run_with(argv, &mut out, &mut err, &h.services);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn set_list_and_rm_use_the_injected_vault() {
        let h = harness(&[], "sk-or-test-0123456789abcdef");
        let (code, out, _) = run_args(&h, &["keys", "set", "openrouter"]);
        assert_eq!(
            (code, out.trim()),
            (0, "stored ai_openrouter_api_key (provider)")
        );
        let (_, listing, _) = run_args(&h, &["keys", "list"]);
        assert!(
            listing.contains("provider  ai_openrouter_api_key"),
            "{listing}"
        );
        assert!(!listing.contains("sk-or-test"));
        let (code, out, _) = run_args(&h, &["keys", "rm", "openrouter"]);
        assert_eq!((code, out.trim()), (0, "removed ai_openrouter_api_key"));
        assert!(run_args(&h, &["keys", "list"]).1.contains("no keys stored"));
    }

    #[test]
    fn infra_keys_are_listed_with_their_tier() {
        let h = harness(&[], "ghp_0123456789abcdefghij");
        run_args(&h, &["keys", "set", "github_token"]);
        let (_, listing, _) = run_args(&h, &["keys", "list"]);
        assert!(listing.contains("infra     github_token"), "{listing}");
    }

    #[test]
    fn cleanup_legacy_is_a_dry_run_unless_applied() {
        let h = harness(&[], "sk-or-test-0123456789abcdef");
        run_args(&h, &["keys", "set", "openrouter"]);
        h.store.add_legacy("ai_openrouter_api_key");
        h.store.add_legacy("github_token");
        let (_, dry, _) = run_args(&h, &["keys", "cleanup-legacy"]);
        assert!(dry.contains("would be removed with --apply"), "{dry}");
        assert!(dry.contains("github_token: kept"), "{dry}");
        let (_, done, _) = run_args(&h, &["keys", "cleanup-legacy", "--apply"]);
        assert!(done.contains("ai_openrouter_api_key: removed"), "{done}");
        assert!(done.contains("github_token: kept"), "{done}");
    }

    #[test]
    fn providers_test_reports_each_provider_and_the_exit_code() {
        let h = harness(&[("deepseek", "bad key")], "x");
        let (code, out, _) = run_args(&h, &["providers", "test"]);
        assert_eq!(code, 1);
        assert!(
            out.contains("[FAIL] deepseek: [deepseek] bad key (HTTP 401)"),
            "{out}"
        );
        assert!(out.contains("[  ok] "), "{out}");
        let (code, out, _) = run_args(&h, &["providers", "test", "grok"]);
        assert_eq!(code, 0, "{out}");
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn providers_test_feeds_providers_from_the_vault_only_within_ai() {
        let h = harness(&[], "sk-or-test-0123456789abcdef");
        run_args(&h, &["keys", "set", "openrouter"]);
        h.store
            .set(
                "github_token",
                &SecretString::from("ghp_0123456789abcdefghij".to_owned()),
            )
            .unwrap();
        run_args(&h, &["providers", "test", "openrouter"]);
        let seen = h.seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![(
                "openrouter".to_owned(),
                Some("sk-or-test-0123456789abcdef".to_owned())
            )]
        );
        assert!(
            h.store
                .requested()
                .iter()
                .all(|entry| entry.starts_with("ai_"))
        );
    }

    #[test]
    fn a_secret_inside_a_provider_error_is_redacted_in_the_report() {
        let h = harness(
            &[("deepseek", "rejected key sk-leaked-0123456789abcdefghij")],
            "x",
        );
        let (_, out, _) = run_args(&h, &["providers", "test", "deepseek"]);
        assert!(!out.contains("sk-leaked"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
    }

    #[test]
    fn an_unknown_provider_is_an_error() {
        let h = harness(&[], "x");
        let (code, _, err) = run_args(&h, &["providers", "test", "nope\u{1b}[31m"]);
        assert_eq!(code, 1);
        assert!(err.contains("no provider named 'nope[31m'"), "{err:?}");
    }

    #[test]
    fn a_failing_vault_is_reported_not_panicked() {
        let mut h = harness(&[], "x");
        h.services.vault =
            Box::new(|| Err(kellu_common::KelluError::config("secret-tool not found")));
        let (code, _, err) = run_args(&h, &["keys", "list"]);
        assert_eq!(code, 1);
        assert!(err.contains("secret-tool not found"));
    }
    fn feed(h: &mut Harness, input: &'static [u8]) {
        h.services.stdin = Box::new(move || Box::new(std::io::Cursor::new(input.to_vec())));
    }

    fn frame(body: &str) -> Vec<u8> {
        format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    #[test]
    fn chat_answers_through_the_configured_provider() {
        let mut h = harness(&[], "x");
        feed(&mut h, b"hello\n/exit\n");
        let (code, out, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(out.contains("<*> Kellu.") && out.contains("ok"), "{out}");
    }

    #[test]
    fn chat_still_starts_without_a_keyring_and_says_so() {
        let mut h = harness(&[], "x");
        h.services.vault = Box::new(|| Err(kellu_common::KelluError::config("no secret-tool")));
        feed(&mut h, b"/exit\n");
        let (code, _, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK);
        assert!(err.contains("keyring unavailable"), "{err}");
    }

    #[test]
    fn bare_kellu_chats_on_a_terminal_and_prints_help_otherwise() {
        let mut h = harness(&[], "x");
        feed(&mut h, b"/exit\n");
        assert!(
            run_args(&h, &[]).1.contains("Usage"),
            "not a terminal: help"
        );
        h.services.interactive = Box::new(|| true);
        let (code, out, _) = run_args(&h, &[]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("Kellu. /help"), "{out}");
    }

    #[test]
    fn lsp_serves_the_protocol_on_stdout_only_and_says_when_features_are_off() {
        let mut h = harness(&[], "x");
        let mut wire = frame(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#);
        wire.extend(frame(r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#));
        wire.extend(frame(r#"{"jsonrpc":"2.0","method":"exit"}"#));
        h.services.stdin = Box::new(move || Box::new(std::io::Cursor::new(wire.clone())));
        let (code, out, err) = run_args(&h, &["lsp"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let mut cursor = std::io::Cursor::new(out.into_bytes());
        let first = kellu_frontends::lsp::transport::read_message(&mut cursor)
            .unwrap()
            .unwrap();
        assert!(
            first["result"]["capabilities"]
                .get("hoverProvider")
                .is_none()
        );
        let second = kellu_frontends::lsp::transport::read_message(&mut cursor)
            .unwrap()
            .unwrap();
        assert_eq!(second["id"], 2);
        assert!(
            kellu_frontends::lsp::transport::read_message(&mut cursor)
                .unwrap()
                .is_none()
        );
        assert!(err.contains("hover and completion are off"), "{err}");
    }

    fn flag_of(h: &Harness) -> std::path::PathBuf {
        h.flag_dir
            .path()
            .join("state")
            .join(kellu_core::switch::FLAG_FILE)
    }

    /// A loader for a user configuration with `text` over the defaults.
    fn user_config(h: &Harness, text: &str) -> Box<dyn Fn() -> kellu_common::Result<Config>> {
        use std::os::unix::fs::PermissionsExt;
        let path = h.flag_dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        Box::new(move || config::load_config(Some(&path)))
    }

    #[test]
    fn ai_off_and_on_flip_the_flag_file_and_status_follows() {
        let h = harness(&[], "x");
        let (code, out, _) = run_args(&h, &["ai", "status"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("AI: on"), "{out}");

        let (code, out, err) = run_args(&h, &["ai", "off"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(out.contains("nothing is sent"), "{out}");
        assert!(flag_of(&h).exists());
        let (_, out, _) = run_args(&h, &["ai", "status"]);
        assert!(out.contains("AI: off"), "{out}");
        assert!(out.contains("kellu ai on"), "{out}");

        let (code, out, _) = run_args(&h, &["ai", "on"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("on again"), "{out}");
        assert!(!flag_of(&h).exists());
        assert!(run_args(&h, &["ai", "status"]).1.contains("AI: on"));
    }

    #[test]
    fn the_flag_file_and_its_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let h = harness(&[], "x");
        run_args(&h, &["ai", "off"]);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&flag_of(&h)), 0o600);
        assert_eq!(mode(flag_of(&h).parent().unwrap()), 0o700);
    }

    #[test]
    fn ai_off_twice_and_on_twice_are_harmless() {
        let h = harness(&[], "x");
        assert_eq!(run_args(&h, &["ai", "off"]).0, EXIT_OK);
        assert_eq!(run_args(&h, &["ai", "off"]).0, EXIT_OK);
        assert_eq!(run_args(&h, &["ai", "on"]).0, EXIT_OK);
        let (code, out, _) = run_args(&h, &["ai", "on"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("already on"), "{out}");
    }

    #[test]
    fn ai_off_refuses_to_follow_a_symlink_in_place_of_the_flag() {
        let h = harness(&[], "x");
        let flag = flag_of(&h);
        std::fs::create_dir_all(flag.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(h.flag_dir.path().join("elsewhere"), &flag).unwrap();
        let (code, _, err) = run_args(&h, &["ai", "off"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("symlink"), "{err}");
        assert!(
            !h.flag_dir.path().join("elsewhere").exists(),
            "nothing was created through the link"
        );
    }

    #[test]
    fn ai_off_and_on_work_with_a_broken_configuration() {
        let mut h = harness(&[], "x");
        h.services.load = Box::new(|| Err(kellu_common::KelluError::config("broken")));
        assert_eq!(run_args(&h, &["ai", "off"]).0, EXIT_OK);
        assert!(flag_of(&h).exists());
        assert_eq!(run_args(&h, &["ai", "on"]).0, EXIT_OK);
        assert_eq!(run_args(&h, &["ai", "status"]).0, EXIT_ERROR);
    }

    #[test]
    fn status_lists_what_the_configuration_switches_off_and_on_reminds_you_of_it() {
        let mut h = harness(&[], "x");
        h.services.load = user_config(
            &h,
            "[ai]\nenabled = false\ndisabled_languages = [\"markdown\"]\n\
             disabled_globs = [\"notes/**\"]\n",
        );
        let (_, out, _) = run_args(&h, &["ai", "status"]);
        assert!(out.contains("AI: off"), "{out}");
        assert!(out.contains("[ai] enabled = false"), "{out}");
        assert!(out.contains("off for languages: markdown"), "{out}");
        assert!(out.contains("off for files: notes/**"), "{out}");
        let (code, out, _) = run_args(&h, &["ai", "on"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("still keeps it off"), "{out}");
    }

    #[test]
    fn lsp_does_not_offer_features_when_the_configuration_switches_the_ai_off() {
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let capabilities = |config: &str| {
            let mut h = harness(&[], "x");
            h.services.load = user_config(&h, config);
            let mut wire = frame(init);
            wire.extend(frame(r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#));
            wire.extend(frame(r#"{"jsonrpc":"2.0","method":"exit"}"#));
            h.services.stdin = Box::new(move || Box::new(std::io::Cursor::new(wire.clone())));
            let (code, out, err) = run_args(&h, &["lsp"]);
            assert_eq!(code, EXIT_OK, "{err}");
            let first = kellu_frontends::lsp::transport::read_message(&mut std::io::Cursor::new(
                out.into_bytes(),
            ))
            .unwrap()
            .unwrap();
            (first["result"]["capabilities"].clone(), err)
        };
        let (on, _) = capabilities("[lsp]\nhover = true\ncompletion = true\n");
        assert!(on.get("hoverProvider").is_some() && on.get("completionProvider").is_some());
        let (off, err) =
            capabilities("[lsp]\nhover = true\ncompletion = true\n[ai]\nenabled = false\n");
        assert!(off.get("hoverProvider").is_none() && off.get("completionProvider").is_none());
        assert!(err.contains("the AI is off"), "{err}");
    }

    #[test]
    fn lsp_with_broken_framing_exits_with_an_error_and_a_clean_stdout() {
        let mut h = harness(&[], "x");
        feed(&mut h, b"this is not LSP\r\n\r\n");
        let (code, out, _) = run_args(&h, &["lsp"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(out.is_empty(), "{out:?}");
    }

    /// A fixed listing; the provider `deepseek` fails with a message that leaks a key.
    fn fake_catalog(
        config: &ProviderConfig,
        _lookup: &KeyLookup,
    ) -> Result<kellu_providers::catalog::Catalog, kellu_common::ProviderError> {
        use kellu_providers::catalog::{Catalog, ListedPrice, ModelInfo, ModelKind};
        if config.name == "deepseek" {
            return Err(kellu_common::ProviderError::new(
                &config.name,
                "HTTP 401: bad key sk-abcdefghijklmnopqrstuvwxyz0123456789",
            ));
        }
        let model = |id: &str, kind: ModelKind| ModelInfo {
            id: id.to_owned(),
            display_name: None,
            context_tokens: Some(1_000_000),
            max_output_tokens: Some(65_536),
            kind,
            price: None,
            expires: None,
        };
        let mut priced = model("cheap-one", ModelKind::Text);
        priced.price = Some(ListedPrice {
            input_per_mtok: 0.5,
            output_per_mtok: 2.0,
        });
        let mut small = model("tiny-one", ModelKind::Text);
        small.max_output_tokens = Some(256);
        let mut gratis = model("gratis-one", ModelKind::Text);
        gratis.price = Some(ListedPrice {
            input_per_mtok: 0.0,
            output_per_mtok: 0.0,
        });
        let mut retiring = model("old-one", ModelKind::Text);
        retiring.expires = Some("2027-03-01".to_owned());
        Ok(Catalog {
            models: vec![
                priced,
                model(&config.model, ModelKind::Text),
                retiring,
                model("embed-one", ModelKind::Embedding),
                small,
                gratis,
                model("mystery", ModelKind::Unknown),
            ],
            dropped: 2,
            truncated: false,
        })
    }

    #[test]
    fn models_lists_every_provider_and_marks_the_configured_one() {
        let h = harness(&[], "x");
        let (code, out, err) = run_args(&h, &["models", "groq"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(out.contains("groq: 7 model(s) the key can use"), "{out}");
        assert!(
            out.contains("* llama-3.1-8b-instant"),
            "the configured model is marked: {out}"
        );
        assert!(out.contains("0.50/2.00 USD per million tokens"), "{out}");
        assert!(out.contains("retires 2027-03-01"), "{out}");
        assert!(
            !out.contains("embed-one"),
            "non-chat models are hidden by default: {out}"
        );
        assert!(
            out.contains("2 entry(ies) with an unsafe id were left out"),
            "{out}"
        );
        let (_, all, _) = run_args(&h, &["models", "groq", "--all"]);
        assert!(
            all.contains("embed-one") && all.contains("[embedding]"),
            "{all}"
        );
        let (_, filtered, _) = run_args(&h, &["models", "groq", "--filter", "CHEAP"]);
        assert!(
            filtered.contains("cheap-one") && !filtered.contains("old-one"),
            "{filtered}"
        );
        let (_, none, _) = run_args(&h, &["models", "groq", "--filter", "zzz"]);
        assert!(none.contains("nothing matches"), "{none}");
    }

    #[test]
    fn models_can_be_chosen_by_type_and_by_listed_cost_and_flag_limits_that_are_too_small() {
        let h = harness(&[], "x");
        let (_, text, _) = run_args(&h, &["models", "groq"]);
        assert!(
            text.contains("tiny-one") && text.contains("! answers capped below the 1024 tokens"),
            "{text}"
        );
        assert!(
            !text.contains("cheap-one  ")
                || !text.contains("cheap-one")
                || !text.contains("! context"),
            "a big model is not flagged: {text}"
        );
        assert!(
            text.contains("mystery") && text.contains("[kind unknown]"),
            "{text}"
        );
        let (_, embeddings, _) = run_args(&h, &["models", "groq", "--type", "EMBEDDING"]);
        assert!(
            embeddings.contains("embed-one") && !embeddings.contains("cheap-one"),
            "{embeddings}"
        );
        let (_, free, _) = run_args(&h, &["models", "groq", "--free"]);
        assert!(
            free.contains("gratis-one") && !free.contains("cheap-one") && !free.contains("mystery"),
            "an unpriced model is not claimed free: {free}"
        );
        let (_, every, _) = run_args(&h, &["models", "groq", "--type", "all"]);
        assert!(
            every.contains("embed-one") && every.contains("cheap-one"),
            "{every}"
        );
        let (code, _, err) = run_args(&h, &["models", "groq", "--type", "chat"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("unknown type 'chat'"), "{err}");
    }

    #[test]
    fn models_without_a_name_asks_all_and_a_failure_does_not_leak_the_key() {
        let h = harness(&[], "x");
        let (code, out, _) = run_args(&h, &["models"]);
        assert_eq!(code, EXIT_ERROR, "one provider failed");
        assert!(out.contains("deepseek: [FAIL]"), "{out}");
        assert!(
            !out.contains("abcdefghijklmnopqrstuvwxyz"),
            "the key must not appear: {out}"
        );
        assert!(
            out.contains("groq: 7 model(s)"),
            "the others are still shown: {out}"
        );
    }

    #[test]
    fn models_for_an_unknown_provider_is_refused_without_asking_anyone() {
        let h = harness(&[], "x");
        let (code, _, err) = run_args(&h, &["models", "nope\u{1b}[31m"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("no provider named 'nope"), "{err}");
        assert!(!err.contains('\u{1b}'), "{err:?}");
    }

    #[test]
    fn models_says_when_the_configured_model_is_not_listed() {
        let mut h = harness(&[], "x");
        h.services.list_models = Box::new(|_, _| Ok(kellu_providers::catalog::Catalog::default()));
        let (code, out, _) = run_args(&h, &["models", "groq"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("is not in this listing"), "{out}");
    }

    // ------------------------------------------------------------ kellu usage

    fn state_of(h: &Harness) -> std::path::PathBuf {
        h.flag_dir.path().join("state")
    }

    fn seed(h: &Harness, entries: &[kellu_core::ledger::Entry]) {
        let ledger = kellu_core::ledger::Ledger::open(&state_of(h), Arc::new(|| NOW)).unwrap();
        for entry in entries {
            ledger.record(entry).unwrap();
        }
    }

    fn priced_entry(ts: i64, provider: &str, cost: Option<u64>) -> kellu_core::ledger::Entry {
        kellu_core::ledger::Entry {
            ts,
            provider: provider.to_owned(),
            model: "m".to_owned(),
            task: "code".to_owned(),
            prompt: Some(1000),
            completion: Some(100),
            latency_ms: 80,
            outcome: kellu_core::ledger::Outcome::Answered,
            cost_micro: cost,
            unit: cost.map(|_| "USD".to_owned()),
        }
    }

    #[test]
    fn usage_with_no_record_says_so_and_creates_nothing() {
        let h = harness(&[], "x");
        let (code, out, err) = run_args(&h, &["usage"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            out.contains("no model requests in the last 30 day(s)"),
            "{out}"
        );
        assert!(!state_of(&h).exists(), "reading must not create the record");
    }

    #[test]
    fn usage_shows_days_models_and_costs_in_the_services_unit() {
        let h = harness(&[], "x");
        seed(
            &h,
            &[
                priced_entry(NOW - 100, "a", Some(1_500_000)),
                priced_entry(NOW - 50, "b", None),
                priced_entry(NOW - 40 * 86_400, "a", Some(9_000_000)),
            ],
        );
        let (code, out, err) = run_args(&h, &["usage"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            out.contains("2 request(s), 2000 prompt + 200 answer"),
            "{out}"
        );
        assert!(out.contains("2023-11-14"), "{out}");
        assert!(out.contains("a/m"), "{out}");
        assert!(out.contains("cost 1.50 USD"), "{out}");
        assert!(out.contains("without a price"), "{out}");
        assert!(
            !out.contains("9.00"),
            "the old entry is outside 30 days: {out}"
        );
        let (_, wide, _) = run_args(&h, &["usage", "--days", "90"]);
        assert!(wide.contains("10.50 USD"), "{wide}");
    }

    #[test]
    fn usage_rejects_a_silly_window() {
        let h = harness(&[], "x");
        for days in ["0", "-1", "99999", "many"] {
            let (code, _, _) = run_args(&h, &["usage", "--days", days]);
            assert_eq!(code, 2, "--days {days}");
        }
    }

    #[test]
    fn a_chat_leaves_a_record_without_any_text() {
        let mut h = harness(&[], "x");
        feed(&mut h, b"my private question\n/exit\n");
        let (code, _, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let file = state_of(&h).join(kellu_core::ledger::LEDGER_FILENAME);
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("\tok\t"), "{text}");
        assert!(
            !text.contains("private") && !text.contains("question"),
            "{text}"
        );
        let (_, out, _) = run_args(&h, &["usage", "--days", "3650"]);
        assert!(out.contains("1 request(s)"), "{out}");
        assert!(
            out.contains("without a token count"),
            "the fake reports no usage: {out}"
        );
    }

    #[test]
    fn with_the_ledger_off_nothing_is_recorded_and_usage_says_so() {
        let mut h = harness(&[], "x");
        h.services.load = user_config(&h, "[usage]\nledger = false\n");
        feed(&mut h, b"hello\n/exit\n");
        let (code, _, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            !state_of(&h)
                .join(kellu_core::ledger::LEDGER_FILENAME)
                .exists()
        );
        let (code, out, _) = run_args(&h, &["usage"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("ledger = false"), "{out}");
    }

    #[test]
    fn a_symlinked_record_stops_usage_and_never_the_chat() {
        let mut h = harness(&[], "x");
        let state = state_of(&h);
        std::fs::create_dir_all(&state).unwrap();
        let victim = h.flag_dir.path().join("victim");
        std::fs::write(&victim, "untouched\n").unwrap();
        std::os::unix::fs::symlink(&victim, state.join(kellu_core::ledger::LEDGER_FILENAME))
            .unwrap();
        let (code, _, err) = run_args(&h, &["usage"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("symlink"), "{err}");
        feed(&mut h, b"hello\n/exit\n");
        let (code, out, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(out.contains("ok"), "the answer still arrives: {out}");
        assert!(err.contains("usage record is not being kept"), "{err}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched\n");
    }

    #[test]
    fn a_priced_provider_whose_service_reports_no_counts_is_recorded_as_unknown() {
        let mut h = harness(&[], "x");
        h.services.load = user_config(
            &h,
            "[providers.gemma_direct]\nprice_unit = \"credits\"\nprice_input_per_mtok = 1\nprice_output_per_mtok = 2\n",
        );
        feed(&mut h, b"hello\n/exit\n");
        let (code, _, err) = run_args(&h, &["chat"]);
        assert_eq!(code, EXIT_OK, "{err}");
        // The fake reports no token counts, so there is nothing to price: unknown, never zero.
        let text = std::fs::read_to_string(state_of(&h).join(kellu_core::ledger::LEDGER_FILENAME))
            .unwrap();
        assert!(text.trim_end().ends_with("\t-\t-"), "{text}");
    }

    // ---------------------------------------------------------------- kellu route ----

    fn prefs_file(h: &Harness) -> std::path::PathBuf {
        h.flag_dir.path().join("preferences.toml")
    }

    fn route_harness() -> Harness {
        let mut h = harness(&[], "x");
        h.services.load = user_config(&h, "");
        h
    }

    #[test]
    fn route_use_saves_a_private_file_and_show_says_where_the_order_comes_from() {
        use std::os::unix::fs::MetadataExt;
        let h = route_harness();
        let (code, out, err) = run_args(
            &h,
            &[
                "route",
                "use",
                "code",
                "google/gemini-3.5-flash-lite",
                "groq",
            ],
        );
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            out.contains("1. google/gemini-3.5-flash-lite") && out.contains("2. groq"),
            "{out}"
        );
        let mode = std::fs::metadata(prefs_file(&h)).unwrap().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        let (code, out, _) = run_args(&h, &["route", "show"]);
        assert_eq!(code, EXIT_OK);
        let code_block = out.split("explain").next().unwrap();
        assert!(code_block.contains("your choice"), "{out}");
        assert!(
            out.contains("general  (configuration or defaults)"),
            "other routes are untouched: {out}"
        );
        assert!(out.contains("price unknown"), "unknown is not free: {out}");
    }

    #[test]
    fn route_use_refuses_what_it_cannot_validate_and_writes_nothing() {
        let h = route_harness();
        for args in [
            &["route", "use", "code", "nobody/x"][..],
            &["route", "use", "code", "google/a b"],
            &["route", "use", "code", "google/../x"],
            &["route", "use", "nope", "groq"],
            &["route", "use", "code", "groq", "groq"],
        ] {
            let (code, out, err) = run_args(&h, args);
            assert_eq!(code, EXIT_ERROR, "{args:?}: {out}");
            assert!(err.contains("error:"), "{args:?}: {err}");
        }
        assert!(!prefs_file(&h).exists(), "a refused change leaves no file");
    }

    #[test]
    fn free_first_uses_what_the_person_declared_and_never_guesses() {
        let h = route_harness();
        let (code, _, err) = run_args(&h, &["route", "profile", "groq", "--free"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let (code, out, err) = run_args(
            &h,
            &["route", "use", "code", "google/x", "groq", "--free-first"],
        );
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            out.contains("1. groq") && out.contains("2. google/x"),
            "the declared free one goes first: {out}"
        );
        let (_, shown, _) = run_args(&h, &["route", "show"]);
        assert!(shown.contains("free ones first"), "{shown}");
        assert!(shown.contains("[free,"), "{shown}");
    }

    #[test]
    fn profiles_validate_their_input_and_can_disable_without_emptying_a_route() {
        let h = route_harness();
        let (code, _, err) = run_args(&h, &["route", "profile", "groq"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("nothing to change"), "{err}");
        for args in [
            &["route", "profile", "groq", "--max-out", "0"][..],
            &["route", "profile", "nobody", "--free"],
            &["route", "profile", "groq", "--max-out", "99999999999"],
        ] {
            let (code, _, _) = run_args(&h, args);
            assert_ne!(code, EXIT_OK, "{args:?}");
        }
        assert!(!prefs_file(&h).exists());
        let (code, _, _) = run_args(&h, &["route", "profile", "groq", "--free", "--paid"]);
        assert_ne!(code, EXIT_OK, "contradictory flags are refused");

        let (code, _, err) = run_args(&h, &["route", "profile", "groq", "--disable"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let (_, shown, _) = run_args(&h, &["route", "show"]);
        assert!(shown.contains("disabled: groq"), "{shown}");
        assert!(
            !shown.contains("groq  "),
            "a disabled entry is not in any chain: {shown}"
        );
        // Disabling the only entry of a route is refused and the file keeps its last good state.
        let (code, _, _) = run_args(&h, &["route", "use", "code", "google/x"]);
        assert_eq!(code, EXIT_OK);
        let before = std::fs::read(prefs_file(&h)).unwrap();
        let (code, _, err) = run_args(&h, &["route", "profile", "google/x", "--disable"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(
            err.contains("every provider of this route is disabled"),
            "{err}"
        );
        assert_eq!(std::fs::read(prefs_file(&h)).unwrap(), before);
    }

    #[test]
    fn reset_goes_back_to_the_defaults_and_says_when_there_was_nothing() {
        let h = route_harness();
        let (_, out, _) = run_args(&h, &["route", "reset"]);
        assert!(out.contains("nothing to reset"), "{out}");
        run_args(&h, &["route", "use", "code", "groq"]);
        run_args(&h, &["route", "use", "explain", "groq"]);
        let (code, out, _) = run_args(&h, &["route", "reset", "code"]);
        assert_eq!(code, EXIT_OK);
        assert!(out.contains("removed"), "{out}");
        let (_, shown, _) = run_args(&h, &["route", "show"]);
        assert!(
            shown.contains("code  (configuration or defaults)"),
            "{shown}"
        );
        assert!(shown.contains("explain  (your choice)"), "{shown}");
        let (code, _, _) = run_args(&h, &["route", "reset", "nope"]);
        assert_eq!(code, EXIT_ERROR);
        let (_, out, _) = run_args(&h, &["route", "reset"]);
        assert!(out.contains("removed"), "{out}");
    }

    #[test]
    fn model_entries_are_not_listed_twice_but_can_be_asked_for_by_name() {
        let h = route_harness();
        run_args(&h, &["route", "use", "code", "groq/other-model", "google"]);
        let (_, all, _) = run_args(&h, &["models"]);
        assert!(!all.contains("groq/other-model: "), "{all}");
        let (_, one, _) = run_args(&h, &["models", "groq/other-model"]);
        assert!(one.contains("groq/other-model: 7 model(s)"), "{one}");
        let (_, tested, _) = run_args(&h, &["providers", "test"]);
        assert!(!tested.contains("groq/other-model"), "{tested}");
        let (_, named, _) = run_args(&h, &["providers", "test", "groq/other-model"]);
        assert!(named.contains("groq/other-model"), "{named}");
    }

    #[test]
    fn a_probe_with_a_real_question_shows_the_answer_and_honours_the_timeout() {
        let h = route_harness();
        let (code, out, err) = run_args(
            &h,
            &[
                "providers",
                "test",
                "groq",
                "--prompt",
                "Explain borrowing",
                "--max-out",
                "512",
                "--timeout",
                "7",
            ],
        );
        assert_eq!(code, EXIT_OK, "{err}");
        assert!(
            err.contains("up to 7s"),
            "the timeout given is the one used: {err}"
        );
        assert!(
            out.contains("stopped: ?; tokens in/out: ?/?") && out.contains("answer: ok"),
            "{out}"
        );
        let (_, plain, _) = run_args(&h, &["providers", "test", "groq"]);
        assert!(
            !plain.contains("answer:"),
            "the default probe prints no answer: {plain}"
        );
    }

    #[test]
    fn a_probe_question_needs_a_name_text_and_a_sane_size() {
        let h = route_harness();
        let (code, _, err) = run_args(&h, &["providers", "test", "--prompt", "hi"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("needs a provider name"), "{err}");
        let (code, _, err) = run_args(&h, &["providers", "test", "groq", "--prompt", "  "]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("--prompt must have text"), "{err}");
        let long = "x".repeat(4001);
        let (code, _, _) = run_args(&h, &["providers", "test", "groq", "--prompt", &long]);
        assert_eq!(code, EXIT_ERROR);
        for flag in [
            ["--timeout", "0"],
            ["--timeout", "301"],
            ["--max-out", "0"],
            ["--max-out", "9000"],
        ] {
            let (code, _, _) = run_args(&h, &["providers", "test", "groq", flag[0], flag[1]]);
            assert_ne!(code, EXIT_OK, "{flag:?}");
        }
    }

    #[test]
    fn a_profile_timeout_is_shown_in_route_show() {
        let h = route_harness();
        run_args(&h, &["route", "use", "explain", "google/x", "groq"]);
        let (code, _, err) = run_args(&h, &["route", "profile", "google/x", "--timeout", "120"]);
        assert_eq!(code, EXIT_OK, "{err}");
        let (_, shown, _) = run_args(&h, &["route", "show"]);
        assert!(
            shown.contains("google/x") && shown.contains("waits 120s"),
            "{shown}"
        );
        let (code, _, _) = run_args(&h, &["route", "profile", "google/x", "--timeout", "0"]);
        assert_ne!(code, EXIT_OK);
    }

    #[test]
    fn a_symlinked_or_loose_preferences_file_is_refused_and_its_target_left_alone() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let h = route_harness();
        let outside = h.flag_dir.path().join("outside.toml");
        std::fs::write(&outside, "keep").unwrap();
        symlink(&outside, prefs_file(&h)).unwrap();
        let (code, _, err) = run_args(&h, &["route", "use", "code", "groq"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        std::fs::remove_file(prefs_file(&h)).unwrap();
        std::fs::write(prefs_file(&h), "").unwrap();
        std::fs::set_permissions(prefs_file(&h), std::fs::Permissions::from_mode(0o666)).unwrap();
        let (code, _, err) = run_args(&h, &["route", "use", "code", "groq"]);
        assert_eq!(code, EXIT_ERROR);
        assert!(err.contains("writable by group or others"), "{err}");
    }
}
