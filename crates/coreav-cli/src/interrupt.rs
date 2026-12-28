//! SIGINT and SIGTERM for commands that read a live input. As with FFmpeg,
//! the first one ends the input, so that what was read becomes a whole file.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

/// Signals this soon after the first belong to it: `timeout` of GNU
/// coreutils sends one to its child and one to the group the child is in.
#[cfg(unix)]
const ONE_REQUEST: Duration = Duration::from_millis(500);

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether a signal has asked for the end of the input since [`arm`].
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// From now on the first SIGINT or SIGTERM only makes [`requested`] true.
/// A later one has its default effect: it ends the process.
#[cfg(unix)]
pub fn arm() -> std::io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut first = None;
            for signal in signals.forever() {
                REQUESTED.store(true, Ordering::SeqCst);
                if first.get_or_insert_with(Instant::now).elapsed() >= ONE_REQUEST {
                    let _ = signal_hook::low_level::emulate_default_handler(signal);
                }
            }
        })
        .map(drop)
}

/// Signals keep their effect.
#[cfg(not(unix))]
pub fn arm() -> std::io::Result<()> {
    Ok(())
}
