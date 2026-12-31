//! `coreav ffprobe` and `coreav ffmpeg`, and the same binary run under the
//! names `ffprobe` and `ffmpeg` (`docs/design/compat-cli.md`, "Surface").
//!
//! The arguments are the tools' own, so they are read here, not by clap.
//! Messages are plain text on standard error, as the tools write theirs;
//! standard output is the tool's output and nothing else. Every command
//! that is not native goes to [`fallback_cmd::refuse`], which refuses it or
//! runs FFmpeg in its place.

use std::ffi::OsString;
use std::io::{Read, Seek, Write};
use std::path::Path;
use std::process::ExitCode;

use coreav_cli::error::Failure;
use coreav_cli::fallback::{self, NotNative, Tool};
use coreav_cli::ffmpeg::{self, Refusal, Stop};
use coreav_cli::ffprobe::model::Value;
use coreav_cli::ffprobe::{self, args::Refusal as ProbeRefusal};
use coreav_cli::stdin::Stdin;
use coreav_cli::strict_safe::StrictSafe;
use coreav_isobmff::{BufferedSource, FileSource, Source};

use super::{EXIT_IO, EXIT_REJECTED, EXIT_USAGE, fallback_cmd};

mod probe_stdin;

/// Exit status of a command the compatibility layer does not implement:
/// an option, a value or a property outside its vocabulary.
pub const EXIT_UNSUPPORTED: u8 = 4;

/// Which tool a program name stands for, when the binary is started
/// through a link named `ffprobe` or `ffmpeg`.
pub fn multicall(arg0: &OsString) -> Option<&'static str> {
    let name = Path::new(arg0).file_name()?.to_str()?;
    let name = if name.len() > 4 && name.get(name.len() - 4..)?.eq_ignore_ascii_case(".exe") {
        name.get(..name.len() - 4)?
    } else {
        name
    };
    let same = |tool: &str| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(tool)
        } else {
            name == tool
        }
    };
    if same("ffprobe") {
        Some("ffprobe")
    } else if same("ffmpeg") {
        Some("ffmpeg")
    } else {
        None
    }
}

fn message(tool: &str, text: &str) {
    let _ = writeln!(std::io::stderr(), "coreav {tool}: {text}");
}

fn strings(tool: &str, args: &[OsString]) -> Result<Vec<String>, ExitCode> {
    args.iter()
        .map(|a| a.clone().into_string())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            message(tool, "an argument is not valid UTF-8");
            ExitCode::from(EXIT_USAGE)
        })
}

/// `coreav ffmpeg` with `ffmpeg`'s arguments, in `coreav --strict-safe`'s
/// mode or not.
pub fn run_ffmpeg(args: &[OsString], strict_safe: StrictSafe) -> ExitCode {
    let args = match strings("ffmpeg", args) {
        Ok(args) => args,
        Err(code) => return code,
    };
    run_ffmpeg_with(
        &args,
        strict_safe,
        #[cfg(feature = "native-h264-encoder")]
        None,
    )
}

fn run_ffmpeg_with(
    args: &[String],
    strict_safe: StrictSafe,
    #[cfg(feature = "native-h264-encoder")] attempt: Option<ffmpeg::native_h264::EncodeAttempt>,
) -> ExitCode {
    match ffmpeg::args::summary(args) {
        Ok(Some(options)) => return run_summary(Tool::Ffmpeg, args, &options, strict_safe),
        Ok(None) => {}
        Err(Refusal::NotNative(refusal)) => {
            return fallback_cmd::refuse(Tool::Ffmpeg, args, refusal, strict_safe);
        }
        Err(Refusal::Usage(text)) => {
            message("ffmpeg", &text);
            return ExitCode::from(EXIT_USAGE);
        }
        Err(Refusal::Exists(text)) => {
            message("ffmpeg", &text);
            return ExitCode::SUCCESS;
        }
        Err(Refusal::Help) => return print_usage(ffmpeg::USAGE),
    }
    let mut spool = None;
    if let Ok(command) = ffmpeg::args::parse(args)
        && ffmpeg::args::stdin(&command.input)
        && command.more_inputs.is_empty()
        && matches!(
            command.muxer,
            ffmpeg::args::Muxer::S16le | ffmpeg::args::Muxer::F32le
        )
        && !matches!(
            command.demuxer,
            Some(
                ffmpeg::args::Demuxer::S16le(_)
                    | ffmpeg::args::Demuxer::RawVideo(_)
                    | ffmpeg::args::Demuxer::Concat { .. }
            )
        )
    {
        match EncodedInput::read() {
            Ok(input) => spool = Some(input),
            Err(error) => {
                message("ffmpeg", &format!("could not spool encoded stdin: {error}"));
                return ExitCode::from(EXIT_IO);
            }
        }
    }
    let result = match &spool {
        Some(EncodedInput {
            file: Some(file), ..
        }) => ffmpeg::run_spooled(args, strict_safe, file),
        #[cfg(feature = "native-h264-encoder")]
        _ => match attempt {
            Some(attempt) => ffmpeg::run_attempt(args, strict_safe, attempt),
            None => ffmpeg::run(args, strict_safe),
        },
        #[cfg(not(feature = "native-h264-encoder"))]
        _ => ffmpeg::run(args, strict_safe),
    };
    finish_ffmpeg(args, strict_safe, spool, result)
}

fn finish_ffmpeg(
    args: &[String],
    strict_safe: StrictSafe,
    mut spool: Option<EncodedInput>,
    result: Result<serde_json::Value, Stop>,
) -> ExitCode {
    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(Stop::Refused(Refusal::NotNative(refusal))) => {
            if let Some(input) = spool.take() {
                match input.into_replay() {
                    Ok((file, input)) => fallback_cmd::refuse_with_input(
                        Tool::Ffmpeg,
                        args,
                        refusal,
                        strict_safe,
                        file,
                        input,
                    ),
                    Err(error) => {
                        message(
                            "ffmpeg",
                            &format!("could not replay encoded stdin: {error}"),
                        );
                        ExitCode::from(EXIT_IO)
                    }
                }
            } else {
                fallback_cmd::refuse(Tool::Ffmpeg, args, refusal, strict_safe)
            }
        }
        Err(Stop::Interrupted) => ExitCode::from(ffmpeg::EXIT_INTERRUPTED),
        Err(Stop::Consumed(refusal, bytes)) => {
            let input = EncodedInput::create()
                .and_then(|input| {
                    input
                        .unnamed()?
                        .filled_from(&mut bytes.as_slice(), u64::MAX)
                })
                .and_then(EncodedInput::into_replay);
            match input {
                Ok((file, input)) => fallback_cmd::refuse_with_input(
                    Tool::Ffmpeg,
                    args,
                    refusal,
                    strict_safe,
                    file,
                    input,
                ),
                Err(error) => {
                    message("ffmpeg", &format!("could not replay stdin: {error}"));
                    ExitCode::from(EXIT_IO)
                }
            }
        }
        Err(Stop::Refused(Refusal::Usage(text))) => {
            message("ffmpeg", &text);
            ExitCode::from(EXIT_USAGE)
        }
        Err(Stop::Refused(Refusal::Exists(text))) => {
            message("ffmpeg", &text);
            ExitCode::SUCCESS
        }
        Err(Stop::Refused(Refusal::Help)) => print_usage(ffmpeg::USAGE),
        Err(Stop::Failed(failure)) => {
            if matches!(
                failure,
                coreav_cli::output::WriteFailure::Rejected(Failure::Io(
                    std::io::ErrorKind::BrokenPipe
                ))
            ) {
                return ExitCode::from(super::EXIT_BROKEN_PIPE);
            }
            let json = failure.to_json();
            let text = json
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map_or_else(|| json.to_string(), str::to_owned);
            message("ffmpeg", &format!("{}: {text}", args_input(args)));
            ExitCode::from(if failure.is_io() {
                EXIT_IO
            } else {
                EXIT_REJECTED
            })
        }
    }
}

#[cfg(feature = "native-h264-encoder")]
pub fn run_ffmpeg_native(args: &[OsString], strict_safe: StrictSafe) -> ExitCode {
    let text = match strings("ffmpeg", args) {
        Ok(text) => text,
        Err(code) => return code,
    };
    let time = match ffmpeg::encode_limit() {
        Ok(time) => time,
        Err(failure) => {
            return finish_ffmpeg(&text, strict_safe, None, Err(Stop::Failed(failure)));
        }
    };
    match ffmpeg::native_h264::run(&text, strict_safe, time.clone()) {
        Ok(Some(_)) => ExitCode::SUCCESS,
        Ok(None) | Err(Stop::Refused(Refusal::NotNative(_))) => run_ffmpeg_with(
            &text,
            strict_safe,
            Some(ffmpeg::native_h264::EncodeAttempt { native: None, time }),
        ),
        Err(error) => finish_ffmpeg(&text, strict_safe, None, Err(error)),
    }
}

/// `coreav --native-opus-encoder ffmpeg`.
#[cfg(feature = "native-opus-encoder")]
pub fn run_ffmpeg_native_opus(args: &[OsString], strict_safe: StrictSafe) -> ExitCode {
    let text = match strings("ffmpeg", args) {
        Ok(text) => text,
        Err(code) => return code,
    };
    match ffmpeg::run_native_opus(&text, strict_safe) {
        Some(result) => finish_ffmpeg(&text, strict_safe, None, result),
        None => run_ffmpeg(args, strict_safe),
    }
}

pub(super) struct EncodedInput {
    path: std::path::PathBuf,
    file: Option<std::fs::File>,
}

impl EncodedInput {
    fn read() -> std::io::Result<Self> {
        Self::create()?
            .unnamed()?
            .filled_from(&mut Stdin::lock(), 1_073_741_824)
    }

    fn create() -> std::io::Result<Self> {
        let tag = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_nanos();
        for attempt in 0..32 {
            let path = std::env::temp_dir().join(format!(
                "coreav-encoded-stdin-{}-{tag}-{attempt}",
                std::process::id()
            ));
            match Self::open_new(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::other(
            "could not exclusively create encoded stdin file",
        ))
    }

    /// Opens a file that only this user can read and that did not exist.
    fn open_new(path: &Path) -> std::io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    /// Takes the file's name away where an open file can do without one, so
    /// that it goes with the process however that ends.
    fn unnamed(self) -> std::io::Result<Self> {
        #[cfg(unix)]
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        Ok(self)
    }

    #[cfg(test)]
    fn read_from(reader: &mut dyn Read, limit: u64) -> std::io::Result<Self> {
        Self::create()?.filled_from(reader, limit)
    }

    fn filled_from(self, reader: &mut dyn Read, limit: u64) -> std::io::Result<Self> {
        let mut input = self;
        let file = input
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("encoded stdin file is closed"))?;
        let mut bytes = [0u8; 65_536];
        let mut size = 0u64;
        loop {
            let count = match reader.read(&mut bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            size += count as u64;
            if size > limit {
                return Err(std::io::Error::other(
                    "encoded stdin exceeds the 1 GiB limit",
                ));
            }
            file.write_all(
                bytes
                    .get(..count)
                    .ok_or_else(|| std::io::Error::other("encoded stdin read buffer"))?,
            )?;
        }
        file.rewind()?;
        Ok(input)
    }

    fn into_replay(self) -> std::io::Result<(std::fs::File, Self)> {
        let mut input = self.unnamed()?;
        let file = input
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("encoded stdin file is closed"))?;
        file.rewind()?;
        let replay = file.try_clone()?;
        Ok((replay, input))
    }
}

impl Drop for EncodedInput {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(feature = "input-capture")]
pub fn run_ffmpeg_captured(args: &[OsString], strict_safe: StrictSafe, target: &Path) -> ExitCode {
    let args = match strings("ffmpeg", args) {
        Ok(args) => args,
        Err(code) => return code,
    };
    match ffmpeg::run_captured(&args, strict_safe, target) {
        Ok(_) => ExitCode::SUCCESS,
        Err(Stop::Refused(Refusal::Usage(text))) => {
            message("ffmpeg", &text);
            ExitCode::from(EXIT_USAGE)
        }
        Err(Stop::Refused(_) | Stop::Consumed(..) | Stop::Interrupted) => {
            message(
                "ffmpeg",
                "input capture requires a supported native AAC encode",
            );
            ExitCode::from(EXIT_UNSUPPORTED)
        }
        Err(Stop::Failed(failure)) => {
            message("ffmpeg", &failure.to_json().to_string());
            ExitCode::from(if failure.is_io() {
                EXIT_IO
            } else {
                EXIT_REJECTED
            })
        }
    }
}

/// A tool's usage text on standard output, for `-h` and `--help`.
fn print_usage(text: &str) -> ExitCode {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => super::write_error(&error),
    }
}

/// The value of the first `-i`, to name the input in a message.
fn args_input(args: &[String]) -> &str {
    args.iter()
        .position(|a| a == "-i")
        .and_then(|i| args.get(i + 1))
        .map_or("", String::as_str)
}

/// `coreav ffprobe` with `ffprobe`'s arguments, in `coreav --strict-safe`'s
/// mode or not.
pub fn run_ffprobe(args: &[OsString], strict_safe: StrictSafe) -> ExitCode {
    let args = match strings("ffprobe", args) {
        Ok(args) => args,
        Err(code) => return code,
    };
    let options = match ffprobe::args::parse(&args) {
        Ok(options) => options,
        Err(ProbeRefusal::Help) => return print_usage(ffprobe::USAGE),
        Err(ProbeRefusal::Unsupported(refusal)) => {
            return fallback_cmd::refuse(Tool::Ffprobe, &args, refusal, strict_safe);
        }
        Err(ProbeRefusal::Usage(text)) => {
            message("ffprobe", &text);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if ffmpeg::args::stdin(&options.input) {
        return probe_stdin::run(&args, &options, strict_safe);
    }
    #[cfg(not(feature = "net"))]
    if options.input.starts_with("http://") || options.input.starts_with("https://") {
        message(
            "ffprobe",
            "this build has no network; URL inputs are not supported",
        );
        return ExitCode::from(EXIT_USAGE);
    }
    if !options.sections {
        return run_summary(Tool::Ffprobe, &args, &[options], strict_safe);
    }
    let input = options.input.clone();
    let result = if coreav_cli::remote_url(&input) {
        remote(&input, &options)
    } else {
        local(&input, &options)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Outcome::Write(error)) => super::write_error(&error),
        // A command the file shows to need what is not implemented.
        Err(Outcome::Read(Failure::Unsupported(text))) => {
            let refusal = NotNative::property("what the input needs", text);
            fallback_cmd::refuse(Tool::Ffprobe, &args, refusal, strict_safe)
        }
        Err(Outcome::Read(failure)) if options.force.is_none() && failure.is_unrecognized() => {
            let refusal = NotNative::property(
                fallback::UNREAD_INPUT,
                format!("{input}: {} is not supported", fallback::UNREAD_INPUT),
            );
            fallback_cmd::refuse(Tool::Ffprobe, &args, refusal, strict_safe)
        }
        Err(Outcome::Read(failure)) => {
            let (code, text) = describe(&failure);
            if options.show_error {
                let mut out = std::io::stdout().lock();
                if let Err(Failure::Io(kind)) = ffprobe::emit_error(&options, code, &text, &mut out)
                {
                    return super::write_error(&kind.into());
                }
            }
            message("ffprobe", &format!("{input}: {text}"));
            ExitCode::from(if failure.is_io() {
                EXIT_IO
            } else {
                EXIT_REJECTED
            })
        }
    }
}

fn run_summary(
    tool: Tool,
    args: &[String],
    inputs: &[ffprobe::args::Options],
    strict_safe: StrictSafe,
) -> ExitCode {
    let mut bytes = Vec::new();
    let mut errors_visible = true;
    for (index, options) in inputs.iter().enumerate() {
        let level = match ffprobe::args::summary_level(&options.diagnostic_level) {
            Ok(level) => level,
            Err(refusal) => return fallback_cmd::refuse(tool, args, refusal, strict_safe),
        };
        errors_visible = level >= 16;
        let input = &options.input;
        let result = if coreav_cli::remote_url(input) {
            summary_remote(input, options, index)
        } else {
            summary_local(input, options, index)
        };
        match result {
            Ok(output) => {
                if level >= 32 {
                    bytes.extend(output.summary);
                }
                if tool == Tool::Ffprobe && level >= 24 {
                    bytes.extend(output.warnings);
                }
            }
            Err(failure) => {
                let text = match failure {
                    Failure::Unsupported(text) => text,
                    _ => "native input analysis did not complete".to_owned(),
                };
                return fallback_cmd::refuse(
                    tool,
                    args,
                    NotNative::property(
                        "input summary",
                        format!("input cannot be summarized natively: {text}"),
                    ),
                    strict_safe,
                );
            }
        }
    }
    if tool == Tool::Ffmpeg && errors_visible {
        bytes.extend_from_slice(b"At least one output file must be specified\n");
    }
    let mut stderr = std::io::stderr().lock();
    if let Err(error) = stderr.write_all(&bytes).and_then(|()| stderr.flush()) {
        return super::write_error(&error);
    }
    if tool == Tool::Ffmpeg {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn local_path(input: &str) -> &Path {
    Path::new(input.strip_prefix("file:").unwrap_or(input))
}

/// The local file `input` and its size. What can be read only once, such as a
/// named pipe, is refused before it is opened: the fallback has to read it.
fn open_local(input: &str, options: &ffprobe::args::Options) -> Result<(FileSource, u64), Failure> {
    let path = local_path(input);
    let found = std::fs::metadata(path).map_err(|error| {
        if options.force.is_none()
            && error.kind() == std::io::ErrorKind::NotFound
            && fallback::numbered_images(&path.to_string_lossy())
        {
            return Failure::Unsupported("a sequence of images is not supported".to_owned());
        }
        Failure::io(error)
    })?;
    if !found.is_file() && !found.is_dir() {
        return Err(Failure::Unsupported(
            "an input that is not a regular file is not supported".to_owned(),
        ));
    }
    let file = FileSource::open(path).map_err(Failure::library)?;
    Ok((file, found.len()))
}

fn summary_local(
    input: &str,
    options: &ffprobe::args::Options,
    index: usize,
) -> Result<SummaryOutput, Failure> {
    let (mut source, size) = open_local(input, options)?;
    summary_source(&mut source, size, input, options, index)
}

fn summary_source<S: Source>(
    source: &mut S,
    size: u64,
    name: &str,
    options: &ffprobe::args::Options,
    index: usize,
) -> Result<SummaryOutput, Failure> {
    let mut checked = SummarySource {
        inner: source,
        failed: false,
    };
    let probed = ffprobe::probe_summary(&mut checked, size, name, options.force)?;
    let output = summarize(probed, name, index)?;
    if checked.failed {
        return Err(Failure::Unsupported(
            "input analysis encountered an incomplete read".to_owned(),
        ));
    }
    Ok(output)
}

fn summarize(
    mut probed: ffprobe::Probed<'_>,
    name: &str,
    index: usize,
) -> Result<SummaryOutput, Failure> {
    match probed.report.summary {
        ffprobe::SummaryEvidence::Complete { .. } => {}
        ffprobe::SummaryEvidence::Unsupported(reason) => {
            return Err(Failure::Unsupported(reason.to_owned()));
        }
        ffprobe::SummaryEvidence::Unverified => {
            return Err(Failure::Unsupported(
                "this input's summary has not been qualified".to_owned(),
            ));
        }
    }
    probed.report.state_opus_rate();
    let rendered = ffprobe::summary::render(&probed.report, index, name)?;
    let warnings = ffprobe::summary::warnings(&probed.report)?;
    Ok(SummaryOutput {
        summary: rendered,
        warnings,
    })
}

struct SummaryOutput {
    summary: Vec<u8>,
    warnings: Vec<u8>,
}

struct SummarySource<'a, S> {
    inner: &'a mut S,
    failed: bool,
}

impl<S: Source> Source for SummarySource<'_, S> {
    fn len(&mut self) -> Result<u64, coreav_isobmff::Error> {
        let result = self.inner.len();
        self.failed |= result.is_err();
        result
    }

    fn read_exact_at(
        &mut self,
        offset: u64,
        bytes: &mut [u8],
    ) -> Result<(), coreav_isobmff::Error> {
        let result = self.inner.read_exact_at(offset, bytes);
        self.failed |= result.is_err();
        result
    }
}

#[cfg(feature = "net")]
fn summary_remote(
    input: &str,
    options: &ffprobe::args::Options,
    index: usize,
) -> Result<SummaryOutput, Failure> {
    let mut source = coreav_cli::remote::open(input, &coreav_cli::remote::Options::from_env())?;
    let size = source.len_known();
    summary_source(&mut source, size, input, options, index).map_err(|f| source.explain(f))
}

#[cfg(not(feature = "net"))]
fn summary_remote(
    _input: &str,
    _options: &ffprobe::args::Options,
    _index: usize,
) -> Result<SummaryOutput, Failure> {
    Err(Failure::Unsupported(
        "this build does not read remote inputs".to_owned(),
    ))
}

enum Outcome {
    /// The input could not be read or was rejected.
    Read(Failure),
    /// Standard output could not be written.
    Write(std::io::Error),
}

/// The error code and message `ffprobe` reports for a failure like this
/// one, as `-show_error` prints them.
fn describe(failure: &Failure) -> (i64, String) {
    match failure {
        Failure::Io(std::io::ErrorKind::NotFound)
        | Failure::Library(coreav_isobmff::Error::Io(std::io::ErrorKind::NotFound)) => {
            (-2, "No such file or directory".to_owned())
        }
        Failure::Io(std::io::ErrorKind::PermissionDenied) => (-13, "Permission denied".to_owned()),
        Failure::Remote(reason) => (-5, reason.clone()),
        other if other.is_io() => (-5, "Input/output error".to_owned()),
        _ => (
            -1_094_995_529,
            "Invalid data found when processing input".to_owned(),
        ),
    }
}

fn local(input: &str, options: &ffprobe::args::Options) -> Result<(), Outcome> {
    let (file, size) = open_local(input, options).map_err(Outcome::Read)?;
    run(file, size, input, options)
}

#[cfg(feature = "net")]
fn remote(input: &str, options: &ffprobe::args::Options) -> Result<(), Outcome> {
    let mut source = coreav_cli::remote::open(input, &coreav_cli::remote::Options::from_env())
        .map_err(Outcome::Read)?;
    let size = source.len_known();
    let result = run(&mut source, size, input, options);
    match result {
        Err(Outcome::Read(failure)) => Err(Outcome::Read(source.explain(failure))),
        other => other,
    }
}

#[cfg(not(feature = "net"))]
fn remote(_input: &str, _options: &ffprobe::args::Options) -> Result<(), Outcome> {
    Err(Outcome::Read(Failure::Unsupported(
        "this build of coreav reads local files only, not URLs".to_owned(),
    )))
}

fn run<S: Source>(
    source: S,
    size: u64,
    name: &str,
    options: &ffprobe::args::Options,
) -> Result<(), Outcome> {
    let mut source = BufferedSource::new(source);
    let long = ffprobe::probe_limited(
        &mut source,
        size,
        name,
        options.force,
        &ffprobe::large_tags(),
    );
    let mut probed = if long
        .as_ref()
        .is_ok_and(|long| !long.report.long_tags_differ)
    {
        long
    } else {
        drop(long);
        ffprobe::probe(&mut source, size, name, options.force)
    }
    .map_err(|failure| {
        Outcome::Read(if ffprobe::element_too_large(&failure) {
            Failure::Unsupported(
                "a Matroska element over the size limit, such as a long title, is not supported"
                    .to_owned(),
            )
        } else {
            failure
        })
    })?;
    if probed.report.format.iter().any(|(key, value)| {
        *key == "format_name" && matches!(value, Value::Str(kind) if kind == "mpegts")
    }) && probed.report.streams.iter().any(|stream| {
        stream.kind == ffprobe::StreamKind::Data
            && stream.entries.iter().any(|(key, value)| {
                *key == "codec_name" && matches!(value, Value::Str(codec) if codec == "bin_data")
            })
    }) {
        return Err(Outcome::Read(Failure::Unsupported(
            "ffprobe compatibility for unidentified private MPEG-TS streams is not supported"
                .to_owned(),
        )));
    }
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::with_capacity(1 << 16, stdout.lock());
    match ffprobe::emit(options, &mut probed, &mut out) {
        Ok(()) => Ok(()),
        Err(Failure::Io(kind)) => Err(Outcome::Write(kind.into())),
        Err(other) => Err(Outcome::Read(other)),
    }
}

#[cfg(test)]
mod encoded_input_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn owned_names() -> std::collections::BTreeSet<std::path::PathBuf> {
        let prefix = format!("coreav-encoded-stdin-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect()
    }

    #[test]
    fn the_input_file_is_new_and_can_lose_its_name() {
        let path = std::env::temp_dir().join(format!("coreav-unnamed-{}", std::process::id()));
        let file = Some(EncodedInput::open_new(&path).unwrap());
        assert_eq!(
            EncodedInput::open_new(&path).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        let input = EncodedInput { path, file };
        let mut input = input.unnamed().unwrap();
        assert_eq!(input.path.exists(), cfg!(not(unix)));
        input.file.as_mut().unwrap().write_all(b"kept").unwrap();
        let (mut replay, _owner) = input.into_replay().unwrap();
        let mut bytes = Vec::new();
        replay.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"kept");
    }

    #[test]
    fn acquisition_limit_read_failure_replay_and_cleanup_share_one_owner() {
        let before = owned_names();
        let input = EncodedInput::read_from(&mut std::io::Cursor::new(b"12345678"), 8).unwrap();
        let path = input.path.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (mut replay, owner) = input.into_replay().unwrap();
        #[cfg(unix)]
        assert!(!path.exists());
        let mut bytes = Vec::new();
        replay.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"12345678");
        drop(replay);
        drop(owner);
        assert!(!path.exists());
        assert!(EncodedInput::read_from(&mut std::io::Cursor::new(b"123456789"), 8).is_err());
        struct Failed;
        impl Read for Failed {
            fn read(&mut self, _bytes: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read failed"))
            }
        }
        assert!(EncodedInput::read_from(&mut Failed, 8).is_err());
        assert_eq!(owned_names(), before);
    }
}
