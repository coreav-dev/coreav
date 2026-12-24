//! One input written to several outputs: a job for each output, all of them
//! planned before any is written and none in place before all are written.

use super::args::{self, Command, Muxer, Overwrite, Stage};
use super::{Refusal, Stop, run_command};
use crate::fallback::{NotNative, Reason};
use crate::output::{self, WriteFailure};
use crate::strict_safe::StrictSafe;
use std::path::{Path, PathBuf};

/// A finished output beside its destination, removed unless it is moved
/// there.
struct Held {
    file: PathBuf,
    path: PathBuf,
    force: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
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
    for (index, command) in commands.iter().enumerate() {
        admit(command, commands.get(..index).unwrap_or_default())?;
        match run_one(command, Stage::Planning, strict_safe) {
            Err(Stop::Refused(refusal)) if refusal == planned() => {}
            Err(stop) => return Err(refused(stop)),
            Ok(_) => return Err(Refusal::not_native("an output without a plan").into()),
        }
    }
    let mut summaries = Vec::with_capacity(commands.len());
    let mut held = Vec::with_capacity(commands.len());
    for (index, command) in commands.iter().enumerate() {
        summaries.push(run_one(command, Stage::Held(index), strict_safe).map_err(refused)?);
        let path = PathBuf::from(&command.output);
        held.push(Held {
            file: output::held_path(&path, index),
            path,
            force: command.overwrite == Overwrite::Yes,
        });
    }
    for (index, held) in held.iter().enumerate() {
        if let Err(error) = output::place(&held.file, &held.path, held.force) {
            let stop = Stop::Failed(WriteFailure::output(&error));
            return Err(if index == 0 { refused(stop) } else { stop });
        }
    }
    Ok(serde_json::Value::Array(summaries))
}

fn run_one(
    command: &Command,
    stage: Stage,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
    run_command(
        Command {
            stage,
            ..command.clone()
        },
        strict_safe,
        None,
        None,
        None,
        #[cfg(feature = "native-h264-encoder")]
        None,
    )
}

/// What ends a run in [`Stage::Planning`] whose output may be written. It is
/// a refusal, so that a run that ends with it by mistake goes to FFmpeg.
pub(super) fn planned() -> Refusal {
    Refusal::not_native("an output that is only planned")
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
