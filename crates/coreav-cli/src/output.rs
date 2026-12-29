//! What the commands that write a file share: the
//! failure of a write with the exit code it maps to, the checks on the
//! output path, and writing to a temporary file that replaces the output
//! only once complete.

use crate::error::Failure;
use coreav_isobmff_write::ExtractError;
use serde_json::{Value, json};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

/// Standard output for media bytes (an output written to `-`), buffered.
///
/// `std::io::Stdout` is line-buffered whatever it is connected to: every
/// write runs `memrchr` for a newline over the whole buffer, and a 0x0a
/// byte in the media flushes there. So the media go through a `File` on a
/// duplicate of the standard output descriptor (Unix) or handle (Windows),
/// which the standard library opens without `unsafe`. Where there is no
/// descriptor to duplicate (WASI, or a Windows process without a standard
/// output handle) the media go through `Stdout` as before. Rust's own
/// buffer is flushed first, so that nothing written through `Stdout`
/// earlier comes after the media; the JSON documents, messages and `--help`
/// keep using `Stdout`. On Unix a write to a non-blocking descriptor waits
/// until the reader has made room.
///
/// The buffer is std's default 8 KiB, as for a file output: a larger one
/// would copy the sample runs that now go to the kernel straight from the
/// source's buffer (`docs/design/cli-stdout.md`).
pub fn media_stdout() -> BufWriter<Box<dyn Write + Send>> {
    let stdout = std::io::stdout();
    let _ = stdout.lock().flush();
    #[cfg(unix)]
    let duplicate = {
        use std::os::fd::AsFd;
        stdout
            .as_fd()
            .try_clone_to_owned()
            .map(|fd| Waiting(std::fs::File::from(fd)))
    };
    #[cfg(windows)]
    let duplicate = {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        if stdout.as_raw_handle().is_null() {
            Err(std::io::ErrorKind::Unsupported.into())
        } else {
            stdout
                .as_handle()
                .try_clone_to_owned()
                .map(std::fs::File::from)
        }
    };
    #[cfg(not(any(unix, windows)))]
    let duplicate: std::io::Result<std::fs::File> = Err(std::io::ErrorKind::Unsupported.into());
    let inner: Box<dyn Write + Send> = match duplicate {
        Ok(file) => Box::new(file),
        Err(_) => Box::new(stdout),
    };
    BufWriter::new(inner)
}

/// A file that takes every byte, also where another process has made its
/// descriptor non-blocking.
#[cfg(unix)]
struct Waiting(std::fs::File);

#[cfg(unix)]
impl Write for Waiting {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            match self.0.write(bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    crate::stdin::until_ready(&self.0, rustix::event::PollFlags::OUT, error)?;
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Why a write failed, with the exit code it maps to.
pub enum WriteFailure {
    /// The source was rejected or cannot be written as asked: exit 1.
    Rejected(Failure),
    /// The input could not be read, the output could not be written, or the
    /// source changed between passes: exit 3.
    Io(Value),
    /// An HLS index is malformed, or is not the source's: exit 1.
    Index(Value),
    /// A failure that carries its own `coreav.error/1` object (`coreav
    /// join`, whose errors name the input): exit 3 when `io`, else 1.
    Object {
        /// The `coreav.error/1` object.
        json: Value,
        /// Exit code 3 rather than 1.
        io: bool,
    },
}

impl WriteFailure {
    /// The `coreav.error/1` object.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Rejected(failure) => failure.to_json(),
            Self::Io(value) | Self::Index(value) | Self::Object { json: value, .. } => {
                value.clone()
            }
        }
    }

    /// Exit code 3 rather than 1.
    pub fn is_io(&self) -> bool {
        match self {
            Self::Rejected(failure) => failure.is_io(),
            Self::Io(_) => true,
            Self::Index(_) => false,
            Self::Object { io, .. } => *io,
        }
    }

    /// The source is damaged or cut short ([`Failure::is_damage`]).
    pub fn is_damage(&self) -> bool {
        matches!(self, Self::Rejected(failure) if failure.is_damage())
    }

    /// A time limit was reached ([`Failure::is_timeout`]).
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Rejected(failure) if failure.is_timeout())
    }

    /// Strict-safe mode's refusal: exit status 4.
    pub fn is_strict_safe(&self) -> bool {
        matches!(self, Self::Rejected(failure) if failure.is_strict_safe())
    }

    /// An output that could not be created, written or put in place.
    pub fn output(error: &std::io::Error) -> Self {
        Self::Io(io_object(&format!("write error: {}", error.kind())))
    }
}

impl From<ExtractError> for WriteFailure {
    fn from(error: ExtractError) -> Self {
        match error {
            ExtractError::Source(error) => Self::Rejected(Failure::library(error)),
            ExtractError::Write(kind) => Self::Io(io_object(&format!("write error: {kind}"))),
            ExtractError::SourceChanged => {
                Self::Io(io_object("the source changed while it was copied"))
            }
            ExtractError::InvalidIndex { reason } => Self::Index(json!({
                "schema": "coreav.error/1",
                "kind": "invalid_index",
                "limit": null,
                "offset": null,
                "message": format!("invalid HLS index: {reason}"),
            })),
        }
    }
}

impl From<coreav_isobmff::Error> for WriteFailure {
    fn from(error: coreav_isobmff::Error) -> Self {
        Self::Rejected(Failure::library(error))
    }
}

fn io_object(message: &str) -> Value {
    json!({
        "schema": "coreav.error/1",
        "kind": "io",
        "limit": null,
        "offset": null,
        "message": message,
    })
}

/// Why `output` may not be written: it names the input file, or it exists
/// and `force` is not set. The message is for a usage error (exit 2).
pub fn refuse(input: &Path, output: &Path, force: bool) -> Option<String> {
    refuse_output(Some(input), output, force)
}

/// [`refuse`], for an input that may not be a file.
pub(crate) fn refuse_output(input: Option<&Path>, output: &Path, force: bool) -> Option<String> {
    // A directory cannot be renamed onto: refused before any work, with
    // or without `--force`.
    if std::fs::symlink_metadata(output).is_ok_and(|m| m.is_dir()) {
        return Some(format!("{} is a directory", output.display()));
    }
    if let Some(message) = input.and_then(|input| input_alias(input, output)) {
        return Some(message);
    }
    if check_regular_file(output).is_err() {
        return Some(format!(
            "{} cannot be replaced atomically",
            output.display()
        ));
    }
    if !force && std::fs::symlink_metadata(output).is_ok() {
        return Some(format!(
            "{} exists; pass --force to overwrite it",
            output.display()
        ));
    }
    None
}

pub(crate) fn input_alias(input: &Path, output: &Path) -> Option<String> {
    same_file(input, output).then(|| {
        format!(
            "{} is the input file; write the output to another path",
            output.display()
        )
    })
}

pub(crate) fn check_regular_file(path: &Path) -> std::io::Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "output destination is not a regular file",
        ));
    }
    if metadata.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "output destination is not writable",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "output destination has multiple links",
            ));
        }
        rustix::fs::access(path, rustix::fs::Access::WRITE_OK).map_err(std::io::Error::from)?;
    }
    Ok(())
}

/// Whether two paths name the same existing file (the same path, a link to
/// it, or on Unix another hard link to it).
pub fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(x), Ok(y)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        if x == y {
            return true;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return x.dev() == y.dev() && x.ino() == y.ino();
        }
    }
    false
}

/// The longest file name, in bytes, that common file systems accept (255 on
/// ext4, APFS, XFS and NTFS, where it counts UTF-16 units, which are never
/// more than the UTF-8 bytes).
const MAX_NAME_BYTES: usize = 255;

/// What tells this process's temporary files apart: the process id, or on
/// WASI, where a module has none (`std::process::id` panics there), the
/// clock's nanoseconds when it is first asked. Opening with `create_new`
/// still refuses a name in use.
fn process_tag() -> u32 {
    #[cfg(not(target_os = "wasi"))]
    let tag = std::process::id();
    #[cfg(target_os = "wasi")]
    let tag = {
        static TAG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *TAG.get_or_init(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.subsec_nanos())
        })
    };
    tag
}

/// A new file name next to `path` for the output while it is written:
/// `.{name}.coreav-{tag}.part` ([`process_tag`]), with `{name}` shortened on a character
/// boundary so that the whole name fits in [`MAX_NAME_BYTES`] even when the
/// output's own name is close to the limit.
pub fn temporary_path(path: &Path) -> PathBuf {
    tagged_temporary_path(path, "")
}

/// [`temporary_path`] with `tag` in the suffix, for a command that writes
/// several outputs at once (`coreav split`), whose shortened names could
/// otherwise collide.
pub fn tagged_temporary_path(path: &Path, tag: &str) -> PathBuf {
    let name = path
        .file_name()
        .map_or_else(|| "output".into(), |n| n.to_string_lossy().into_owned());
    let suffix = format!(".coreav-{}{tag}.part", process_tag());
    let room = MAX_NAME_BYTES
        .saturating_sub(suffix.len())
        .saturating_sub(1);
    let mut end = name.len().min(room);
    while !name.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    let kept = name.get(..end).unwrap_or_default();
    path.with_file_name(format!(".{kept}{suffix}"))
}

/// What becomes of a finished output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// It is moved to its path.
    Now {
        /// Replaces a file there.
        force: bool,
    },
    /// It stays at [`held_path`] with this number, for a command that puts
    /// several outputs in place together.
    Held(usize),
}

impl From<bool> for Placement {
    fn from(force: bool) -> Self {
        Self::Now { force }
    }
}

/// Where a finished output of `path` is held ([`Placement::Held`]).
pub fn held_path(path: &Path, number: usize) -> PathBuf {
    tagged_temporary_path(path, &format!("-{number}"))
}

/// The first number from `from` on that gives `path` a [`held_path`] which is
/// no file yet and has the name of none of `outputs`, whatever its case.
pub(crate) fn free_number(path: &Path, from: usize, outputs: &[PathBuf]) -> usize {
    let is_output = |held: &Path| {
        let mut names = outputs.iter().filter_map(|output| output.file_name());
        names.any(|name| {
            held.file_name()
                .is_some_and(|held| held.eq_ignore_ascii_case(name))
        })
    };
    (from..)
        .find(|number| {
            let held = held_path(path, *number);
            !is_output(&held) && std::fs::symlink_metadata(held).is_err()
        })
        .unwrap_or(from)
}

/// Runs `write` on a new file next to `path` and moves it to `path` once
/// `write` succeeds ([`place`]), so a failure never touches an existing file
/// and leaves no partial one. Check `path` with
/// [`refuse`] first, with the same `force`.
pub fn to_file<T>(
    path: &Path,
    placement: impl Into<Placement>,
    write: impl FnOnce(&mut dyn Write) -> Result<T, WriteFailure>,
) -> Result<T, WriteFailure> {
    to_file_patched(path, placement, |out| write(out).map(|value| (value, None)))
}

/// [`to_file`] for an output whose first bytes are known only at its end,
/// such as a WAV header's sizes: `write` returns them with its value, and
/// they are written over the start of the file before it is moved into
/// place. Standard output gets the bytes as first written.
pub fn to_file_patched<T>(
    path: &Path,
    placement: impl Into<Placement>,
    write: impl FnOnce(&mut dyn Write) -> Result<(T, Option<Vec<u8>>), WriteFailure>,
) -> Result<T, WriteFailure> {
    check_regular_file(path).map_err(|error| WriteFailure::output(&error))?;
    let placement = placement.into();
    let temporary = match placement {
        Placement::Now { .. } => temporary_path(path),
        Placement::Held(number) => held_path(path, number),
    };
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        // `Failure::io` is an I/O failure (exit 3) despite the variant name.
        .map_err(|e| WriteFailure::Rejected(Failure::io(e)))?;
    let mut out = BufWriter::new(file);
    // Flushed and closed before the rename; on failure `out` is dropped
    // with the closure, so the file is closed before it is removed.
    let result = write(&mut out)
        .and_then(|(value, patch)| match out.into_inner() {
            Ok(mut file) => match patch {
                Some(bytes) => {
                    use std::io::{Seek, SeekFrom};
                    file.seek(SeekFrom::Start(0))
                        .and_then(|_| file.write_all(&bytes))
                        .map_err(|e| WriteFailure::output(&e))?;
                    Ok(value)
                }
                None => Ok(value),
            },
            Err(error) => Err(WriteFailure::output(error.error())),
        })
        .and_then(|value| match placement {
            Placement::Now { force } => match place(&temporary, path, force) {
                Ok(()) => Ok(value),
                Err(error) => Err(WriteFailure::output(&error)),
            },
            Placement::Held(_) => Ok(value),
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// [`to_file`] with nothing at or beside `path` before `time`: until then
/// the output has no name, so ending the process leaves no file.
pub fn to_file_at<T>(
    path: &Path,
    placement: impl Into<Placement>,
    time: std::time::Instant,
    write: impl FnOnce(&mut dyn Write) -> Result<T, WriteFailure>,
) -> Result<T, WriteFailure> {
    use std::io::Seek;
    let failed = |e: std::io::Error| WriteFailure::output(&e);
    check_regular_file(path).map_err(failed)?;
    let unnamed = temporary_path(path);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&unnamed)
        .map_err(|e| WriteFailure::Rejected(Failure::io(e)))?;
    std::fs::remove_file(&unnamed).map_err(failed)?;
    let mut out = BufWriter::new(&mut file);
    let value = write(&mut out)?;
    out.flush().map_err(failed)?;
    drop(out);
    std::thread::sleep(time.saturating_duration_since(std::time::Instant::now()));
    file.rewind().map_err(failed)?;
    to_file(path, placement, |out| {
        std::io::copy(&mut file, out).map_err(failed)?;
        Ok(value)
    })
}

/// Moves the written `temporary` file to `path`. With `force` it replaces
/// a destination rechecked as a writable regular file and keeps its
/// permissions. That check and the overwrite rename are separate operations:
/// a concurrent change between them can still be replaced. This is not a
/// filesystem confinement boundary. Without force, the move is a hard
/// link, which fails rather than replace a file created at `path` after
/// the command checked it ([`refuse`]); a file system without hard links
/// gets a rename after one more check.
pub fn place(temporary: &Path, path: &Path, force: bool) -> std::io::Result<()> {
    check_regular_file(path)?;
    put(temporary, path, force)
}

/// [`place`] for a `path` that is already checked.
fn put(temporary: &Path, path: &Path, force: bool) -> std::io::Result<()> {
    if force {
        if let Ok(old) = std::fs::symlink_metadata(path) {
            if old.is_file() {
                std::fs::set_permissions(temporary, kept_permissions(&old))?;
            }
        }
        return std::fs::rename(temporary, path);
    }
    match std::fs::hard_link(temporary, path) {
        Ok(()) => {
            // The output is in place; a leftover temporary file is not a
            // failure.
            let _ = std::fs::remove_file(temporary);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
        Err(_) if std::fs::symlink_metadata(path).is_err() => std::fs::rename(temporary, path),
        Err(error) => Err(error),
    }
}

/// A finished output beside its destination, removed unless it is put there.
#[derive(Debug)]
pub(crate) struct Held {
    file: PathBuf,
    path: PathBuf,
    force: bool,
}

impl Held {
    /// The output of `path` that [`to_file`] wrote with
    /// [`Placement::Held`] and this number.
    pub(crate) fn new(path: PathBuf, number: usize, force: bool) -> Self {
        Self {
            file: held_path(&path, number),
            path,
            force,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Why [`place_all`] stopped.
#[derive(Debug)]
pub(crate) enum PlaceError {
    /// Every destination is as it was.
    Undone(std::io::Error),
    /// Some destinations have their new file.
    Partial(std::io::Error),
}

/// [`place`] for all of `outputs`, or for none: when one cannot be placed,
/// those before it are taken back. A file that is replaced before the last
/// one trades names with its replacement, so that it can trade back.
pub(crate) fn place_all(outputs: &[Held]) -> Result<(), PlaceError> {
    let mut traded = Vec::with_capacity(outputs.len());
    let result = outputs.iter().enumerate().try_for_each(|(index, held)| {
        check_regular_file(&held.path)?;
        let old = std::fs::symlink_metadata(&held.path)
            .ok()
            .filter(|_| held.force && index + 1 < outputs.len());
        if let Some(old) = &old {
            std::fs::set_permissions(&held.file, kept_permissions(old))?;
            trade_names(&held.file, &held.path)?;
        } else {
            put(&held.file, &held.path, held.force)?;
        }
        traded.push(old.is_some());
        Ok(())
    });
    let Err(error) = result else {
        return Ok(());
    };
    let mut undone = Ok(());
    for (held, traded) in outputs.iter().zip(traded) {
        undone = undone.and(if traded {
            trade_names(&held.file, &held.path)
        } else {
            std::fs::remove_file(&held.path)
        });
    }
    Err(match undone {
        Ok(()) => PlaceError::Undone(error),
        Err(_) => PlaceError::Partial(error),
    })
}

/// [`place_all`] for files that the last of `outputs` lists. The list that it
/// replaces is taken away first, so that a command that is stopped on the way
/// leaves none that names files of two runs.
pub(crate) fn place_listed(outputs: &[Held]) -> Result<(), PlaceError> {
    let Some((list, old)) = outputs
        .last()
        .and_then(|list| Some((list, std::fs::symlink_metadata(&list.path).ok()?)))
    else {
        return place_all(outputs);
    };
    let number = free_number(&list.path, outputs.len(), &[]);
    let aside = Held::new(list.path.clone(), number, true);
    check_regular_file(&list.path)
        .and_then(|()| std::fs::set_permissions(&list.file, kept_permissions(&old)))
        .and_then(|()| std::fs::rename(&list.path, &aside.file))
        .map_err(PlaceError::Undone)?;
    let placed = place_all(outputs);
    if let Err(PlaceError::Undone(_)) = placed {
        std::fs::rename(&aside.file, &list.path).map_err(PlaceError::Partial)?;
    }
    placed
}

/// Gives each of two files the other's name in one step, where the system and
/// the file system can.
fn trade_names(a: &Path, b: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE).map_err(std::io::Error::from)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (a, b);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// The replaced file's permissions, without the set-user-ID, set-group-ID
/// and sticky bits on Unix: only who may read, write and run it.
fn kept_permissions(old: &std::fs::Metadata) -> std::fs::Permissions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(old.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        old.permissions()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_name(name: &str) -> String {
        let path = temporary_path(&Path::new("dir").join(name));
        assert_eq!(path.parent(), Some(Path::new("dir")));
        path.file_name().unwrap().to_str().unwrap().to_owned()
    }

    #[test]
    fn a_list_is_away_while_its_files_are_replaced() {
        let dir = scratch("listed");
        let names = ["first", "second", "list"].map(|name| dir.join(name));
        let held = || {
            let held = |(index, path): (usize, &PathBuf)| Held::new(path.clone(), index, true);
            let outputs = names.iter().enumerate().map(held).collect::<Vec<_>>();
            for held in &outputs {
                std::fs::write(&held.file, "new").unwrap();
            }
            outputs
        };
        let read = || {
            let read = |path: &PathBuf| std::fs::read_to_string(path).unwrap_or_default();
            let files = std::fs::read_dir(&dir).unwrap().count();
            (files, names.each_ref().map(read))
        };
        for name in &names {
            std::fs::write(name, "old").unwrap();
        }
        let old = ["old"; 3].map(String::from);
        let outputs = held();
        std::fs::remove_file(&outputs[1].file).unwrap();
        let stopped = place_listed(&outputs);
        assert!(matches!(stopped, Err(PlaceError::Undone(_))), "{stopped:?}");
        drop(outputs);
        assert_eq!(read(), (3, old.clone()));

        let outputs = held();
        let placed = place_listed(&outputs);
        drop(outputs);
        // Elsewhere existing files cannot trade places.
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(placed.is_ok(), "{placed:?}");
            assert_eq!(read(), (3, ["new"; 3].map(String::from)));
        } else {
            assert!(matches!(placed, Err(PlaceError::Undone(_))), "{placed:?}");
            assert_eq!(read(), (3, old));
        }
    }

    #[test]
    fn temporary_names_fit_the_limit() {
        let suffix = format!(".coreav-{}.part", process_tag());
        assert_eq!(temporary_name("clip.mp4"), format!(".clip.mp4{suffix}"));
        for name in [
            "a".repeat(255),
            // Fits alone, too long only with the prefix and suffix.
            "a".repeat(240),
            format!("{}.mp4", "a".repeat(251)),
            "한".repeat(85),
            format!("a{}", "é".repeat(127)),
        ] {
            let temporary = temporary_name(&name);
            assert!(temporary.len() <= MAX_NAME_BYTES, "{}", temporary.len());
            assert!(temporary.starts_with('.') && temporary.ends_with(&suffix));
            let kept = &temporary[1..temporary.len() - suffix.len()];
            assert!(name.starts_with(kept));
        }
    }

    #[test]
    fn outputs_are_placed_together_or_not_at_all() {
        let dir = scratch("together");
        let names = ["replaced", "new", "last"].map(|name| dir.join(name));
        let held = |forced: bool| {
            let held = |(index, path): (usize, &PathBuf)| Held::new(path.clone(), index, forced);
            names.iter().enumerate().map(held).collect::<Vec<_>>()
        };
        let write = |outputs: &[Held]| {
            for held in outputs {
                std::fs::write(&held.file, "written").unwrap();
            }
        };
        let read = || {
            let read = |path: &PathBuf| std::fs::read_to_string(path).unwrap_or_default();
            (
                std::fs::read_dir(&dir).unwrap().count(),
                names.each_ref().map(read),
            )
        };
        std::fs::write(&names[0], "old").unwrap();
        std::fs::write(&names[2], "old").unwrap();
        let outputs = held(true);
        write(&outputs[..2]);
        let stopped = place_all(&outputs);
        assert!(matches!(stopped, Err(PlaceError::Undone(_))), "{stopped:?}");
        drop(outputs);
        assert_eq!(read(), (2, ["old", "", "old"].map(str::to_owned)));
        let outputs = held(false);
        write(&outputs);
        let stopped = place_all(&outputs);
        assert!(matches!(stopped, Err(PlaceError::Undone(_))), "{stopped:?}");
        drop(outputs);
        assert_eq!(read(), (2, ["old", "", "old"].map(str::to_owned)));
        let outputs = held(true);
        write(&outputs);
        let placed = place_all(&outputs);
        drop(outputs);
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            placed.unwrap();
            assert_eq!(read(), (3, ["written"; 3].map(str::to_owned)));
        } else {
            assert!(matches!(placed, Err(PlaceError::Undone(_))), "{placed:?}");
            assert_eq!(read(), (2, ["old", "", "old"].map(str::to_owned)));
        }
        for name in &names[..2] {
            let _ = std::fs::remove_file(name);
        }
        std::fs::write(&names[2], "old").unwrap();
        let outputs = held(true);
        write(&outputs);
        place_all(&outputs).unwrap();
        drop(outputs);
        assert_eq!(read(), (3, ["written"; 3].map(str::to_owned)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn outputs_placed_together_keep_the_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("modes");
        let modes = [("first", 0o4640), ("second", 0o600), ("last", 0o4750)];
        let outputs = modes.map(|(name, mode)| {
            let path = dir.join(name);
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let held = Held::new(path, 0, true);
            std::fs::write(&held.file, "written").unwrap();
            held
        });
        place_all(&outputs).unwrap();
        drop(outputs);
        for (name, mode) in modes {
            let path = dir.join(name);
            assert_eq!(std::fs::read(&path).unwrap(), b"written", "{name}");
            let placed = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(placed & 0o7777, mode & 0o777, "{name}");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), modes.len());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The first two outputs have one path here, which a command refuses:
    /// taking back the first removes what the second would trade back.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_failure_to_take_an_output_back_is_told_apart() {
        let dir = scratch("partial");
        let paths = [dir.join("a"), dir.join("a"), dir.join("missing/b")];
        let mut number = 0;
        let outputs = paths.map(|path| {
            number += 1;
            Held::new(path, number, true)
        });
        for held in &outputs[..2] {
            std::fs::write(&held.file, "written").unwrap();
        }
        let stopped = place_all(&outputs);
        assert!(
            matches!(stopped, Err(PlaceError::Partial(_))),
            "{stopped:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A destination that became a link after the command checked it is not
    /// replaced, whichever output it is.
    #[cfg(unix)]
    #[test]
    fn a_link_created_before_the_moves_is_kept() {
        let dir = scratch("late-link");
        let target = dir.join("target");
        for linked in 0..2 {
            std::fs::write(&target, "theirs").unwrap();
            let outputs = ["a", "b"].map(|name| Held::new(dir.join(name), 0, true));
            for held in &outputs {
                std::fs::write(&held.file, "written").unwrap();
            }
            let link = &outputs[linked].path;
            std::os::unix::fs::symlink(&target, link).unwrap();
            let stopped = place_all(&outputs);
            assert!(matches!(stopped, Err(PlaceError::Undone(_))), "{stopped:?}");
            assert_eq!(std::fs::read_link(link).unwrap(), target);
            assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
            std::fs::remove_file(link).unwrap();
            drop(outputs);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coreav-output-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Without `force`, a file that appeared at the output after the checks
    /// is not replaced.
    #[test]
    fn a_file_created_meanwhile_is_not_replaced() {
        let dir = scratch("race");
        let path = dir.join("out.mp4");
        let result = to_file(&path, false, |out| {
            std::fs::write(&path, b"theirs").unwrap();
            out.write_all(b"ours").map_err(|e| WriteFailure::output(&e))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"theirs");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "the temporary file is removed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// With `force`, the replaced file's permissions are kept.
    #[cfg(unix)]
    #[test]
    fn a_forced_overwrite_keeps_the_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("force");
        let path = dir.join("out.mp4");
        std::fs::write(&path, b"old").unwrap();
        // The set-user-ID bit is not carried over.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o4750)).unwrap();
        let written = to_file(&path, true, |out| {
            out.write_all(b"new").map_err(|e| WriteFailure::output(&e))
        });
        assert!(written.is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
            0o750
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory is refused before any work, with or without `force`.
    #[test]
    fn a_directory_output_is_refused() {
        let dir = scratch("dir");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        for force in [false, true] {
            let message = refuse(&input, &dir, force).unwrap();
            assert!(message.contains("is a directory"), "{message}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn special_destinations_are_never_staged_or_replaced() {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, symlink};
        use std::os::unix::net::UnixListener;
        let tag = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = Path::new("/tmp").join(format!("co-{}-{tag}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let fifo = dir.join("fifo");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let socket = dir.join("socket");
        assert!(
            socket.as_os_str().as_encoded_bytes().len() < 104,
            "keep the fixture below macOS's 104-byte sun_path capacity"
        );
        let _listener = UnixListener::bind(&socket).unwrap();
        let device = dir.join("device");
        symlink("/dev/null", &device).unwrap();
        let link = dir.join("fifo-link");
        symlink(&fifo, &link).unwrap();
        for path in [&fifo, &socket, &device, &link] {
            let original = std::fs::symlink_metadata(path).unwrap();
            let entries = std::fs::read_dir(&dir).unwrap().count();
            assert!(refuse(&dir.join("input"), path, true).is_some());
            let mut ran = false;
            let result = to_file(path, true, |_| {
                ran = true;
                Ok(())
            });
            assert!(result.is_err());
            assert!(!ran);
            let after = std::fs::symlink_metadata(path).unwrap();
            assert_eq!(original.file_type(), after.file_type());
            assert_eq!(original.ino(), after.ino());
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), entries);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_created_during_output_is_not_replaced() {
        use std::os::unix::fs::FileTypeExt;
        let dir = scratch("late-fifo");
        let path = dir.join("output");
        let result = to_file(&path, true, |out| {
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            out.write_all(b"native output")
                .map_err(|error| WriteFailure::output(&error))
        });
        assert!(result.is_err());
        assert!(std::fs::metadata(&path).unwrap().file_type().is_fifo());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_regular_output_is_refused_without_touching_its_target() {
        use std::os::unix::fs::symlink;
        let dir = scratch("regular-link");
        let target = dir.join("target");
        let path = dir.join("output");
        std::fs::write(&target, b"target").unwrap();
        symlink(&target, &path).unwrap();
        let result = to_file(&path, true, |out| {
            out.write_all(b"output")
                .map_err(|error| WriteFailure::output(&error))
        });
        assert!(result.is_err());
        assert!(path.is_symlink());
        assert_eq!(std::fs::read(path).unwrap(), b"target");
        assert_eq!(std::fs::read(target).unwrap(), b"target");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn read_only_outputs_are_preserved_before_staging_and_publication() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = scratch("read-only");
        let path = dir.join("output");
        std::fs::write(&path, b"preserve").unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        for late in [false, true] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            if !late {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
            }
            let mut ran = false;
            let result = to_file(&path, true, |out| {
                ran = true;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
                out.write_all(b"replace")
                    .map_err(|error| WriteFailure::output(&error))
            });
            assert!(result.is_err());
            assert_eq!(ran, late);
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
            assert_eq!(std::fs::read(&path).unwrap(), b"preserve");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_not_unicode_fit_too() {
        use std::os::unix::ffi::OsStrExt;
        // Each invalid byte becomes a three-byte U+FFFD in the lossy form.
        let name = std::ffi::OsStr::from_bytes(&[0xFF; 255]);
        let path = temporary_path(&Path::new("dir").join(name));
        assert!(path.file_name().unwrap().len() <= MAX_NAME_BYTES);
    }
}
