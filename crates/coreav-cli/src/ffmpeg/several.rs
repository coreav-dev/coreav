//! One input written to several outputs: a job for each output, all of them
//! planned before any is written and none in place before all are written.

use super::args::{self, Command, Demuxer, Muxer, Overwrite, Stage};
use super::{Refusal, Stop, also_an_input, list, run_command};
use crate::fallback::{NotNative, Reason};
use crate::output::{self, Held, PlaceError, WriteFailure};
use crate::strict_safe::StrictSafe;
use std::path::{Path, PathBuf};

/// Runs `commands`, one for each output of a command line, in order.
///
/// FFmpeg opens every output before it writes one, so what a failure leaves
/// of them is FFmpeg's to decide: anything that stops one is a refusal of the
/// whole command, with every destination as it was. Only an output that is
/// also an input stays the error that its own command gives.
pub(super) fn run(
    commands: Vec<Command>,
    strict_safe: StrictSafe,
) -> Result<serde_json::Value, Stop> {
    for command in &commands {
        let listed = inputs(command)?;
        also_an_input(command, Path::new(&command.output), &listed).map_err(
            |refusal| match refusal {
                Refusal::Exists(_) => refused(refusal.into()),
                refusal => refusal.into(),
            },
        )?;
    }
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
    let paths: Vec<_> = commands.iter().map(|c| PathBuf::from(&c.output)).collect();
    let mut number = 0;
    for (command, path) in commands.iter().zip(&paths) {
        number = output::free_number(path, number, &paths);
        summaries.push(run_one(command, Stage::Held(number), strict_safe).map_err(refused)?);
        let force = command.overwrite == Overwrite::Yes;
        held.push(Held::new(path.clone(), number, force));
        number += 1;
    }
    output::place_all(&held).map_err(|error| match error {
        PlaceError::Undone(error) => refused(Stop::Failed(WriteFailure::output(&error))),
        PlaceError::Partial(error) => Stop::Failed(WriteFailure::output(&error)),
    })?;
    #[cfg(feature = "thumbnail")]
    if commands.iter().all(|command| command.errors) {
        crate::strict_safe::Reported::warn(commands.iter().map(|command| &command.reported));
    }
    super::warn_of_what_lacks(&commands);
    super::warn_of_replaced_texts(&commands);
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

/// The files that a concat list names, once every input is found to be a file
/// that can be read again for each output, and by the fallback after them.
fn inputs(command: &Command) -> Result<Vec<PathBuf>, Stop> {
    let input = Path::new(&command.input);
    let more = command.more_inputs.iter().map(Path::new);
    let regular = !args::stdin(&command.input)
        && !matches!(command.demuxer, Some(Demuxer::S16le(_)))
        && std::iter::once(input).chain(more).all(Path::is_file);
    let listed = match command.demuxer {
        Some(Demuxer::Concat { safe }) if regular => list(input, safe).map_err(refused)?,
        _ => Vec::new(),
    };
    if !regular || !listed.iter().all(|path| path.is_file()) {
        return Err(Refusal::not_native(
            "several outputs of raw PCM, or of an input that is not a regular file",
        )
        .into());
    }
    Ok(listed)
}

/// Refuses an output that is not one regular file of its own.
fn admit(command: &Command, before: &[Command]) -> Result<(), Refusal> {
    if command.output == "-"
        || args::stdout(&command.output)
        || command.muxer.frames()
        || command.muxer == Muxer::Segment
        || command.hls.is_some()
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
            && (x.eq_ignore_ascii_case(&y) || !x.is_ascii() || !y.is_ascii())
}

pub(super) fn refused(stop: Stop) -> Stop {
    match stop {
        Stop::Refused(Refusal::Usage(message) | Refusal::Exists(message)) => {
            Stop::Refused(stopped(&message))
        }
        Stop::Failed(failure) if !failure.is_strict_safe() => {
            super::handed_over(FAILED, "with several outputs", failure)
        }
        stop => stop,
    }
}

const FAILED: &str = "a failure with several outputs";

/// A usage error or a failure as a refusal.
pub(super) fn stopped(message: &str) -> Refusal {
    Refusal::NotNative(NotNative {
        reason: Reason::Property(FAILED),
        message: format!("not supported by coreav ffmpeg: with several outputs: {message}"),
    })
}
