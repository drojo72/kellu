//! `kellu usage`: what the local record says was spent, by day and by provider/model. Costs are in
//! each service's own unit, as the person configured it; nothing is converted or guessed.

use std::io::Write;

use kellu_core::ledger::{self, Report};

use crate::cli::{EXIT_ERROR, EXIT_OK, Services, say};

/// `kellu usage [--days N]`.
pub fn show(services: &Services, days: u32, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    let loaded = (services.state_dir)().and_then(|dir| ledger::load(&dir));
    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            say(err, &format!("error: {error}"));
            return EXIT_ERROR;
        }
    };
    let now = (services.wall_clock)();
    for line in Report::build(&loaded, now, days).lines(days) {
        say(out, &line);
    }
    // Whether the record is being kept is a setting; a broken configuration must not hide the
    // numbers already there, so it is only mentioned.
    if let Ok(config) = (services.load)()
        && !config.usage().ledger
    {
        say(
            out,
            "note: [usage] ledger = false, so nothing new is being recorded",
        );
    }
    EXIT_OK
}
