//! The usage ledger: a local, private record of every model request, and the report `kellu usage`
//! prints from it.
//!
//! A line holds names and numbers only: provider, model and task (all from the configuration), the
//! token counts the service reported, latency, the outcome and the cost computed from the price the
//! person wrote in the configuration. It never holds a prompt, an answer, a path or a key.
//!
//! The file is the same kind of file as the log: 0600 in a 0700 directory, no symlinks, rotated by
//! size. Writing is best effort (a full disk must not stop the editor); reading skips lines it does
//! not understand and says how many.
//!
//! The format is tab-separated and versioned (`v1`) so that it needs no dependency and a later
//! version can be told apart from a damaged line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use kellu_common::utc::UtcStamp;
use kellu_common::{Result, paths};

use crate::log::RotatingFile;

/// File name of the ledger inside the state directory.
pub const LEDGER_FILENAME: &str = "usage.tsv";
/// The file rotates at this size; the older files are kept as `usage.tsv.1` ... `.5`.
const MAX_BYTES: u64 = 1024 * 1024;
const BACKUPS: u32 = 5;
/// The most that is read from one ledger file.
const READ_CAP: u64 = 4 * 1024 * 1024;
const FIELD_MAX: usize = 64;
const VERSION: &str = "v1";
const FIELDS: usize = 11;

/// How a request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A model answered.
    Answered,
    /// The cache answered and no model was called; `prompt` holds the estimated tokens not sent.
    Cached,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "ok",
            Self::Cached => "cache",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "ok" => Some(Self::Answered),
            "cache" => Some(Self::Cached),
            _ => None,
        }
    }
}

/// One line of the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Seconds since the Unix epoch.
    pub ts: i64,
    /// Provider name from the configuration.
    pub provider: String,
    /// The model configured for it.
    pub model: String,
    /// The task kind of the route.
    pub task: String,
    /// Prompt tokens as the service reported them (or the estimate not sent, for a cache hit).
    pub prompt: Option<u64>,
    /// Answer tokens as the service reported them.
    pub completion: Option<u64>,
    /// Time the request took, in milliseconds.
    pub latency_ms: u64,
    /// How it ended.
    pub outcome: Outcome,
    /// Cost in millionths of `unit`; `None` when no price is configured (unknown, not free).
    pub cost_micro: Option<u64>,
    /// The unit of the cost, in the service's own words.
    pub unit: Option<String>,
}

/// A field that cannot break the line: no control characters, no spaces, bounded, never empty.
fn clean(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .take(FIELD_MAX)
        .map(|c| {
            if c.is_control() || c.is_whitespace() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        "-".to_owned()
    } else {
        cleaned
    }
}

fn number(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |n| n.to_string())
}

fn parse_number(text: &str) -> Option<Option<u64>> {
    if text == "-" {
        Some(None)
    } else {
        text.parse().ok().map(Some)
    }
}

impl Entry {
    /// The line as written, with its newline.
    #[must_use]
    pub fn to_line(&self) -> String {
        format!(
            "{VERSION}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            self.ts,
            clean(&self.provider),
            clean(&self.model),
            clean(&self.task),
            number(self.prompt),
            number(self.completion),
            self.latency_ms,
            self.outcome.as_str(),
            number(self.cost_micro),
            self.unit.as_deref().map_or_else(|| "-".to_owned(), clean),
        )
    }

    /// Parse a line; `None` for anything that is not exactly a `v1` line.
    #[must_use]
    pub fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.trim_end_matches(['\n', '\r']).split('\t').collect();
        if fields.len() != FIELDS || fields[0] != VERSION {
            return None;
        }
        let name =
            |text: &str| (!text.is_empty() && text.len() <= FIELD_MAX * 4).then(|| text.to_owned());
        Some(Self {
            ts: fields[1].parse().ok()?,
            provider: name(fields[2])?,
            model: name(fields[3])?,
            task: name(fields[4])?,
            prompt: parse_number(fields[5])?,
            completion: parse_number(fields[6])?,
            latency_ms: fields[7].parse().ok()?,
            outcome: Outcome::parse(fields[8])?,
            cost_micro: parse_number(fields[9])?,
            unit: match fields[10] {
                "-" => None,
                other => name(other),
            },
        })
    }
}

/// The wall clock, in seconds since the Unix epoch.
pub type WallClock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// The clock of the real system (the epoch if it is set before 1970).
#[must_use]
pub fn system_clock() -> WallClock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_secs()).ok())
            .unwrap_or(0)
    })
}

/// The open ledger. Construction touches the filesystem (see [`Ledger::open`]).
pub struct Ledger {
    sink: Mutex<RotatingFile>,
    now: WallClock,
}

impl std::fmt::Debug for Ledger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ledger").finish_non_exhaustive()
    }
}

impl Ledger {
    /// Create the state directory (0700) if needed and open `usage.tsv` in it (0600).
    ///
    /// # Errors
    /// [`kellu_common::KelluError::Security`] when the directory or the file is a symlink, the
    /// wrong kind of file or owned by someone else; [`kellu_common::KelluError::Io`] otherwise.
    pub fn open(state_dir: &Path, now: WallClock) -> Result<Self> {
        paths::ensure_private_dir(state_dir)?;
        let sink = RotatingFile::open(state_dir.join(LEDGER_FILENAME), MAX_BYTES, BACKUPS)?;
        Ok(Self {
            sink: Mutex::new(sink),
            now,
        })
    }

    /// The time stamped on a new entry.
    #[must_use]
    pub fn now(&self) -> i64 {
        (self.now)()
    }

    /// Append one entry.
    ///
    /// # Errors
    /// [`kellu_common::KelluError::Io`] when the write fails. Callers treat it as informational.
    pub fn record(&self, entry: &Entry) -> Result<()> {
        self.sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_line(&entry.to_line())
    }
}

/// What was read back from the ledger files.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    /// Entries, oldest file first.
    pub entries: Vec<Entry>,
    /// Lines that were not understood.
    pub skipped: usize,
}

fn rotated(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// Read the ledger and its rotated files. A missing ledger is an empty one.
///
/// # Errors
/// [`kellu_common::KelluError::Security`] for a symlink, a file that is not the user's or is
/// writable by others; [`kellu_common::KelluError::Config`] for a file larger than the cap.
pub fn load(state_dir: &Path) -> Result<Loaded> {
    let base = state_dir.join(LEDGER_FILENAME);
    let mut files: Vec<PathBuf> = (1..=BACKUPS).rev().map(|n| rotated(&base, n)).collect();
    files.push(base);
    let mut loaded = Loaded::default();
    for path in files {
        let Some(bytes) = paths::read_trusted_file(&path, READ_CAP)? else {
            continue;
        };
        for line in String::from_utf8_lossy(&bytes).lines() {
            if line.is_empty() {
                continue;
            }
            match Entry::parse(line) {
                Some(entry) => loaded.entries.push(entry),
                None => loaded.skipped += 1,
            }
        }
    }
    Ok(loaded)
}

/// Totals of a group of requests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Group {
    /// Requests a model answered.
    pub requests: u64,
    /// Requests the cache answered.
    pub cached: u64,
    /// Answered requests without a token count from the service.
    pub unreported: u64,
    /// Prompt tokens reported.
    pub prompt: u64,
    /// Answer tokens reported.
    pub completion: u64,
    /// Estimated prompt tokens the cache did not send.
    pub saved: u64,
    /// Answered requests with no price configured.
    pub unpriced: u64,
    /// Cost per unit, in millionths.
    pub cost: BTreeMap<String, u64>,
    /// Sum of latencies of answered requests, in milliseconds.
    pub latency_ms: u64,
}

impl Group {
    fn add(&mut self, entry: &Entry) {
        match entry.outcome {
            Outcome::Cached => {
                self.cached = self.cached.saturating_add(1);
                self.saved = self.saved.saturating_add(entry.prompt.unwrap_or(0));
            }
            Outcome::Answered => {
                self.requests = self.requests.saturating_add(1);
                if entry.prompt.is_none() && entry.completion.is_none() {
                    self.unreported = self.unreported.saturating_add(1);
                }
                self.prompt = self.prompt.saturating_add(entry.prompt.unwrap_or(0));
                self.completion = self
                    .completion
                    .saturating_add(entry.completion.unwrap_or(0));
                self.latency_ms = self.latency_ms.saturating_add(entry.latency_ms);
                match (&entry.unit, entry.cost_micro) {
                    (Some(unit), Some(micro)) => {
                        let total = self.cost.entry(unit.clone()).or_insert(0);
                        *total = total.saturating_add(micro);
                    }
                    _ => self.unpriced = self.unpriced.saturating_add(1),
                }
            }
        }
    }

    fn line(&self, label: &str) -> String {
        let mut parts = vec![format!(
            "{label}: {} request(s), {} prompt + {} answer tokens",
            self.requests, self.prompt, self.completion
        )];
        if self.cached > 0 {
            parts.push(format!(
                "{} from cache (about {} prompt tokens not sent)",
                self.cached, self.saved
            ));
        }
        if self.requests > 0 {
            parts.push(self.cost_text());
        }
        parts.join("; ")
    }

    /// The cost in each service's own unit, or why there is none.
    #[must_use]
    pub fn cost_text(&self) -> String {
        if self.cost.is_empty() {
            return "cost unknown (no price set)".to_owned();
        }
        let amounts: Vec<String> = self
            .cost
            .iter()
            .map(|(unit, micro)| format!("{} {unit}", format_micro(*micro)))
            .collect();
        let mut text = format!("cost {}", amounts.join(" + "));
        if self.unpriced > 0 {
            text.push_str(&format!(
                " (+ {} request(s) without a price)",
                self.unpriced
            ));
        }
        text
    }
}

/// Millionths as a decimal: at least two decimals, at most six.
#[must_use]
pub fn format_micro(micro: u64) -> String {
    let whole = micro / 1_000_000;
    let fraction = format!("{:06}", micro % 1_000_000);
    let trimmed = fraction.trim_end_matches('0');
    let decimals = if trimmed.len() < 2 {
        &fraction[..2]
    } else {
        trimmed
    };
    format!("{whole}.{decimals}")
}

/// The report of a window of days.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Days (UTC, `YYYY-MM-DD`), oldest first.
    pub days: Vec<(String, Group)>,
    /// Per `provider/model`, answered requests only.
    pub models: Vec<(String, Group)>,
    /// Everything in the window.
    pub total: Group,
    /// Lines of the ledger that were not understood.
    pub skipped: usize,
}

impl Report {
    /// Group the entries of the last `days` days (counting back from `now`).
    #[must_use]
    pub fn build(loaded: &Loaded, now: i64, days: u32) -> Self {
        let since = now.saturating_sub(i64::from(days).saturating_mul(86_400));
        let mut by_day: BTreeMap<String, Group> = BTreeMap::new();
        let mut by_model: BTreeMap<String, Group> = BTreeMap::new();
        let mut total = Group::default();
        for entry in loaded
            .entries
            .iter()
            .filter(|e| e.ts >= since && e.ts <= now)
        {
            let day = UtcStamp::from_unix(entry.ts).date();
            by_day.entry(day).or_default().add(entry);
            if entry.outcome == Outcome::Answered {
                by_model
                    .entry(format!("{}/{}", entry.provider, entry.model))
                    .or_default()
                    .add(entry);
            }
            total.add(entry);
        }
        Self {
            days: by_day.into_iter().collect(),
            models: by_model.into_iter().collect(),
            total,
            skipped: loaded.skipped,
        }
    }

    /// The lines to show a person.
    #[must_use]
    pub fn lines(&self, days: u32) -> Vec<String> {
        let mut lines = Vec::new();
        if self.total.requests == 0 && self.total.cached == 0 {
            lines.push(format!("no model requests in the last {days} day(s)"));
        } else {
            lines.push(self.total.line(&format!("last {days} day(s)")));
            lines.push("by day (UTC):".to_owned());
            for (day, group) in &self.days {
                lines.push(format!("  {}", group.line(day)));
            }
            lines.push("by provider/model:".to_owned());
            for (name, group) in &self.models {
                lines.push(format!("  {}", group.line(name)));
            }
            if self.total.unreported > 0 {
                lines.push(format!(
                    "{} request(s) came back without a token count from the service",
                    self.total.unreported
                ));
            }
        }
        if self.skipped > 0 {
            lines.push(format!(
                "{} line(s) of the record were not understood and skipped",
                self.skipped
            ));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ts: i64, provider: &str, prompt: Option<u64>, cost: Option<u64>) -> Entry {
        Entry {
            ts,
            provider: provider.to_owned(),
            model: "m".to_owned(),
            task: "code".to_owned(),
            prompt,
            completion: prompt.map(|_| 5),
            latency_ms: 100,
            outcome: Outcome::Answered,
            cost_micro: cost,
            unit: cost.map(|_| "USD".to_owned()),
        }
    }

    #[test]
    fn a_line_round_trips() {
        let original = entry(1_700_000_000, "a", Some(12), Some(34));
        let line = original.to_line();
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
        assert_eq!(Entry::parse(&line), Some(original));
        let unknown = entry(1, "a", None, None);
        assert_eq!(Entry::parse(&unknown.to_line()), Some(unknown));
    }

    #[test]
    fn a_name_cannot_break_or_forge_a_line() {
        let mut hostile = entry(1, "a\tb\nv1\t9\tx", Some(1), None);
        hostile.model = "m\u{1b}[31m".to_owned();
        hostile.task = String::new();
        let line = hostile.to_line();
        assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        assert_eq!(line.matches('\t').count(), FIELDS - 1, "{line:?}");
        let parsed = Entry::parse(&line).unwrap();
        assert_eq!(parsed.task, "-");
        assert!(!parsed.provider.contains('\t') && !parsed.model.contains('\u{1b}'));
    }

    #[test]
    fn what_is_not_a_v1_line_is_refused() {
        for bad in [
            "",
            "v2\t1\ta\tm\tcode\t1\t1\t1\tok\t-\t-",
            "v1\tnow\ta\tm\tcode\t1\t1\t1\tok\t-\t-",
            "v1\t1\ta\tm\tcode\t1\t1\t1\tmaybe\t-\t-",
            "v1\t1\ta\tm\tcode\t1\t1\t1\tok\t-",
            "v1\t1\ta\tm\tcode\t1\t1\t1\tok\t-\t-\textra",
            "v1\t1\ta\tm\tcode\t-5\t1\t1\tok\t-\t-",
            "v1\t1\t\tm\tcode\t1\t1\t1\tok\t-\t-",
        ] {
            assert_eq!(Entry::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn micro_amounts_are_shown_as_decimals() {
        assert_eq!(format_micro(0), "0.00");
        assert_eq!(format_micro(1_500_000), "1.50");
        assert_eq!(format_micro(1), "0.000001");
        assert_eq!(format_micro(12_300), "0.0123");
        assert_eq!(format_micro(u64::MAX), "18446744073709.551615");
    }

    fn loaded(entries: Vec<Entry>) -> Loaded {
        Loaded {
            entries,
            skipped: 0,
        }
    }

    #[test]
    fn the_report_groups_by_day_and_model_in_the_units_of_the_service() {
        let day = 86_400;
        let mut credits = entry(day + 10, "b", Some(20), Some(2_000_000));
        credits.unit = Some("credits".to_owned());
        let report = Report::build(
            &loaded(vec![
                entry(10, "a", Some(10), Some(1_000_000)),
                entry(day + 5, "a", Some(30), Some(500_000)),
                credits,
                entry(day + 20, "c", None, None),
            ]),
            2 * day,
            30,
        );
        assert_eq!(report.days.len(), 2);
        assert_eq!(report.days[0].0, "1970-01-01");
        assert_eq!(report.models.len(), 3);
        assert_eq!(report.total.requests, 4);
        assert_eq!(report.total.prompt, 60);
        assert_eq!(report.total.cost["USD"], 1_500_000);
        assert_eq!(
            report.total.cost["credits"], 2_000_000,
            "units are never mixed"
        );
        assert_eq!(report.total.unpriced, 1);
        assert_eq!(report.total.unreported, 1);
        let text = report.lines(30).join("\n");
        assert!(text.contains("1.50 USD + 2.00 credits"), "{text}");
        assert!(text.contains("without a price"), "{text}");
    }

    #[test]
    fn an_unpriced_provider_is_unknown_not_free() {
        let report = Report::build(&loaded(vec![entry(10, "a", Some(10), None)]), 100, 1);
        let text = report.lines(1).join("\n");
        assert!(text.contains("cost unknown (no price set)"), "{text}");
        assert!(!text.contains("0.00"), "{text}");
    }

    #[test]
    fn the_window_cuts_old_and_future_entries() {
        let day = 86_400;
        let report = Report::build(
            &loaded(vec![
                entry(0, "a", Some(1), None),
                entry(5 * day, "a", Some(2), None),
                entry(100 * day, "a", Some(4), None),
            ]),
            10 * day,
            7,
        );
        assert_eq!(
            report.total.prompt, 2,
            "too old and in the future are left out"
        );
    }

    #[test]
    fn cache_hits_are_counted_apart_and_never_as_requests() {
        let mut hit = entry(10, "cache", Some(300), None);
        hit.outcome = Outcome::Cached;
        let report = Report::build(&loaded(vec![hit, entry(11, "a", Some(10), None)]), 100, 1);
        assert_eq!(
            (
                report.total.requests,
                report.total.cached,
                report.total.saved
            ),
            (1, 1, 300)
        );
        assert_eq!(report.models.len(), 1, "the cache is not a model");
    }

    #[test]
    fn an_empty_ledger_says_so() {
        let text = Report::build(&Loaded::default(), 100, 30)
            .lines(30)
            .join("\n");
        assert!(text.contains("no model requests in the last 30 day(s)"));
    }

    #[test]
    fn skipped_lines_are_reported() {
        let text = Report::build(
            &Loaded {
                entries: Vec::new(),
                skipped: 3,
            },
            100,
            30,
        )
        .lines(30)
        .join("\n");
        assert!(text.contains("3 line(s)"), "{text}");
    }

    #[test]
    fn totals_never_overflow() {
        let report = Report::build(
            &loaded(vec![
                entry(10, "a", Some(u64::MAX), Some(u64::MAX)),
                entry(11, "a", Some(u64::MAX), Some(u64::MAX)),
            ]),
            100,
            1,
        );
        assert_eq!(report.total.prompt, u64::MAX);
        assert_eq!(report.total.cost["USD"], u64::MAX);
    }

    // ------------------------------------------------------------ the file itself

    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn clock(now: i64) -> WallClock {
        Arc::new(move || now)
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn the_record_is_private_and_reads_back() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let ledger = Ledger::open(&state, clock(42)).unwrap();
        assert_eq!(ledger.now(), 42);
        ledger.record(&entry(42, "a", Some(7), Some(9))).unwrap();
        assert_eq!(mode(&state), 0o700);
        assert_eq!(mode(&state.join(LEDGER_FILENAME)), 0o600);
        let loaded = load(&state).unwrap();
        assert_eq!(loaded.entries, [entry(42, "a", Some(7), Some(9))]);
        assert_eq!(loaded.skipped, 0);
    }

    #[test]
    fn a_missing_record_is_an_empty_one() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(load(root.path()).unwrap(), Loaded::default());
    }

    #[test]
    fn damaged_lines_are_skipped_and_counted_not_fatal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LEDGER_FILENAME);
        let good = entry(5, "a", Some(1), None).to_line();
        std::fs::write(&path, format!("{good}garbage\n\n{good}\u{0}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load(root.path()).unwrap();
        assert_eq!((loaded.entries.len(), loaded.skipped), (2, 2));
    }

    #[test]
    fn a_symlinked_record_is_refused_for_writing_and_for_reading() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let target = root.path().join("victim");
        std::fs::write(&target, "untouched\n").unwrap();
        symlink(&target, state.join(LEDGER_FILENAME)).unwrap();
        assert!(Ledger::open(&state, clock(1)).is_err());
        assert!(load(&state).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched\n");
    }

    #[test]
    fn a_symlinked_state_directory_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(Ledger::open(&link, clock(1)).is_err());
        assert!(!real.join(LEDGER_FILENAME).exists());
    }

    #[test]
    fn a_record_others_can_write_is_not_trusted() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LEDGER_FILENAME);
        std::fs::write(&path, entry(5, "a", Some(1), None).to_line()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(load(root.path()).is_err());
    }

    #[test]
    fn an_oversized_record_is_refused_rather_than_read_whole() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(LEDGER_FILENAME);
        std::fs::write(&path, vec![b'x'; usize::try_from(READ_CAP).unwrap() + 1]).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(load(root.path()).is_err());
    }

    #[test]
    fn the_record_rotates_and_the_old_files_are_still_reported() {
        let root = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(root.path(), clock(1)).unwrap();
        let line_len = entry(1, "a", Some(1), None).to_line().len();
        let writes = usize::try_from(MAX_BYTES).unwrap() / line_len + 10;
        for i in 0..writes {
            ledger
                .record(&entry(i as i64 + 1, "a", Some(1), None))
                .unwrap();
        }
        let rotated_file = rotated(&root.path().join(LEDGER_FILENAME), 1);
        assert!(rotated_file.exists(), "it rotated");
        assert_eq!(mode(&rotated_file), 0o600);
        assert_eq!(
            load(root.path()).unwrap().entries.len(),
            writes,
            "nothing was lost"
        );
    }

    #[test]
    fn the_record_never_holds_free_text() {
        let root = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(root.path(), clock(1)).unwrap();
        ledger.record(&entry(1, "a", Some(1), None)).unwrap();
        let text = std::fs::read_to_string(root.path().join(LEDGER_FILENAME)).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(
            text.starts_with("v1\t1\ta\tm\tcode\t1\t5\t100\tok\t-\t-"),
            "{text}"
        );
    }
}
