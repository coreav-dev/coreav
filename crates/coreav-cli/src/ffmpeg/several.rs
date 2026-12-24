//! One input written to several outputs: a job for each output, all of them
//! planned before any is written and none in place before all are written.

use super::args::{self, Command, Muxer};
use super::{Refusal, Stop, check_output, run_command};
use crate::fallback::{NotNative, Reason};
use crate::output::{self, WriteFailure};
use crate::strict_safe::StrictSafe;
use std::path::{Path, PathBuf};

/// A finished output beside its destination, removed unless it is moved
/// there.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Runs `commands`, one for each output of a command line, in order.
///
/// FFmpeg opens every output before it writes one, so what a failure leaves
/// of them is FFmpeg's to decide: until the outputs are moved into place,
/// anything that stops one is a refusal of the whole command.
pub(super) fn run(
    commands: Vec<Command>,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
    let mut staged = Vec::with_capacity(commands.len());
    for (index, command) in commands.iter().enumerate() {
        admit(command, commands.get(..index).unwrap_or_default())?;
        let path = PathBuf::from(&command.output);
        let force = check_output(command, &path).map_err(|refusal| refused(refusal.into()))?;
        run_one(command.clone(), strict_safe, true)?;
        staged.push((stage(&path, index), path, force));
    }
    let mut summaries = Vec::with_capacity(commands.len());
    for (mut command, (temporary, ..)) in commands.into_iter().zip(&staged) {
        command.output = temporary.0.to_string_lossy().into_owned();
        summaries.push(run_one(command, strict_safe, false)?);
    }
    for (index, (temporary, path, force)) in staged.iter().enumerate() {
        if let Err(error) = output::place(&temporary.0, path, *force) {
            let stop = Stop::Failed(WriteFailure::output(&error));
            return Err(if index == 0 { refused(stop) } else { stop });
        }
    }
    Ok(serde_json::Value::Array(summaries))
}

fn run_one(
    command: Command,
    strict_safe: StrictSafe,
    plan_only: bool,
) -> Result<serde_json::Value, Stop> {
    run_command(
        command,
        strict_safe,
        None,
        None,
        None,
        plan_only,
        #[cfg(feature = "native-h264-encoder")]
        None,
    )
    .map_err(refused)
}

/// Refuses what is not one regular file of its own.
fn admit(command: &Command, before: &[Command]) -> Result<(), Refusal> {
    if args::stdin(&command.input) {
        return Err(Refusal::not_native("stdin with several outputs"));
    }
    if command.output == "-"
        || args::stdout(&command.output)
        || command.muxer.frames()
        || command.muxer == Muxer::Segment
    {
        return Err(Refusal::not_native(
            "several outputs that are not one file each",
        ));
    }
    let path = Path::new(&command.output);
    if before
        .iter()
        .any(|other| may_be_one_file(path, Path::new(&other.output)))
    {
        return Err(Refusal::not_native("two outputs with one name"));
    }
    Ok(())
}

/// Whether two outputs, which may not exist yet, may be one file. File
/// systems can ignore case and tell Unicode names apart differently.
fn may_be_one_file(a: &Path, b: &Path) -> bool {
    let directory = |path: &Path| {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        std::fs::canonicalize(parent.unwrap_or(Path::new("."))).ok()
    };
    let (Some(x), Some(y)) = (a.file_name(), b.file_name()) else {
        return true;
    };
    let (x, y) = (x.to_string_lossy(), y.to_string_lossy());
    output::same_file(a, b)
        || directory(a) == directory(b)
            && (x.eq_ignore_ascii_case(&y) || !x.is_ascii() && !y.is_ascii())
}

/// A name beside `path` that keeps its extension, which can select how a
/// job writes.
fn stage(path: &Path, index: usize) -> Staged {
    let mut name = output::tagged_temporary_path(path, &format!("-{index}")).into_os_string();
    if let Some(extension) = path.extension() {
        name.push(".");
        name.push(extension);
    }
    Staged(name.into())
}

fn refused(stop: Stop) -> Stop {
    let message = match stop {
        Stop::Refused(Refusal::Usage(message)) => message,
        Stop::Failed(failure) if !failure.is_strict_safe() => failure
            .to_json()
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stop => return stop,
    };
    Stop::Refused(stopped(&message))
}

/// A usage error or a failure as a refusal.
pub(super) fn stopped(message: &str) -> Refusal {
    Refusal::NotNative(NotNative {
        reason: Reason::Property("a failure with several outputs"),
        message: format!("not supported by coreav ffmpeg: with several outputs: {message}"),
    })
}
