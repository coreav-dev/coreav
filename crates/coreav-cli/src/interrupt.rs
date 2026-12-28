//! SIGINT and SIGTERM for commands that read a live input. As with FFmpeg,
//! the first one ends the input, so that what was read becomes a whole file.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Signals this soon after the first belong to it: `timeout` of GNU
/// coreutils sends one to its child and one to the group the child is in.
#[cfg(unix)]
const ONE_REQUEST: std::time::Duration = std::time::Duration::from_millis(500);

enum State {
    /// No command reads a live input, so signals have their default effect.
    Idle,
    Armed,
    /// When the first signal came. It stays after the command, for the
    /// signals that belong to it.
    #[cfg_attr(not(unix), allow(dead_code))]
    Requested(Instant),
}

static STATE: Mutex<State> = Mutex::new(State::Idle);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether a signal has asked for the end of the input since [`arm`].
pub fn requested() -> bool {
    matches!(*state(), State::Requested(_))
}

/// While this exists, the first SIGINT or SIGTERM only makes [`requested`]
/// true. A later one has its default effect, as every signal has afterwards:
/// it ends the process.
#[must_use]
pub struct Armed(());

impl Drop for Armed {
    fn drop(&mut self) {
        let mut state = state();
        if matches!(*state, State::Armed) {
            *state = State::Idle;
        }
    }
}

/// Starts to wait for a signal, whatever came before. One command of a process
/// can do so at a time.
pub fn arm() -> std::io::Result<Armed> {
    #[cfg(unix)]
    listen()?;
    *state() = State::Armed;
    Ok(Armed(()))
}

/// Starts the one thread that takes the signals of the process.
#[cfg(unix)]
fn listen() -> std::io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    static LISTENING: Mutex<bool> = Mutex::new(false);
    let mut listening = LISTENING.lock().unwrap_or_else(PoisonError::into_inner);
    if *listening {
        return Ok(());
    }
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                let mut state = state();
                match *state {
                    State::Armed => *state = State::Requested(Instant::now()),
                    State::Requested(first) if first.elapsed() < ONE_REQUEST => {}
                    State::Requested(_) | State::Idle => {
                        let _ = signal_hook::low_level::emulate_default_handler(signal);
                    }
                }
            }
        })?;
    *listening = true;
    Ok(())
}
