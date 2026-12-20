//! Edits to the preferences table (`preferences.toml`): which models serve which task, and what
//! the person says about each model. Pure functions over a table; reading, validating and writing
//! the file is the caller's job, and a table is only written after
//! [`crate::config::check_preferences`] accepted it.

pub use toml::Table;
use toml::Value;

/// What `kellu models profile` changes about one entry. `None` leaves a setting alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProfileEdit {
    /// Declared free (`Some(true)`) or paid (`Some(false)`).
    pub free: Option<bool>,
    /// The largest answer the entry gives.
    pub max_output_tokens: Option<u32>,
    /// Seconds to wait for the entry.
    pub timeout_s: Option<u32>,
    /// Taken out of (`false`) or back into (`true`) every route.
    pub enabled: Option<bool>,
}

/// The table under `key`, made if missing (or replaced if something else was there).
fn section<'a>(preferences: &'a mut Table, key: &str) -> Option<&'a mut Table> {
    let slot = preferences
        .entry(key.to_owned())
        .or_insert_with(|| Value::Table(Table::new()));
    if !slot.is_table() {
        *slot = Value::Table(Table::new());
    }
    slot.as_table_mut()
}

/// Set the chain of `route`: the first entry is the primary one, the rest are the backups.
/// Entries are provider names or `provider/model`; validation happens when the result is checked.
pub fn set_route(preferences: &mut Table, route: &str, entries: &[String], free_first: bool) {
    let Some((primary, backup)) = entries.split_first() else {
        return;
    };
    let mut table = Table::new();
    table.insert("primary".to_owned(), Value::String(primary.clone()));
    table.insert(
        "backup".to_owned(),
        Value::Array(backup.iter().cloned().map(Value::String).collect()),
    );
    table.insert("free_first".to_owned(), Value::Boolean(free_first));
    if let Some(routing) = section(preferences, "routing") {
        routing.insert(route.to_owned(), Value::Table(table));
    }
}

/// Forget the preference for `route`, or for every route when `route` is `None`. Returns whether
/// anything was removed.
pub fn reset_routes(preferences: &mut Table, route: Option<&str>) -> bool {
    let Some(Value::Table(routing)) = preferences.get_mut("routing") else {
        return false;
    };
    let removed = match route {
        Some(name) => routing.remove(name).is_some(),
        None => {
            let any = !routing.is_empty();
            routing.clear();
            any
        }
    };
    if routing.is_empty() {
        preferences.remove("routing");
    }
    removed
}

/// Change what is declared about `entry`.
pub fn set_profile(preferences: &mut Table, entry: &str, edit: ProfileEdit) {
    let Some(models) = section(preferences, "models") else {
        return;
    };
    let Some(profile) = section(models, entry) else {
        return;
    };
    if let Some(free) = edit.free {
        profile.insert("free".to_owned(), Value::Boolean(free));
    }
    if let Some(tokens) = edit.max_output_tokens {
        profile.insert(
            "max_output_tokens".to_owned(),
            Value::Integer(i64::from(tokens)),
        );
    }
    if let Some(seconds) = edit.timeout_s {
        profile.insert("timeout_s".to_owned(), Value::Integer(i64::from(seconds)));
    }
    if let Some(enabled) = edit.enabled {
        profile.insert("enabled".to_owned(), Value::Boolean(enabled));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_route_is_written_whole_so_an_older_backup_cannot_survive_the_merge() {
        let mut prefs = Table::new();
        set_route(&mut prefs, "code", &entries(&["google/a"]), false);
        let text = prefs.to_string();
        assert!(text.contains("primary = \"google/a\""), "{text}");
        assert!(text.contains("backup = []"), "{text}");
        assert!(text.contains("free_first = false"), "{text}");
        set_route(&mut prefs, "code", &entries(&["groq", "google/b"]), true);
        let text = prefs.to_string();
        assert!(text.contains("backup = [\"google/b\"]"), "{text}");
        assert!(!text.contains("google/a"), "{text}");
    }

    #[test]
    fn an_empty_chain_writes_nothing() {
        let mut prefs = Table::new();
        set_route(&mut prefs, "code", &[], false);
        assert!(prefs.is_empty());
    }

    #[test]
    fn reset_removes_one_route_or_all_and_says_whether_it_did() {
        let mut prefs = Table::new();
        set_route(&mut prefs, "code", &entries(&["a"]), false);
        set_route(&mut prefs, "explain", &entries(&["b"]), false);
        assert!(reset_routes(&mut prefs, Some("code")));
        assert!(!reset_routes(&mut prefs, Some("code")), "already gone");
        assert!(reset_routes(&mut prefs, None));
        assert!(prefs.is_empty(), "no empty section is left behind");
        assert!(!reset_routes(&mut prefs, None));
    }

    #[test]
    fn a_profile_changes_only_what_it_is_told_to() {
        let mut prefs = Table::new();
        set_profile(
            &mut prefs,
            "google/x",
            ProfileEdit {
                free: Some(true),
                max_output_tokens: Some(8192),
                timeout_s: Some(90),
                enabled: None,
            },
        );
        set_profile(
            &mut prefs,
            "google/x",
            ProfileEdit {
                enabled: Some(false),
                ..ProfileEdit::default()
            },
        );
        let text = prefs.to_string();
        assert!(
            text.contains("free = true")
                && text.contains("max_output_tokens = 8192")
                && text.contains("timeout_s = 90")
                && text.contains("enabled = false"),
            "{text}"
        );
    }
}
