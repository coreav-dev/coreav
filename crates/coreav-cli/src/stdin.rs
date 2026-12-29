//! Standard input for commands that read media from it.

use std::io::Read;

/// Standard input, read to its end even where another process has made the
/// descriptor non-blocking.
pub struct Stdin(std::io::StdinLock<'static>);

impl Stdin {
    /// Locks standard input until the value is dropped.
    pub fn lock() -> Self {
        Self(std::io::stdin().lock())
    }
}

impl Read for Stdin {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        loop {
            match self.0.read(bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    until_readable(error)?;
                }
                result => return result,
            }
        }
    }
}

#[cfg(unix)]
fn until_readable(error: std::io::Error) -> std::io::Result<()> {
    until_ready(&std::io::stdin(), rustix::event::PollFlags::IN, error)
}

/// Waits until the non-blocking `file` is ready for `events`; `error`, which
/// a call on it returned, where that cannot be waited for.
#[cfg(unix)]
pub(crate) fn until_ready(
    file: &impl std::os::fd::AsFd,
    events: rustix::event::PollFlags,
    error: std::io::Error,
) -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    let mut ready = [PollFd::new(file, events)];
    match poll(&mut ready, None) {
        Ok(_)
            if ready
                .iter()
                .any(|fd| fd.revents().contains(PollFlags::NVAL)) =>
        {
            Err(error)
        }
        Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

#[cfg(not(unix))]
fn until_readable(error: std::io::Error) -> std::io::Result<()> {
    Err(error)
}
