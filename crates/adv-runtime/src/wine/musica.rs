//! Frame pacing for the musica engine (PROC-CLOCK-8). Its transitions step every
//! 50 ms but compose and blit the whole frame as fast as the CPU allows, with
//! only a yield between, so most frames repeat the one that shows.
use std::path::Path;

/// Archives every game of the engine keeps beside its program.
const ARCHIVES: [&str; 2] = ["scr.paz", "sys.paz"];

/// Whether the program at `exe` runs on the engine.
pub(super) fn runs(exe: &Path) -> bool {
    let Some(entries) = exe.parent().and_then(|folder| folder.read_dir().ok()) else {
        return false;
    };
    let names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
    ARCHIVES
        .iter()
        .all(|archive| names.iter().any(|name| name.eq_ignore_ascii_case(archive)))
}
