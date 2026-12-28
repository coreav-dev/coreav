//! The FFmpeg fallback (`docs/design/compat-cli.md`, "Fallback to FFmpeg"): a
//! command `coreav ffprobe` or `coreav ffmpeg` does not run natively runs the
//! real program instead, with `-hide_banner` before the arguments and standard input,
//! output and error inherited, unless strict-safe mode is on. Standard
//! output stays the program's: CoreAV writes one notice line on standard
//! error, and the log line to `COREAV_FALLBACK_LOG`.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use coreav_cli::fallback::{self, NotNative, NotRun, Tool, executable};
use coreav_cli::stdin::Stdin;
use coreav_cli::strict_safe::StrictSafe;

use super::compat_cmd::{EXIT_UNSUPPORTED, multicall};

/// Set for the program that runs instead, so that a `coreav` it leads back
/// to refuses rather than loops.
const GUARD: &str = "COREAV_FALLBACK_ACTIVE";

/// Seconds from 1904-01-01 to 1970-01-01, the epoch [`coreav_cli::time::rfc3339`]
/// counts from.
const SECONDS_1904_TO_1970: u64 = 2_082_844_800;

enum Input {
    Complete(std::fs::File, super::compat_cmd::EncodedInput),
    Prefix(Box<dyn Read + Send>, super::compat_cmd::EncodedInput),
}

/// A command that is not native: the program that runs in its place, whose
/// exit status becomes this one's, or the refusal with exit status 4.
pub fn refuse(
    tool: Tool,
    args: &[String],
    refusal: NotNative,
    strict_safe: StrictSafe,
) -> ExitCode {
    refuse_inner(tool, args, refusal, strict_safe, None)
}

pub fn refuse_with_input(
    tool: Tool,
    args: &[String],
    refusal: NotNative,
    strict_safe: StrictSafe,
    input: std::fs::File,
    spool: super::compat_cmd::EncodedInput,
) -> ExitCode {
    refuse_inner(
        tool,
        args,
        refusal,
        strict_safe,
        Some(Input::Complete(input, spool)),
    )
}

pub fn refuse_with_prefix(
    tool: Tool,
    args: &[String],
    refusal: NotNative,
    strict_safe: StrictSafe,
    prefix: Box<dyn Read + Send>,
    spool: super::compat_cmd::EncodedInput,
) -> ExitCode {
    refuse_inner(
        tool,
        args,
        refusal,
        strict_safe,
        Some(Input::Prefix(prefix, spool)),
    )
}

fn refuse_inner(
    tool: Tool,
    args: &[String],
    refusal: NotNative,
    strict_safe: StrictSafe,
    input: Option<Input>,
) -> ExitCode {
    #[cfg(not(feature = "net"))]
    if fallback::has_remote_input(tool, args) {
        message(
            tool,
            "this build has no network; URL inputs are not supported",
        );
        return ExitCode::from(super::EXIT_USAGE);
    }
    let found = if strict_safe.on() {
        Err((NotRun::StrictSafe, None))
    } else if cfg!(target_os = "wasi") {
        Err((
            NotRun::Unusable,
            Some(format!(
                "the WebAssembly build cannot run {}; use a native build for the FFmpeg fallback",
                tool.name()
            )),
        ))
    } else if std::env::var_os(GUARD).is_some() {
        Err((
            NotRun::Guard,
            Some(format!(
                "the fallback to {} led back to CoreAV ({GUARD} is set), so nothing else runs",
                tool.name()
            )),
        ))
    } else {
        program(tool)
    };
    let reason = &refusal.reason;
    match found {
        Ok(path) => {
            log(tool, args, reason, Ok(&path.to_string_lossy()));
            let _ = writeln!(
                std::io::stderr(),
                "coreav: ran {} instead (not native: {})",
                path.display(),
                reason.redacted(tool)
            );
            let error = run(&path, args, input);
            message(tool, &format!("could not run {}: {error}", path.display()));
            log(tool, args, reason, Err(NotRun::Unusable));
            ExitCode::from(EXIT_UNSUPPORTED)
        }
        Err((not_run, why)) => {
            message(tool, &refusal.message);
            if let Some(why) = why {
                message(tool, &why);
            }
            log(tool, args, reason, Err(not_run));
            ExitCode::from(EXIT_UNSUPPORTED)
        }
    }
}

fn message(tool: Tool, text: &str) {
    let _ = writeln!(std::io::stderr(), "coreav {}: {text}", tool.name());
}

/// The program to run: the one `COREAV_FALLBACK` names, a directory's or a
/// file, else the first on `PATH` that is not this program. Never `PATH`
/// when the variable names nothing usable, which would run another FFmpeg
/// than the one asked for.
fn program(tool: Tool) -> Result<PathBuf, (NotRun, Option<String>)> {
    let file = format!("{}{}", tool.name(), std::env::consts::EXE_SUFFIX);
    if let Some(named) = std::env::var_os("COREAV_FALLBACK").filter(|v| !v.is_empty()) {
        let named = PathBuf::from(named);
        let unusable = |why: String| {
            Err((
                NotRun::Unusable,
                Some(format!(
                    "COREAV_FALLBACK={} {why}, so nothing else runs",
                    named.display()
                )),
            ))
        };
        let path = if named.is_dir() {
            named.join(&file)
        } else if multicall(&OsString::from(named.as_os_str())) == Some(tool.name()) {
            named.clone()
        } else {
            return unusable(format!("names no {} program", tool.name()));
        };
        return if executable(&path) {
            std::path::absolute(&path).or_else(|error| unusable(error.to_string()))
        } else if path.exists() {
            unusable(format!(
                "names {}, which is not an executable file",
                path.display()
            ))
        } else {
            unusable(format!("names {}, which does not exist", path.display()))
        };
    }
    let this = std::env::current_exe().ok();
    std::env::var_os("PATH")
        .iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(&file))
        .filter_map(|path| std::path::absolute(path).ok())
        .find(|path| executable(path) && !this.as_deref().is_some_and(|this| same(path, this)))
        .ok_or_else(|| {
            (
                NotRun::NoProgram,
                Some(format!("no other {} on PATH to run instead", tool.name())),
            )
        })
}

/// Whether two paths are the same program: a symbolic link to this program
/// (the multicall link) and a hard link to it included. Windows has no file
/// identity in the standard library, so there the same bytes count, which
/// takes in a copy too.
fn same(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let len = |path: &Path| std::fs::metadata(path).map(|m| m.len()).ok();
        len(a).is_some()
            && len(a) == len(b)
            && std::fs::read(a).is_ok_and(|a| std::fs::read(b).is_ok_and(|b| a == b))
    }
}

/// Appends the command's line to `COREAV_FALLBACK_LOG` in one write, so that
/// processes running at once do not interleave lines. A log that cannot be
/// written costs one line on standard error and never stops the command.
fn log(tool: Tool, args: &[String], reason: &fallback::Reason, ran: Result<&str, NotRun>) {
    let Some(path) = std::env::var_os("COREAV_FALLBACK_LOG").filter(|v| !v.is_empty()) else {
        return;
    };
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let time =
        coreav_cli::time::rfc3339(seconds.saturating_add(SECONDS_1904_TO_1970)).unwrap_or_default();
    let line = fallback::log_line(&time, tool, args, reason, ran);
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(line.as_bytes()));
    if let Err(error) = written {
        message(
            tool,
            &format!(
                "COREAV_FALLBACK_LOG={}: {error}",
                Path::new(&path).display()
            ),
        );
    }
}

/// Whether `exec` may replace this process. Just before, `std` gives
/// `SIGPIPE` its default action back, so a thread that still writes to a
/// killed decoder could end the process. Such threads end in a moment.
#[cfg(unix)]
fn replaceable() -> bool {
    #[cfg(feature = "thumbnail")]
    return coreav_worker::writers_ended(std::time::Duration::from_secs(1));
    #[cfg(not(feature = "thumbnail"))]
    true
}

/// The exit code of a child, 128 and the signal's number for one that a
/// signal ended, as a shell reports it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return signal.saturating_add(128);
    }
    status.code().unwrap_or(1)
}

/// Runs inherited stdin and complete replay through Unix `exec`. A live
/// prefix needs a spawned child and relay. Other platforms, and a process
/// that is not [`replaceable`], also wait for the child and preserve its
/// full exit code.
/// Returns only when the program could not start.
fn run(path: &Path, args: &[String], input: Option<Input>) -> std::io::Error {
    let mut command = Command::new(path);
    command.arg("-hide_banner").args(args).env(GUARD, "1");
    let (spool, prefix) = match input {
        Some(Input::Complete(input, spool)) => {
            command.stdin(input);
            (Some(spool), None)
        }
        Some(Input::Prefix(prefix, spool)) => (Some(spool), Some(prefix)),
        None => (None, None),
    };
    if let Some(prefix) = prefix {
        let mut child = match command.stdin(std::process::Stdio::piped()).spawn() {
            Ok(child) => child,
            Err(error) => return error,
        };
        let Some(mut writer) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return std::io::Error::other("fallback stdin pipe is unavailable");
        };
        let (sent, received) = std::sync::mpsc::channel();
        let pump = std::thread::Builder::new().spawn(move || {
            let mut input = prefix.chain(Stdin::lock());
            let result = std::io::copy(&mut input, &mut writer);
            let _ = sent.send(result);
        });
        if let Err(error) = pump {
            let _ = child.kill();
            let _ = child.wait();
            return error;
        }
        let status = match child.wait() {
            Ok(status) => status,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return error;
            }
        };
        if let Ok(Err(error)) = received.try_recv() {
            if error.kind() != std::io::ErrorKind::BrokenPipe {
                return error;
            }
        }
        drop(spool);
        std::process::exit(exit_code(status));
    }
    #[cfg(unix)]
    if replaceable() {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        drop(command);
        drop(spool);
        return error;
    }
    let error = match command.status() {
        Ok(status) => {
            drop(command);
            drop(spool);
            std::process::exit(exit_code(status));
        }
        Err(error) => error,
    };
    drop(command);
    drop(spool);
    error
}

#[cfg(all(test, unix, feature = "thumbnail"))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn a_process_with_a_writer_left_is_not_replaced() {
        let writing = coreav_worker::Writing::start();
        assert!(!replaceable());
        drop(writing);
        assert!(replaceable());
    }

    /// Not a test of its own: the process that hands over in
    /// [`a_program_run_as_a_child_keeps_its_input_and_signals`].
    #[test]
    fn hands_over_with_a_writer_left() {
        if let Some(program) = std::env::var_os("COREAV_TEST_HAND_OVER") {
            let _writing = coreav_worker::Writing::start();
            panic!("{}", run(Path::new(&program), &[], None));
        }
    }

    /// The program and CoreAV share a process group, so Ctrl-C reaches both.
    /// A signal to CoreAV alone leaves the program running to its end.
    #[test]
    fn a_program_run_as_a_child_keeps_its_input_and_signals() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let dir = std::env::temp_dir().join(format!("coreav-hand-over-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        // Reads its input, says so, and ends when the test asks for it.
        let program = dir.join("program");
        let script = "#!/bin/sh\ncd \"${0%/*}\"\ntrap 'echo stopped >said; exit 0' INT\n\
            read -r word; echo \"$word\" >read; mv read ready\n\
            while [ ! -e end ]; do sleep 0.05; done\n\
            echo ended >said; [ \"$word\" != die ] || kill -PIPE $$; exit 183\n";
        // Written by a child, so that no other test's child holds it open.
        let mut writer = Command::new("/bin/sh")
            .args(["-c", "cat >\"$0\""])
            .arg(&program)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        let wait_for = |name: &str| {
            let start = std::time::Instant::now();
            while !dir.join(name).exists() {
                assert!(start.elapsed().as_secs() < 60, "no {name}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        for (word, signal, to_group) in [
            ("exit", None, false),
            ("die", None, false),
            ("ctrl-c", Some("-INT"), true),
            ("term", Some("-TERM"), false),
        ] {
            for name in ["ready", "said", "end"] {
                let _ = std::fs::remove_file(dir.join(name));
            }
            let mut process = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fallback_cmd::tests::hands_over_with_a_writer_left",
                ])
                .env("COREAV_TEST_HAND_OVER", &program)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap();
            let mut input = process.stdin.take().unwrap();
            writeln!(input, "{word}").unwrap();
            wait_for("ready");
            let read = std::fs::read_to_string(dir.join("ready")).unwrap();
            assert_eq!(read.trim(), word);
            if let Some(signal) = signal {
                let to = if to_group { "-" } else { "" };
                let kill = Command::new("/bin/kill")
                    .args([signal, "--", &format!("{to}{}", process.id())])
                    .status();
                assert!(kill.unwrap().success());
            } else {
                std::fs::write(dir.join("end"), "").unwrap();
            }
            let status = process.wait().unwrap();
            let ended = match word {
                "exit" => (Some(183), None),
                "die" => (Some(141), None),
                "ctrl-c" => (None, Some(2)),
                _ => (None, Some(15)),
            };
            assert_eq!((status.code(), status.signal()), ended, "{word}");
            if word == "term" {
                assert!(!dir.join("said").exists());
                std::fs::write(dir.join("end"), "").unwrap();
            }
            wait_for("said");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
