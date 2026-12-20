//! `kellu route`: which models serve each task, and what the person knows about them.
//!
//! The choices go to `preferences.toml` next to `config.toml`, a file Kellu writes (private,
//! replaced whole, never half written) so the hand-written configuration is never rewritten. A
//! change is validated as the full configuration it would produce before anything is written, so
//! a mistake is an error on screen and not a broken file. Nothing here talks to a service.

use std::io::Write;

use kellu_common::paths;
use kellu_common::text::strip_control_chars;
use kellu_core::config::{
    Config, MAX_CONFIG_BYTES, check_preferences, preferences_path, read_preferences,
};
use kellu_core::prefs::{self, ProfileEdit, Table};

use crate::cli::{EXIT_ERROR, EXIT_OK, Services, say};

fn tokens(count: u32) -> String {
    if count >= 1000 {
        format!("{}k", count / 1000)
    } else {
        count.to_string()
    }
}

fn describe(config: &Config, name: &str) -> String {
    let model = config
        .providers()
        .get(name)
        .map_or("?", |provider| provider.model.as_str());
    let cost = if config.is_free(name) {
        "free".to_owned()
    } else if config.price(name).is_some() {
        "paid".to_owned()
    } else {
        "price unknown".to_owned()
    };
    let cap = config
        .profile(name)
        .and_then(|profile| profile.max_output_tokens)
        .map_or_else(
            || "answer limit unknown".to_owned(),
            |cap| format!("answers up to {}", tokens(cap)),
        );
    let wait = config
        .providers()
        .get(name)
        .map_or(String::new(), |provider| {
            format!(", waits {:.0}s", provider.timeout_s)
        });
    format!("{name:<34} {model}  [{cost}, {cap}{wait}]")
}

fn load_config(services: &Services, err: &mut dyn Write) -> Option<Config> {
    match (services.load)() {
        Ok(config) => Some(config),
        Err(error) => {
            say(err, &format!("error: {error}"));
            None
        }
    }
}

/// `kellu route show`.
pub fn show(services: &Services, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let Some(config) = load_config(services, err) else {
        return EXIT_ERROR;
    };
    let mine = (services.config_file)()
        .ok()
        .and_then(|path| read_preferences(&preferences_path(&path)).ok())
        .and_then(|table| table.get("routing").and_then(|v| v.as_table().cloned()))
        .unwrap_or_default();
    for (name, route) in config.routing() {
        let origin = if mine.contains_key(name) {
            "your choice"
        } else {
            "configuration or defaults"
        };
        let order = if route.free_first() {
            ", free ones first"
        } else {
            ""
        };
        say(
            out,
            &format!("{}  ({origin}{order})", strip_control_chars(name)),
        );
        for (index, entry) in route.chain().enumerate() {
            say(
                out,
                &format!(
                    "  {}. {}",
                    index + 1,
                    strip_control_chars(&describe(&config, entry))
                ),
            );
        }
    }
    let disabled = config.disabled();
    if !disabled.is_empty() {
        say(out, &format!("disabled: {}", disabled.join(", ")));
    }
    say(
        out,
        "Free and answer limits are what you declared (`kellu route profile`) or what a price of zero says: Kellu does not guess them. See the options of a service with `kellu models`.",
    );
    EXIT_OK
}

/// Validate `change` applied to the preferences, then replace the file. Returns the resulting
/// configuration so the caller can show the outcome.
fn edit(
    services: &Services,
    err: &mut dyn Write,
    change: impl FnOnce(&Config, &mut Table) -> Result<(), String>,
) -> Option<Config> {
    let current = load_config(services, err)?;
    let result = (|| -> kellu_common::Result<Result<Config, String>> {
        let path = (services.config_file)()?;
        let file = preferences_path(&path);
        let mut table = read_preferences(&file)?;
        if let Err(message) = change(&current, &mut table) {
            return Ok(Err(message));
        }
        let proposed = check_preferences(&path, &table)?;
        let text = table.to_string();
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Ok(Err("the preferences file would be too large".to_owned()));
        }
        paths::replace_private_file(&file, text.as_bytes())?;
        Ok(Ok(proposed))
    })();
    match result {
        Ok(Ok(config)) => Some(config),
        Ok(Err(message)) => {
            say(err, &format!("error: {message}"));
            None
        }
        Err(error) => {
            say(err, &format!("error: {error}"));
            None
        }
    }
}

fn known_route(config: &Config, route: &str) -> Result<(), String> {
    if config.routing().contains_key(route) {
        Ok(())
    } else {
        let names: Vec<&str> = config.routing().keys().map(String::as_str).collect();
        Err(format!(
            "no route named '{}' (routes: {})",
            strip_control_chars(route),
            names.join(", ")
        ))
    }
}

/// `kellu route use ROUTE ENTRY... [--free-first]`.
pub fn use_models(
    services: &Services,
    route: &str,
    entries: &[String],
    free_first: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let Some(config) = edit(services, err, |current, table| {
        known_route(current, route)?;
        prefs::set_route(table, route, entries, free_first);
        Ok(())
    }) else {
        return EXIT_ERROR;
    };
    say(out, &format!("{route}: saved. Now tried in this order:"));
    if let Some(chosen) = config.routing().get(route) {
        for (index, entry) in chosen.chain().enumerate() {
            say(
                out,
                &format!(
                    "  {}. {}",
                    index + 1,
                    strip_control_chars(&describe(&config, entry))
                ),
            );
        }
    }
    say(
        out,
        "Check a model answers with `kellu providers test NAME`; an id nobody lists answers 404 there, not here.",
    );
    EXIT_OK
}

/// `kellu route reset [ROUTE]`.
pub fn reset(
    services: &Services,
    route: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut removed = false;
    let done = edit(services, err, |current, table| {
        if let Some(name) = route {
            known_route(current, name)?;
        }
        removed = prefs::reset_routes(table, route);
        Ok(())
    });
    if done.is_none() {
        return EXIT_ERROR;
    }
    say(
        out,
        if removed {
            "Your choice was removed: the configuration file and the defaults apply again."
        } else {
            "You had made no choice there: nothing to reset."
        },
    );
    EXIT_OK
}

/// `kellu route profile ENTRY ...`.
pub fn profile(
    services: &Services,
    entry: &str,
    edit_to_make: ProfileEdit,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if edit_to_make == ProfileEdit::default() {
        say(
            err,
            "error: nothing to change: use --free, --paid, --max-out TOKENS, --disable or --enable",
        );
        return EXIT_ERROR;
    }
    if edit(services, err, |_, table| {
        prefs::set_profile(table, entry, edit_to_make);
        Ok(())
    })
    .is_none()
    {
        return EXIT_ERROR;
    }
    say(
        out,
        &format!(
            "{}: saved. See the effect with `kellu route show`.",
            strip_control_chars(entry)
        ),
    );
    EXIT_OK
}

#[cfg(test)]
mod tests {
    use super::tokens;

    #[test]
    fn limits_print_short() {
        assert_eq!(tokens(512), "512");
        assert_eq!(tokens(8192), "8k");
    }
}
