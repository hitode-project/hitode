//! Frame pacing for the musica engine (PROC-CLOCK-8). Its transitions step every
//! 50 ms but compose and blit the whole frame as fast as the CPU allows, with
//! only a yield between, so most frames repeat the one that shows.
use adv_device::surface::SurfaceStore;
use adv_machine::Env;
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

/// A context that yields after submitting a DirectDraw frame waits for the next
/// vsync, whether or not the frame changed the picture.
pub(super) fn pace(env: &mut Env<'_>) -> Option<u64> {
    let next = env.sys.next_vsync()?;
    let store = env.ext.try_get_mut::<SurfaceStore>()?;
    store
        .submitter
        .take_if(|context| *context == env.context)
        .map(|_| next)
}
