//! `coreav ffprobe` of media on standard input
//! (`docs/design/ffprobe-stdin-json.md`): the input is spooled only as far
//! as the probe needs it, and whatever is not qualified goes to the fallback
//! with every byte read so far.

use std::io::{Read, Seek, SeekFrom, Write};
use std::process::ExitCode;

use coreav_cli::error::Failure;
use coreav_cli::fallback::{NotNative, Tool};
use coreav_cli::ffprobe::args::Options;
use coreav_cli::ffprobe::{self, Reach};
use coreav_cli::stdin::Stdin;
use coreav_cli::strict_safe::StrictSafe;
use coreav_isobmff::{BoxHeader, Error, Limits, MAX_HEADER_LEN, Parsed, Source, parse_box_header};

use super::{EXIT_IO, EncodedInput, SummarySource, fallback_cmd, message, summarize};

/// The most of standard input kept on disk.
const SPOOL_LIMIT: u64 = 1 << 30;

/// Below this size a file with its movie box first is read to its end for
/// the complete JSON document.
const SHORT: u64 = 1 << 20;

pub(super) fn run(args: &[String], options: &Options, strict_safe: StrictSafe) -> ExitCode {
    let refuse = || fallback_cmd::refuse(Tool::Ffprobe, args, refusal(), strict_safe);
    if options.input == "-" {
        #[cfg(unix)]
        match seekable() {
            Ok(Some(mut source)) => {
                let size = source.len().unwrap_or(0);
                return match render(&mut source, size, options, Reach::Held, None) {
                    Ok(output) => print(&output),
                    Err(failure) if failure.is_io() => {
                        message("ffprobe", "could not read standard input");
                        ExitCode::from(EXIT_IO)
                    }
                    Err(_) => match descriptor().and_then(|mut file| file.rewind()) {
                        Ok(()) => refuse(),
                        Err(error) => unread(&error),
                    },
                };
            }
            Ok(None) => {}
            Err(_) => return refuse(),
        }
        #[cfg(not(unix))]
        return refuse();
    }
    let Ok(input) = EncodedInput::create().and_then(EncodedInput::unnamed) else {
        return refuse();
    };
    let mut stream = Stream::new(Stdin::lock(), input, SPOOL_LIMIT);
    let rendered = native(&mut stream, options);
    if let Some(error) = &stream.failed {
        return unread(error);
    }
    match rendered {
        Ok(output) => print(&output),
        Err(_) => stream.hand_over(args, options, strict_safe),
    }
}

fn refusal() -> NotNative {
    NotNative::property(
        "standard input facts",
        "standard input is not an MP4 file whose layout is qualified for native probing",
    )
}

fn unread(error: &std::io::Error) -> ExitCode {
    message(
        "ffprobe",
        &format!("could not acquire encoded stdin: {error}"),
    );
    ExitCode::from(EXIT_IO)
}

/// Standard input as a file, when it is one and has not been read from:
/// `ffprobe` seeks in it under the name `-`, and only under that name.
#[cfg(unix)]
fn seekable() -> std::io::Result<Option<coreav_isobmff::FileSource>> {
    let mut file = descriptor()?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    if file.stream_position()? != 0 {
        return Err(std::io::Error::other("standard input is partly read"));
    }
    coreav_isobmff::FileSource::from_file(file)
        .map(Some)
        .map_err(|_| std::io::Error::other("standard input cannot be read in place"))
}

#[cfg(unix)]
fn descriptor() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsFd;
    Ok(std::fs::File::from(
        std::io::stdin().as_fd().try_clone_to_owned()?,
    ))
}

enum Output {
    Sections {
        bytes: Vec<u8>,
        /// What `ffprobe` reports as an error beside them.
        error: String,
    },
    Summary(Vec<u8>),
}

fn print(output: &Output) -> ExitCode {
    let written = match output {
        Output::Sections { bytes, error } => {
            let _ = std::io::stderr().write_all(error.as_bytes());
            let mut out = std::io::stdout().lock();
            out.write_all(bytes).and_then(|()| out.flush())
        }
        Output::Summary(bytes) => {
            let mut out = std::io::stderr().lock();
            out.write_all(bytes).and_then(|()| out.flush())
        }
    };
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => super::super::write_error(&error),
    }
}

/// Standard input, copied to a private file as it is read.
struct Stream<R> {
    reader: R,
    input: EncodedInput,
    /// How much of it the file holds.
    len: u64,
    limit: u64,
    /// What was read after that and could not be stored.
    unstored: Vec<u8>,
    ended: bool,
    failed: Option<std::io::Error>,
}

impl<R: Read> Stream<R> {
    fn new(reader: R, input: EncodedInput, limit: u64) -> Self {
        Self {
            reader,
            input,
            len: 0,
            limit,
            unstored: Vec::new(),
            ended: false,
            failed: None,
        }
    }

    /// Reads until the file holds the input up to `end`; whether it does.
    fn fill(&mut self, end: u64) -> bool {
        let mut buffer = [0u8; 65_536];
        while self.len < end {
            if end > self.limit || self.ended || self.failed.is_some() || !self.unstored.is_empty()
            {
                return false;
            }
            let count = match self.reader.read(&mut buffer) {
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.failed = Some(error);
                    return false;
                }
            };
            let bytes = buffer.get(..count).unwrap_or_default();
            if bytes.is_empty() {
                self.ended = true;
            } else if self.store(bytes).is_ok() {
                self.len += bytes.len() as u64;
            } else {
                self.unstored = bytes.to_vec();
            }
        }
        true
    }

    fn store(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.len + bytes.len() as u64 > self.limit {
            return Err(std::io::Error::other("the standard input limit"));
        }
        let at = self.len;
        let file = self.file()?;
        file.seek(SeekFrom::Start(at))?;
        file.write_all(bytes)
    }

    fn file(&mut self) -> std::io::Result<&mut std::fs::File> {
        self.input
            .file
            .as_mut()
            .ok_or_else(|| std::io::Error::other("the standard input file is closed"))
    }

    /// Runs the fallback on the whole input. A file in the pipe's place would
    /// be seekable under the name `-`, so that name gets a pipe again.
    fn hand_over(self, args: &[String], options: &Options, strict_safe: StrictSafe) -> ExitCode {
        let Self {
            reader,
            input,
            len,
            unstored,
            ended,
            ..
        } = self;
        // The relay locks standard input again, from its own thread.
        drop(reader);
        let whole = ended && unstored.is_empty() && options.input != "-";
        let (file, input) = match input.into_replay() {
            Ok(replay) => replay,
            Err(error) => {
                message(
                    "ffprobe",
                    &format!("could not replay encoded stdin: {error}"),
                );
                return ExitCode::from(EXIT_IO);
            }
        };
        if whole {
            return fallback_cmd::refuse_with_input(
                Tool::Ffprobe,
                args,
                refusal(),
                strict_safe,
                file,
                input,
            );
        }
        let prefix = file.take(len).chain(std::io::Cursor::new(unstored));
        fallback_cmd::refuse_with_prefix(
            Tool::Ffprobe,
            args,
            refusal(),
            strict_safe,
            Box::new(prefix),
            input,
        )
    }
}

/// The part of standard input a probe reads, as if it were the whole file.
struct Extent<'a, R> {
    stream: &'a mut Stream<R>,
    size: u64,
}

impl<R: Read> Source for Extent<'_, R> {
    fn len(&mut self) -> Result<u64, Error> {
        Ok(self.size)
    }

    fn read_exact_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= self.size)
            .ok_or(Error::Truncated { offset })?;
        if !self.stream.fill(end) {
            return Err(Error::Io(std::io::ErrorKind::UnexpectedEof));
        }
        let file = self.stream.file()?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(bytes)?;
        Ok(())
    }
}

fn unsupported() -> Failure {
    Failure::Unsupported("unqualified stdin layout or exhausted staging limit".to_owned())
}

fn native<R: Read>(stream: &mut Stream<R>, options: &Options) -> Result<Output, Failure> {
    let dash = options.input == "-";
    let whole = !dash && options.complete_json();
    let Layout { reach, size } =
        layout(stream, &Limits::default(), whole).ok_or_else(unsupported)?;
    if reach == Reach::Tables && !options.sections {
        return Err(unsupported());
    }
    let mut extent = Extent { stream, size };
    render(&mut extent, size, options, reach, Some(dash.then_some(0)))
}

/// An MP4 file on standard input.
#[derive(Debug, PartialEq, Eq)]
struct Layout {
    reach: Reach,
    /// Where what `ffprobe` reads of the file ends at most.
    size: u64,
}

/// How the MP4 file on `stream` is laid out, from its top-level boxes;
/// `None` for anything else. `whole` reads a short file to its end.
fn layout<R: Read>(stream: &mut Stream<R>, limits: &Limits, whole: bool) -> Option<Layout> {
    let (mut movie, mut media) = (false, false);
    let mut at = 0u64;
    for _ in 0..limits.max_top_level_boxes {
        let Some(header) = header(stream, at)? else {
            return (movie && media).then_some(Layout {
                reach: Reach::Whole,
                size: at,
            });
        };
        let end = header.end();
        match &header.kind.0 {
            b"moov" if !movie && header.size <= limits.max_table_bytes => {
                movie = true;
                if media {
                    let reach = if end <= ffprobe::ALWAYS_HELD {
                        Reach::Held
                    } else {
                        Reach::Tables
                    };
                    return stream.fill(end).then_some(Layout { reach, size: end });
                }
            }
            b"mdat" => {
                if movie && !media && (!whole || end >= SHORT) {
                    let reach = if end <= ffprobe::ALWAYS_HELD && stream.fill(end) {
                        Reach::Held
                    } else {
                        Reach::Forward
                    };
                    return (end < u64::MAX).then_some(Layout { reach, size: end });
                }
                media = true;
            }
            b"ftyp" | b"free" | b"skip" | b"wide" => {}
            _ => return None,
        }
        if movie && media && end >= SHORT || !stream.fill(end) {
            return None;
        }
        at = end;
    }
    None
}

/// The box header at `at`, read no further than it goes; `Some(None)` where
/// the input ends instead.
fn header<R: Read>(stream: &mut Stream<R>, at: u64) -> Option<Option<BoxHeader>> {
    let mut bytes = [0u8; MAX_HEADER_LEN];
    let mut count = 8;
    loop {
        if !stream.fill(at.checked_add(count as u64)?) {
            return (stream.ended && stream.len == at).then_some(None);
        }
        let read = bytes.get_mut(..count)?;
        let file = stream.file().ok()?;
        file.seek(SeekFrom::Start(at)).ok()?;
        file.read_exact(read).ok()?;
        match parse_box_header(read, at, u64::MAX - at).ok()? {
            Parsed::Done(header) => return Some(Some(header)),
            Parsed::NeedMore(more) if more > count => count = more,
            Parsed::NeedMore(_) => return None,
        }
    }
}

/// The command's output, `stated` being the size `ffprobe` knows of an input
/// it cannot seek in.
fn render<S: Source>(
    source: &mut S,
    size: u64,
    options: &Options,
    reach: Reach,
    stated: Option<Option<i64>>,
) -> Result<Output, Failure> {
    let name = if options.input == "-" {
        "fd:"
    } else {
        &options.input
    };
    let limits = ffprobe::large_tags();
    let mut checked = SummarySource {
        inner: source,
        failed: false,
    };
    let force = options.force;
    let mut probed = 'read: {
        if options.sections {
            let long =
                ffprobe::probe_reached(&mut checked, size, name, force, &limits, reach, false);
            if long
                .as_ref()
                .is_ok_and(|long| !long.report.long_tags_differ)
            {
                break 'read long?;
            }
        }
        let summary = !options.sections;
        ffprobe::probe_reached(
            &mut checked,
            size,
            name,
            force,
            &Limits::default(),
            reach,
            summary,
        )?
    };
    if let Some(stated) = stated {
        probed.report.unseekable(stated);
    }
    let level =
        ffprobe::args::summary_level(&options.diagnostic_level).map_err(|_| unsupported())?;
    if options.sections {
        let error = match probed.report.unreached {
            Some((stream, offset)) if level >= 16 => format!(
                "[mov,mp4,m4a,3gp,3g2,mj2] stream {stream}, offset {offset:#x}: partial file\n"
            ),
            _ => String::new(),
        };
        // A Matroska tag in its default language has two names, and JSON and
        // XML write a byte of its text as up to six.
        let limit = limits.max_retained_bytes + 2 * 6 * limits.max_large_tag_bytes;
        let mut output = Staged {
            bytes: Vec::new(),
            limit: usize::try_from(limit).map_err(|_| unsupported())?,
            full: false,
        };
        let emitted = ffprobe::emit(options, &mut probed, &mut output);
        if output.full {
            return Err(unsupported());
        }
        emitted?;
        return Ok(Output::Sections {
            bytes: output.bytes,
            error,
        });
    }
    let summary = summarize(probed, name, 0)?;
    if checked.failed {
        return Err(unsupported());
    }
    let mut bytes = Vec::new();
    if level >= 32 {
        bytes.extend(summary.summary);
    }
    if level >= 24 {
        bytes.extend(summary.warnings);
    }
    Ok(Output::Summary(bytes))
}

struct Staged {
    bytes: Vec<u8>,
    limit: usize,
    /// The output passed `limit`.
    full: bool,
}

impl Write for Staged {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let end = self.bytes.len().saturating_add(bytes.len());
        if end > self.limit {
            self.full = true;
            return Err(std::io::Error::other("structured stdin staging limit"));
        }
        self.bytes
            .try_reserve(end - self.bytes.len())
            .map_err(std::io::Error::other)?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]

    use super::*;

    fn atom(kind: &[u8; 4], payload: usize) -> Vec<u8> {
        let size = u32::try_from(payload + 8).unwrap();
        [size.to_be_bytes().as_slice(), kind, &vec![0; payload]].concat()
    }

    fn stream<R: Read>(reader: R, limit: u64) -> Stream<R> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("coreav-layout-{}-{n}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let input = EncodedInput {
            path,
            file: Some(file),
        };
        Stream::new(reader, input, limit)
    }

    /// Input that must not be read past its last byte.
    struct Open<'a>(&'a [u8]);

    impl Read for Open<'_> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            assert!(!self.0.is_empty(), "the probe waited for more input");
            self.0.read(bytes)
        }
    }

    fn found(parts: &[Vec<u8>], whole: bool) -> Option<(Reach, u64)> {
        let bytes = parts.concat();
        let mut stream = stream(bytes.as_slice(), SPOOL_LIMIT);
        seen(layout(&mut stream, &Limits::default(), whole))
    }

    fn seen(layout: Option<Layout>) -> Option<(Reach, u64)> {
        layout.map(|layout| (layout.reach, layout.size))
    }

    #[test]
    fn a_layout_names_the_samples_the_probe_reaches() {
        let (ftyp, moov, mdat) = (atom(b"ftyp", 8), atom(b"moov", 100), atom(b"mdat", 500));
        let gap = atom(b"free", 65_536);
        let longer = atom(b"mdat", 40_000);
        let long = atom(b"mdat", 7_000_000);
        let moof = atom(b"moof", 8);
        let any = |size| Some((Reach::Whole, size));
        let held = |size| Some((Reach::Held, size));
        let forward = |size| Some((Reach::Forward, size));
        for (parts, whole, first) in [
            (
                vec![ftyp.clone(), moov.clone(), mdat.clone()],
                any(632),
                held(632),
            ),
            (
                vec![moov.clone(), longer.clone()],
                any(40_116),
                forward(40_116),
            ),
            (
                vec![moov.clone(), long.clone()],
                forward(7_000_116),
                forward(7_000_116),
            ),
            (
                vec![moov.clone(), mdat.clone(), mdat.clone()],
                any(1_124),
                held(616),
            ),
            (vec![moov.clone(), mdat[..400].to_vec()], None, forward(616)),
            (vec![moov.clone(), moof, mdat.clone()], None, None),
            (
                vec![moov.clone(), mdat.clone(), atom(b"uuid", 40)],
                None,
                held(616),
            ),
            (vec![moov.clone(), moov.clone(), mdat.clone()], None, None),
            (vec![moov.clone()], None, None),
        ] {
            assert_eq!(found(&parts, true), whole);
            assert_eq!(found(&parts, false), first);
        }
        for (parts, expected) in [
            (vec![ftyp.clone(), mdat.clone(), moov.clone()], held(632)),
            (
                vec![mdat.clone(), gap, moov.clone()],
                Some((Reach::Tables, 66_160)),
            ),
            (vec![mdat.clone(), moov[..50].to_vec()], None),
            (vec![mdat.clone()], None),
            (vec![], None),
        ] {
            for whole in [true, false] {
                assert_eq!(found(&parts, whole), expected);
            }
        }
        let bytes = [ftyp, moov, mdat].concat();
        for limits in [
            Limits {
                max_top_level_boxes: 2,
                ..Limits::default()
            },
            Limits {
                max_table_bytes: 107,
                ..Limits::default()
            },
        ] {
            let mut stream = stream(bytes.as_slice(), SPOOL_LIMIT);
            assert_eq!(layout(&mut stream, &limits, true), None);
        }
    }

    #[test]
    fn a_live_input_is_read_only_as_far_as_it_decides() {
        let (moov, mdat) = (atom(b"moov", 100), atom(b"mdat", 500));
        let limits = Limits::default();
        let open = |bytes: &[u8], whole| {
            seen(layout(
                &mut stream(Open(bytes), SPOOL_LIMIT),
                &limits,
                whole,
            ))
        };
        let late = [mdat.clone(), moov.clone()].concat();
        assert_eq!(open(&late, true), Some((Reach::Held, 616)));
        let early = [moov.clone(), mdat].concat();
        assert_eq!(open(&early, false), Some((Reach::Held, 616)));
        assert_eq!(open(b"not media", true), None);
        let declared = |size: u32| [size.to_be_bytes().as_slice(), b"mdat"].concat();
        assert_eq!(open(&declared(u32::MAX), true), None);
        let endless = [moov, declared(u32::MAX)].concat();
        for whole in [true, false] {
            assert_eq!(open(&endless, whole), Some((Reach::Forward, 4_294_967_403)));
        }
    }

    #[test]
    fn input_may_arrive_byte_by_byte() {
        struct Bytes<'a>(&'a [u8]);
        impl Read for Bytes<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
                let count = bytes.len().min(1);
                self.0.read(&mut bytes[..count])
            }
        }
        let bytes = [atom(b"moov", 100), atom(b"mdat", 500)].concat();
        let mut slow = stream(Bytes(&bytes), SPOOL_LIMIT);
        assert_eq!(
            seen(layout(&mut slow, &Limits::default(), true)),
            Some((Reach::Whole, 616))
        );
        let mut stored = vec![0; bytes.len()];
        let file = slow.file().unwrap();
        file.rewind().unwrap();
        file.read_exact(&mut stored).unwrap();
        assert_eq!(stored, bytes);
    }

    #[test]
    fn a_full_spool_keeps_every_byte_for_the_fallback() {
        let bytes: Vec<u8> = (0..200_000u32).flat_map(u32::to_be_bytes).collect();
        for limit in [0, 1, 65_536, 100_000, 700_000] {
            let mut full = stream(bytes.as_slice(), limit);
            full.fill(limit);
            assert!(!full.fill(800_000));
            assert!(full.len <= limit && full.failed.is_none());
            let len = full.len;
            let mut rest = full.reader;
            let (file, _input) = full.input.into_replay().unwrap();
            let mut replayed = Vec::new();
            file.take(len)
                .chain(full.unstored.as_slice())
                .chain(&mut rest)
                .read_to_end(&mut replayed)
                .unwrap();
            assert_eq!(replayed, bytes);
        }
    }

    #[test]
    fn staging_limit_fails_without_committing_a_partial_chunk() {
        let mut output = Staged {
            bytes: Vec::new(),
            limit: 8,
            full: false,
        };
        output.write_all(b"12345678").unwrap();
        assert!(output.write_all(b"9").is_err() && output.full);
        assert_eq!(output.bytes, b"12345678");
        assert!(output.flush().is_ok());
    }
}
