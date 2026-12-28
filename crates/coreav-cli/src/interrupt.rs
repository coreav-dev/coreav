//! SIGINT and SIGTERM for commands that read a live input. As with FFmpeg,
//! the first one ends the input, so that what was read becomes a whole file.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::ffmpeg::EXIT_INTERRUPTED;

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
/// A later one removes the temporary files that this process has beside
/// `output` and ends it.
#[cfg(unix)]
pub fn arm(output: Option<&Path>) -> std::io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let output = output.map(std::path::absolute).transpose()?;
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let mut first = None;
            for _ in signals.forever() {
                REQUESTED.store(true, Ordering::SeqCst);
                if first.get_or_insert_with(Instant::now).elapsed() < ONE_REQUEST {
                    continue;
                }
                if let Some(output) = &output {
                    remove_temporary_files(output);
                }
                std::process::exit(EXIT_INTERRUPTED.into());
            }
        })
        .map(drop)
}

/// Removes the files `.{name}.coreav-{pid}.{kind}` of this process beside
/// `output`.
#[cfg(unix)]
fn remove_temporary_files(output: &Path) {
    let mark = format!(".coreav-{}.", std::process::id());
    let Some(Ok(entries)) = output.parent().map(std::fs::read_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(&mark) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Signals keep their effect.
#[cfg(not(unix))]
pub fn arm(_: Option<&Path>) -> std::io::Result<()> {
    Ok(())
}
