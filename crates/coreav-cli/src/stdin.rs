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

/// Waits until standard input can be read again; `error` where that cannot
/// be waited for.
#[cfg(unix)]
fn until_readable(error: std::io::Error) -> std::io::Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    let stdin = std::io::stdin();
    let mut ready = [PollFd::new(&stdin, PollFlags::IN)];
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
