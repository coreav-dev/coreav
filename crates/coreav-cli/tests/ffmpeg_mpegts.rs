//! Bounded transport copy checked against the pinned black-box oracle.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tools() -> Option<(PathBuf, PathBuf)> {
    let pin = test_oracle::require();
    Some((pin.ffmpeg().to_path_buf(), pin.ffprobe().to_path_buf()))
}

fn scratch(name: &str) -> FixtureDir {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ffmpeg-mpegts-{}-{name}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    FixtureDir(path)
}

fn run(command: &mut Command) -> Vec<u8> {
    let result = command.output().unwrap();
    assert!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn fixture(ffmpeg: &Path, path: &Path, rate: &str, bframes: &str, edits: bool, frames: u32) {
    run(Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size=96x64:rate={rate}:duration=2"))
        .args([
            "-an",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-bf",
            bframes,
            "-g",
            "15",
            "-keyint_min",
            "15",
            "-sc_threshold",
            "0",
            "-use_editlist",
            if edits { "1" } else { "0" },
        ])
        .arg("-frames:v")
        .arg(frames.to_string())
        .arg(path));
}

fn core(args: &[&str], fallback: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coreav"));
    command.arg("ffmpeg").args(args).env_clear();
    match fallback {
        None => {
            command
                .env("COREAV_STRICT_SAFE", "1")
                .env("COREAV_FALLBACK", "off");
        }
        Some(program) => {
            command
                .env("COREAV_FALLBACK", program)
                .env("PATH", program.parent().unwrap());
        }
    }
    command.output().unwrap()
}

fn success(result: Output) {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stdout.is_empty());
    assert!(
        result.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn fields(ffprobe: &Path, path: &Path) -> Value {
    let mut value: Value = serde_json::from_slice(&run(Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_packets",
            "-show_data_hash",
            "sha256",
            "-show_streams",
            "-show_programs",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)))
    .unwrap();
    for packet in value["packets"].as_array_mut().unwrap() {
        packet.as_object_mut().unwrap().remove("pos");
    }
    for key in ["filename", "size", "bit_rate", "probe_score"] {
        value["format"].as_object_mut().unwrap().remove(key);
    }
    value
}

fn decoded(ffmpeg: &Path, path: &Path) -> Vec<u8> {
    run(Command::new(ffmpeg)
        .args(["-v", "error", "-copyts", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-f",
            "framemd5",
            "-",
        ]))
}

#[test]
fn automatic_and_explicit_avc_copy_keep_every_packet_clock_and_frame() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("exact");
    let dir = &owner.0;
    for rate in ["24", "30", "30000/1001"] {
        for bframes in ["0", "2"] {
            let input = dir.join("in.mp4");
            fixture(
                &ffmpeg,
                &input,
                rate,
                bframes,
                false,
                if rate == "24" { 48 } else { 60 },
            );
            for explicit in [false, true] {
                let output = dir.join(if explicit { "out.bin" } else { "out.ts" });
                let reference = dir.join("reference.ts");
                let mut args = vec!["-y", "-i", input.to_str().unwrap(), "-an", "-c", "copy"];
                if explicit {
                    args.extend([
                        "-c:v",
                        "libx264",
                        "-c:v:0",
                        "copy",
                        "-map",
                        "0:v:0",
                        "-bsf:v",
                        "h264_mp4toannexb",
                        "-f",
                        "mpegts",
                    ]);
                }
                args.push(output.to_str().unwrap());
                success(core(&args, None));
                run(Command::new(&ffmpeg)
                    .args(["-nostdin", "-v", "error"])
                    .args(&args[..args.len() - 1])
                    .arg(&reference));
                let actual = fields(&ffprobe, &output);
                let expected = fields(&ffprobe, &reference);
                assert_eq!(actual, expected, "{rate}, B={bframes}, explicit={explicit}");
                assert_eq!(
                    actual["packets"].as_array().unwrap().len(),
                    if rate == "24" { 48 } else { 60 }
                );
                assert_eq!(decoded(&ffmpeg, &output), decoded(&ffmpeg, &reference));
                for key in ["data_hash", "pts", "dts", "duration"] {
                    let mut changed = expected.clone();
                    changed["packets"][17][key] = Value::Null;
                    assert_ne!(actual, changed, "interior {key} must enter comparison");
                }
                let mut changed = expected.clone();
                changed["programs"][0]["tags"]["service_name"] = Value::String("changed".into());
                assert_ne!(actual, changed);
            }
            std::fs::remove_file(input).unwrap();
        }
    }
}

/// The language descriptor states whom the audio is for, also beside a
/// language that the file leaves open.
#[test]
fn audio_for_impaired_people_is_marked_as_in_the_pinned_ffmpeg() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("roles");
    let dir = &owner.0;
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "30", "2", true, 60);
    let [output, reference] = ["out.ts", "reference.ts"].map(|name| dir.join(name));
    for (roles, marks) in [
        ("0", [0, 0]),
        ("hearing_impaired", [1, 0]),
        ("visual_impaired", [0, 1]),
        ("hearing_impaired+visual_impaired+dub", [1, 0]),
        ("forced+comment", [0, 0]),
    ] {
        for (name, open) in [("marked.mp4", false), ("open.mov", true)] {
            let marked = dir.join(name);
            run(Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-i"])
                .arg(&input)
                .args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=2"])
                .args(["-c:v", "copy", "-c:a", "aac", "-f", "mp4"])
                .args([
                    "-disposition:v:0",
                    "visual_impaired",
                    "-disposition:a:0",
                    roles,
                ])
                .args(["-metadata:s:a:0", "language=kor"])
                .arg(&marked));
            if open {
                let mut bytes = std::fs::read(&marked).unwrap();
                let header = bytes.windows(4).rposition(|kind| kind == b"mdhd").unwrap();
                bytes[header + 24..header + 26].copy_from_slice(&[0x7f, 0xff]);
                std::fs::write(&marked, bytes).unwrap();
            }
            let args = ["-y", "-i", marked.to_str().unwrap(), "-c", "copy"];
            success(core(
                &[&args[..], &[output.to_str().unwrap()]].concat(),
                None,
            ));
            run(Command::new(&ffmpeg)
                .args(["-v", "error"])
                .args(args)
                .arg(&reference));
            let ours = fields(&ffprobe, &output);
            assert_eq!(ours, fields(&ffprobe, &reference), "{name} {roles}");
            let sound = &ours["streams"][1]["disposition"];
            let read = ["hearing_impaired", "visual_impaired"].map(|mark| sound[mark].clone());
            assert_eq!(read, marks.map(Value::from), "{name} {roles}");
        }
    }
}

/// Marks of an audio that is not copied change nothing.
#[test]
fn only_the_copied_audio_is_marked() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("two-sounds");
    let dir = &owner.0;
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "30", "2", true, 60);
    let source = dir.join("two.mp4");
    run(Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(&input)
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=2"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "1:a"])
        .args(["-c:v", "copy", "-c:a", "aac"])
        .args(["-disposition:a:1", "hearing_impaired"])
        .arg(&source));
    for (audio, mark) in [("0:a:0", 0), ("0:a:1", 1)] {
        let maps = ["-map", "0:v", "-map", audio, "-c", "copy"];
        let args = [&["-y", "-i", source.to_str().unwrap()], &maps[..]].concat();
        let [output, reference] = ["out.ts", "reference.ts"].map(|name| dir.join(name));
        success(core(
            &[&args[..], &[output.to_str().unwrap()]].concat(),
            None,
        ));
        run(Command::new(&ffmpeg)
            .args(["-v", "error"])
            .args(&args)
            .arg(&reference));
        let ours = fields(&ffprobe, &output);
        assert_eq!(ours, fields(&ffprobe, &reference), "{audio}");
        assert_eq!(
            ours["streams"][1]["disposition"]["hearing_impaired"], mark,
            "{audio}"
        );
    }
}

/// The packets of the service description table that a stream starts with.
fn service(path: &Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    let packets = bytes.chunks_exact(188);
    let table = packets.take_while(|packet| packet[1] & 0x1f == 0 && packet[2] == 0x11);
    table.flatten().copied().collect()
}

#[test]
fn tags_name_the_service_as_in_the_pinned_ffmpeg() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("service");
    let dir = &owner.0;
    let input = dir.join("in.mp4");
    fixture(&ffmpeg, &input, "30", "2", true, 60);
    let longest = format!("title={}", "x".repeat(246));
    let longest_encoded = format!("title={}", "한".repeat(81));
    let keyed = ["-movflags", "use_metadata_tags", "-metadata"];
    let cases: [(&[&str], usize); 9] = [
        (&["-metadata", "title=Title"], 1),
        (&["-metadata", "title=é 한국어"], 1),
        (&["-metadata", "title=a\tb\nc"], 1),
        (&["-metadata", &longest], 2),
        (&["-metadata", &longest_encoded], 2),
        (&["-metadata", "artist=A", "-metadata", "album=B"], 1),
        (&[&keyed[..], &["Title=Upper"]].concat(), 1),
        (
            &[&keyed[..], &["title=T", "-metadata", "service_name=S"]].concat(),
            1,
        ),
        (&[&keyed[..], &["service_provider=Provider"]].concat(), 1),
    ];
    let outputs = ["out.ts", "reference.ts"].map(|name| dir.join(name));
    for (tags, packets) in cases {
        let tagged = dir.join("tagged.mp4");
        run(Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-i"])
            .arg(&input)
            .args(["-c", "copy"])
            .args(tags)
            .arg(&tagged));
        let args = ["-y", "-i", tagged.to_str().unwrap(), "-c", "copy"];
        let [output, reference] = &outputs;
        success(core(
            &[&args[..], &[output.to_str().unwrap()]].concat(),
            None,
        ));
        run(Command::new(&ffmpeg)
            .args(["-v", "error"])
            .args(args)
            .arg(reference));
        assert_eq!(service(output), service(reference), "{tags:?}");
        assert_eq!(service(output).len(), packets * 188, "{tags:?}");
        assert_eq!(
            fields(&ffprobe, output),
            fields(&ffprobe, reference),
            "{tags:?}"
        );
    }
}

#[derive(PartialEq)]
struct FileState {
    bytes: Vec<u8>,
    modified: std::time::SystemTime,
    readonly: bool,
    identity: u64,
}

fn snapshot(dir: &Path) -> std::collections::BTreeMap<PathBuf, FileState> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            let metadata = std::fs::metadata(&path).unwrap();
            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                metadata.ino()
            };
            #[cfg(not(unix))]
            let identity = 0;
            (
                path,
                FileState {
                    bytes,
                    modified: metadata.modified().unwrap(),
                    readonly: metadata.permissions().readonly(),
                    identity,
                },
            )
        })
        .collect()
}

#[test]
fn unqualified_transport_options_and_sources_preserve_destinations_and_fallback() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let owner = scratch("refusal");
    let dir = &owner.0;
    let input = dir.join("input with spaces.mp4");
    fixture(&ffmpeg, &input, "30", "2", false, 60);
    let derived = |name: &str, seek: &[&str], options: &[&str]| {
        let path = dir.join(name);
        run(Command::new(&ffmpeg)
            .args(["-v", "error"])
            .args(seek)
            .arg("-i")
            .arg(&input)
            .args(["-c", "copy"])
            .args(options)
            .arg(&path));
        path
    };
    let between = derived("between.mp4", &["-ss", "0.71"], &[]);
    // One byte more than a service descriptor holds, where FFmpeg writes a
    // wrong length.
    let long = "x".repeat(247);
    let titled = derived("titled.mp4", &[], &["-metadata", &format!("title={long}")]);
    let named = derived(
        "named.mp4",
        &[],
        &[
            "-movflags",
            "use_metadata_tags",
            "-metadata",
            &format!("service_name={long}"),
        ],
    );
    // Latin-1, whose bytes FFmpeg writes as they are.
    let latin = |name: &str, tag: &str| {
        let keyed = ["-movflags", "use_metadata_tags", "-metadata", tag];
        let path = derived(name, &[], &keyed);
        let mut bytes = std::fs::read(&path).unwrap();
        let text = bytes.windows(4).position(|text| text == b"Caf~").unwrap();
        bytes[text + 3] = 0xe9;
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let title = latin("latin.mp4", "title=Caf~");
    let provider = latin("provider.mp4", "service_provider=Caf~");
    let control = derived("control.mp4", &[], &["-metadata", "title=\tTitle"]);
    // An edit list that ends early, and one that starts after a keyframe.
    let edited = dir.join("edited.mp4");
    fixture(&ffmpeg, &edited, "30", "2", true, 60);
    let changed = |name: &str, change: &dyn Fn(u32, u32) -> (u32, u32)| {
        let mut bytes = std::fs::read(&edited).unwrap();
        let list = bytes.windows(4).position(|kind| kind == b"elst").unwrap();
        let entry = &mut bytes[list + 12..list + 20];
        let field = |at: usize| u32::from_be_bytes(entry[at..at + 4].try_into().unwrap());
        let (duration, start) = change(field(0), field(4));
        entry[..4].copy_from_slice(&duration.to_be_bytes());
        entry[4..].copy_from_slice(&start.to_be_bytes());
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let ends = changed("ends.mp4", &|duration, start| (duration / 2, start));
    // 20 frames of 512 ticks later, where every 15th is a keyframe.
    let skips = changed("skips.mp4", &|duration, start| {
        (duration * 2 / 3, start + 20 * 512)
    });
    let fragmented = derived("fragmented.mp4", &[], &["-movflags", "frag_keyframe"]);
    let output = dir.join("out.ts");
    let sentinel = dir.join(".out.ts.coreav-sentinel.part");
    std::fs::write(&sentinel, b"preserve neighboring staging").unwrap();
    for (source, prefix, options, name) in [
        (&input, vec![], vec!["-movflags", "+faststart"], "out.ts"),
        (
            &input,
            vec![],
            vec!["-max_muxing_queue_size", "32"],
            "out.ts",
        ),
        (&input, vec!["-fflags", "+genpts"], vec![], "out.ts"),
        (&input, vec![], vec!["-bsf:v", "null"], "out.ts"),
        (&between, vec![], vec![], "out.ts"),
        (&titled, vec![], vec![], "out.ts"),
        (&named, vec![], vec![], "out.ts"),
        (&title, vec![], vec![], "out.ts"),
        (&provider, vec![], vec![], "out.ts"),
        (&control, vec![], vec![], "out.ts"),
        (&ends, vec![], vec![], "out.ts"),
        (&skips, vec![], vec![], "out.ts"),
        (&fragmented, vec![], vec![], "out.ts"),
        (&input, vec![], vec!["-f", "mpegts"], "out.m2ts"),
    ] {
        let output = dir.join(name);
        let mut args = vec!["-y", "-v", "error"];
        args.extend(prefix);
        args.extend(["-i", source.to_str().unwrap(), "-an", "-c:v", "copy"]);
        args.extend(options);
        args.push(output.to_str().unwrap());
        for existing in [false, true] {
            if existing {
                std::fs::write(&output, b"existing destination").unwrap();
            }
            let before = snapshot(dir);
            let result = core(&args, None);
            assert_eq!(
                result.status.code(),
                Some(4),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(result.stdout.is_empty());
            assert!(snapshot(dir) == before, "refusal changed neighboring files");
        }
        let reference = dir.join(format!(
            "reference.{}",
            output.extension().unwrap().to_str().unwrap()
        ));
        run(Command::new(&ffmpeg)
            .args(["-nostdin"])
            .args(&args[..args.len() - 1])
            .arg(&reference));
        let result = core(&args, Some(&ffmpeg));
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            std::fs::read(&output).unwrap() == std::fs::read(&reference).unwrap(),
            "complete fallback bytes differ for {name}"
        );
        std::fs::remove_file(&output).unwrap();
        std::fs::remove_file(&reference).unwrap();
    }
    let mut bytes = std::fs::read(&input).unwrap();
    let limits = coreav_isobmff::Limits::default();
    let movie = coreav_isobmff::probe(
        coreav_isobmff::SliceSource::new(&bytes),
        &limits,
        &coreav_isobmff::Allowlist::default(),
    )
    .unwrap();
    let mut budget = coreav_isobmff::Budget::new(&limits);
    let last = movie
        .packets(
            0,
            coreav_isobmff::SliceSource::new(&bytes),
            &limits,
            &mut budget,
        )
        .unwrap()
        .last()
        .unwrap()
        .unwrap();
    bytes[last.offset as usize..last.offset as usize + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    let malformed = dir.join("late-malformed.mp4");
    std::fs::write(&malformed, bytes).unwrap();
    let args = [
        "-y",
        "-i",
        malformed.to_str().unwrap(),
        "-an",
        "-c",
        "copy",
        output.to_str().unwrap(),
    ];
    for existing in [false, true] {
        if existing {
            std::fs::write(&output, b"existing destination").unwrap();
        }
        let before = snapshot(dir);
        let result = core(&args, None);
        assert_eq!(
            result.status.code(),
            Some(4),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(result.stdout.is_empty());
        assert!(
            snapshot(dir) == before,
            "late malformed input changed neighboring files"
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let program = dir.join("ffmpeg");
        std::fs::write(&program, "#!/bin/sh\nprintf '%s\\0' \"$@\"\nexit 19\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let result = core(&args, Some(&program));
        assert_eq!(result.status.code(), Some(19));
        let expected: Vec<_> = std::iter::once("-hide_banner")
            .chain(args)
            .flat_map(|arg| arg.bytes().chain([0]))
            .collect();
        assert_eq!(result.stdout, expected);
    }
}

#[test]
fn short_transport_outputs_match_the_pinned_ffmpeg() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("short");
    let dir = &owner.0;
    let input = dir.join("input.mp4");
    let output = dir.join("output.ts");
    let reference = dir.join("reference.ts");
    for rate in ["24", "30", "30000/1001"] {
        for bframes in ["0", "2"] {
            for count in [1, 2, 3] {
                fixture(&ffmpeg, &input, rate, bframes, false, count);
                let args = [
                    "-y",
                    "-i",
                    input.to_str().unwrap(),
                    "-an",
                    "-c:v",
                    "copy",
                    output.to_str().unwrap(),
                ];
                success(core(&args, None));
                run(Command::new(&ffmpeg)
                    .args(["-nostdin", "-v", "error"])
                    .args(&args[..args.len() - 1])
                    .arg(&reference));
                assert_eq!(fields(&ffprobe, &output), fields(&ffprobe, &reference));
                assert_eq!(decoded(&ffmpeg, &output), decoded(&ffmpeg, &reference));
                std::fs::remove_file(&input).unwrap();
            }
        }
    }
}

/// Checks the transport rules of H.222.0 that every output keeps: continuity
/// (2.4.3.3), a clock at least every 100 ms (2.7.2), tables at least every
/// 0.5 s, and each packet of a PES packet sent before its first frame is
/// decoded.
fn check_transport(path: &Path) {
    assert_eq!(late_packet(path), None);
}

/// The rules of [`check_transport`], but for the first packet sent after the
/// decode time of its frame, with that time.
fn late_packet(path: &Path) -> Option<(usize, u64)> {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(bytes.len() % 188, 0);
    let mut counters = std::collections::HashMap::new();
    let mut decodes = std::collections::HashMap::new();
    let (mut clock, mut tables, mut sent) = (None, None, Vec::new());
    let mut late = None;
    for (index, packet) in bytes.chunks_exact(188).enumerate() {
        assert_eq!(packet[0], 0x47);
        let pid = u16::from(packet[1] & 31) << 8 | u16::from(packet[2]);
        let (adapted, filled) = (packet[3] & 0x20 != 0, packet[3] & 0x10 != 0);
        let last = counters.insert(pid, packet[3] & 15);
        if let Some(last) = last {
            assert_eq!(packet[3] & 15, (last + u8::from(filled)) & 15, "{pid}");
        }
        if adapted && packet[4] > 0 && packet[5] & 0x10 != 0 {
            let base = packet[6..10].iter().fold(0, |v, b| v << 8 | u64::from(*b));
            let now = base << 1 | u64::from(packet[10] >> 7);
            if let Some(last) = clock {
                assert!(now > last && now - last <= 9_000, "{last} to {now}");
            }
            // The packets since the last clock came before this one.
            for (index, decode) in sent.drain(..) {
                if now > decode {
                    late.get_or_insert((index, decode));
                }
            }
            clock = Some(now);
        }
        if pid == 0 {
            let now = clock.unwrap_or(0);
            assert!(tables.is_none_or(|last| last == 0 || now - last <= 45_000));
            tables = Some(now);
        }
        if !filled || !matches!(pid, 0x100 | 0x101) {
            continue;
        }
        if packet[1] & 0x40 != 0 {
            let at = if adapted {
                5 + usize::from(packet[4])
            } else {
                4
            };
            let field = if packet[at + 7] & 0x40 == 0 { 9 } else { 14 };
            let time = &packet[at + field..at + field + 5];
            let decode = u64::from(time[0] >> 1 & 7) << 30
                | u64::from(time[1]) << 22
                | u64::from(time[2] >> 1) << 15
                | u64::from(time[3]) << 7
                | u64::from(time[4] >> 1);
            decodes.insert(pid, decode);
        }
        let decode = decodes[&pid];
        if clock.is_some_and(|clock| clock >= decode) {
            late.get_or_insert((index, decode));
        }
        sent.push((index, decode));
    }
    assert!(clock.is_some());
    late
}

/// The packets of each stream by themselves.
fn by_stream(mut fields: Value) -> Value {
    let packets = fields["packets"].as_array_mut().unwrap();
    packets.sort_by_key(|packet| packet["stream_index"].as_u64());
    fields
}

/// Audio beside the video: rates and channels, streams that start or end at
/// different times, few frames a second, and an edit list that hides a second of
/// audio before the first frame.
#[test]
fn audio_beside_video_keeps_every_packet_and_the_transport_rules() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("audio");
    let dir = &owner.0;
    let video = |rate: &str| format!("testsrc2=size=96x64:rate={rate}:duration=3");
    let sound = |rate: u32, duration: u32| format!("sine=sample_rate={rate}:duration={duration}");
    type Case<'a> = (&'a str, &'a str, u32, u32, &'a [&'a str], &'a [&'a str]);
    let cases: [Case<'_>; 11] = [
        (
            "stereo",
            "30",
            44_100,
            3,
            &[],
            &["-ac", "2", "-b:a", "192k"],
        ),
        ("ntsc", "30000/1001", 48_000, 3, &[], &["-bf", "0"]),
        ("low", "10", 8_000, 3, &[], &["-b:a", "16k"]),
        // Every audio frame is decoded together with a video frame.
        ("ties", "125/4", 8_000, 3, &[], &["-bf", "0"]),
        ("quiet", "30", 48_000, 3, &[], &["-b:a", "24k"]),
        ("slow", "2", 48_000, 3, &[], &[]),
        ("late-audio", "25", 48_000, 2, &["-itsoffset", "0.7"], &[]),
        ("long-audio", "25", 48_000, 5, &[], &[]),
        ("short-audio", "25", 48_000, 1, &[], &[]),
        (
            "language",
            "30",
            32_000,
            3,
            &[],
            &["-metadata:s:a:0", "language=kor"],
        ),
        ("brand", "30", 48_000, 3, &[], &["-brand", "qt  "]),
    ];
    for (name, rate, hertz, duration, offset, options) in cases {
        let input = dir.join(format!("{name}.mp4"));
        run(Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", &video(rate)])
            .args(offset)
            .args(["-f", "lavfi", "-i", &sound(hertz, duration)])
            .args(["-c:v", "libx264", "-threads:v", "1", "-g", "15"])
            .args(["-c:a", "aac", "-aac_pns", "0"])
            .args(options)
            .arg(&input));
        let copied = dir.join("copied.mp4");
        run(Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-y", "-ss", "1.3", "-i"])
            .arg(&input)
            .args(["-c:v", "libx264", "-threads:v", "1", "-c:a", "copy"])
            .arg(&copied));
        for source in [&input, &copied] {
            let (output, reference) = (dir.join("out.ts"), dir.join("reference.ts"));
            let args = ["-y", "-i", source.to_str().unwrap(), "-c", "copy"];
            success(core(
                &[&args[..], &[output.to_str().unwrap()]].concat(),
                None,
            ));
            run(Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error"])
                .args(args)
                .arg(&reference));
            let (ours, theirs) = (fields(&ffprobe, &output), fields(&ffprobe, &reference));
            // FFmpeg writes the last audio after the video, too late here.
            if name == "short-audio" {
                assert_ne!(ours["packets"], theirs["packets"]);
                assert_eq!(by_stream(ours), by_stream(theirs), "{name}");
                assert!(late_packet(&reference).is_some(), "{name}");
            } else {
                assert_eq!(ours, theirs, "{name}");
            }
            check_transport(&output);
        }
    }
}

/// Where the audio pauses, the frame after the pause has its own time (H.222.0
/// 2.7.5). FFmpeg states none, so that the frames up to the next time it states
/// are read too early.
#[test]
fn audio_after_a_gap_keeps_its_time_where_ffmpeg_loses_it() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("gap");
    let dir = &owner.0;
    let (output, reference) = (dir.join("out.ts"), dir.join("reference.ts"));
    for rate in [48_000, 44_100] {
        let source = dir.join(format!("{rate}.mp4"));
        run(Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=96x64:rate=25:duration=1")
            .args(["-f", "lavfi", "-i"])
            .arg(format!("sine=sample_rate={rate}:duration=1"))
            .args(["-af", "aselect=not(between(t\\,0.08\\,0.15))"])
            .args(["-c:v", "libx264", "-threads:v", "1", "-bf", "0"])
            .args(["-c:a", "aac", "-aac_pns", "0", "-b:a", "32k"])
            .arg(&source));
        let args = ["-y", "-i", source.to_str().unwrap(), "-c", "copy"];
        success(core(
            &[&args[..], &[output.to_str().unwrap()]].concat(),
            None,
        ));
        run(Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(args)
            .arg(&reference));
        check_transport(&output);

        let stream = |path: &Path, index: u64| -> Vec<(f64, String)> {
            let fields = fields(&ffprobe, path);
            let packets = fields["packets"].as_array().unwrap().iter();
            packets
                .filter(|packet| packet["stream_index"] == index)
                .map(|packet| {
                    let time = packet["pts_time"].as_str().unwrap();
                    let hash = packet["data_hash"].as_str().unwrap();
                    (time.parse().unwrap(), hash.to_owned())
                })
                .collect()
        };
        assert_eq!(stream(&output, 0), stream(&reference, 0), "{rate}");
        let (ours, theirs) = (stream(&output, 1), stream(&reference, 1));
        let hashes = |packets: &[(f64, String)]| -> Vec<String> {
            packets.iter().map(|packet| packet.1.clone()).collect()
        };
        assert_eq!(hashes(&ours), hashes(&theirs), "{rate}");
        // The first video frame is at the source's time 0.
        let shift = stream(&output, 0)[0].0 - stream(&source, 0)[0].0;
        let worst = |packets: &[(f64, String)]| {
            let source = stream(&source, 1);
            assert_eq!(packets.len(), source.len());
            let errors = packets.iter().zip(&source);
            errors
                .map(|(packet, source)| (packet.0 - source.0 - shift).abs())
                .fold(0.0, f64::max)
        };
        assert!(worst(&ours) < 0.000_05, "{rate}: {}", worst(&ours));
        assert!(worst(&theirs) > 0.05, "{rate}: {}", worst(&theirs));
    }
}

/// The frames before a gap are sent before the first of them is decoded, also
/// where the next clock comes with a video frame after the gap, or where no
/// video is left.
#[test]
fn audio_before_a_gap_is_sent_in_time() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let owner = scratch("held");
    let dir = &owner.0;
    let (source, output) = (dir.join("source.mp4"), dir.join("out.ts"));
    let slow = ["-bf", "0", "-b:a", "64k"];
    let fast = ["-bf", "2", "-g", "15", "-b:a", "16k", "-use_editlist", "0"];
    let gaps = "between(t,2.773,2.776)+between(t,0.579,0.919)+between(t,0.505,0.845)+between(t,2.836,2.936)";
    let after = "between(t,1.245,2.445)+between(t,0.638,0.978)";
    for (rate, length, hertz, duration, gap, options) in [
        (10, 4, 48_000, 4, "between(t,1,1.3)", &slow[..]),
        (60, 1, 8_000, 3, gaps, &fast),
        (25, 1, 96_000, 3, after, &[&slow[..], &fast[6..]].concat()),
    ] {
        run(Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=size=96x64:rate={rate}:duration={length}"))
            .args(["-f", "lavfi", "-i"])
            .arg(format!("anoisesrc=a=.5:r={hertz}:d={duration}:s=1"))
            .arg("-af")
            .arg(format!("aselect='not({gap})'"))
            .args(["-c:v", "libx264", "-threads:v", "1", "-c:a", "aac"])
            .args(options)
            .args(["-movie_timescale", "1000"])
            .arg(&source));
        let args = ["-y", "-i", source.to_str().unwrap(), "-c", "copy"];
        success(core(
            &[&args[..], &[output.to_str().unwrap()]].concat(),
            None,
        ));
        check_transport(&output);
    }
}

/// Files that do not start at 0 or with a whole tick, an audio that ends long
/// before a cut, and parameter sets of pictures with buffering periods.
#[test]
fn starts_cuts_and_parameter_sets_match_the_pinned_ffmpeg() {
    let Some((ffmpeg, ffprobe)) = tools() else {
        return;
    };
    let owner = scratch("starts");
    let dir = &owner.0;
    let made = |name: &str, inputs: &[&str], options: &[&str]| {
        let path = dir.join(name);
        run(Command::new(&ffmpeg)
            .current_dir(dir)
            .args(["-nostdin", "-v", "error"])
            .args(inputs)
            .args(options)
            .arg(&path));
        name.to_owned()
    };
    let encoded = |name: &str, rate: &str, duration: u32, sound: &str, options: &[&str]| {
        let picture = format!("testsrc2=size=96x64:rate={rate}:duration={duration}");
        let mut inputs = vec!["-f", "lavfi", "-i", &picture];
        if !sound.is_empty() {
            inputs.extend(["-f", "lavfi", "-i", sound]);
        }
        let common = ["-c:v", "libx264", "-threads:v", "1", "-c:a", "aac"];
        made(name, &inputs, &[&common, options].concat())
    };
    let plain = encoded(
        "plain.mp4",
        "30000/1001",
        2,
        "sine=sample_rate=44100:duration=2",
        &[],
    );
    let short = encoded(
        "short.mp4",
        "25",
        5,
        "sine=sample_rate=48000:duration=1",
        &[],
    );
    let offset = |name: &str, first: &[&str], second: &[&str]| {
        let inputs = [first, &["-i", &plain], second, &["-i", &plain]].concat();
        let options = ["-map", "0:v", "-map", "1:a", "-c", "copy"];
        made(
            name,
            &inputs,
            &[&options[..], &["-movie_timescale", "1000"]].concat(),
        )
    };
    let hrd = "nal-hrd=vbr:vbv-maxrate=1000:vbv-bufsize=1000";
    let sources = [
        // The first frame is shown after 0.
        encoded("film.mp4", "24000/1001", 2, "", &["-use_editlist", "0"]),
        encoded("fast.mp4", "60000/1001", 2, "", &["-use_editlist", "0"]),
        encoded(
            "coarse.mp4",
            "25",
            2,
            "sine=sample_rate=24000:duration=2",
            &[
                "-video_track_timescale",
                "1000",
                "-avoid_negative_ts",
                "make_non_negative",
            ],
        ),
        // An empty edit that is no whole number of ticks, and all streams late.
        offset("sound-late.mp4", &[], &["-itsoffset", "0.1"]),
        offset("picture-late.mp4", &["-itsoffset", "0.021"], &[]),
        // Without the audio, the video still starts after 0.
        offset("picture-later.mp4", &["-itsoffset", "0.5"], &[]),
        made(
            "all-late.mp4",
            &["-itsoffset", "0.7", "-i", &plain],
            &["-c", "copy"],
        ),
        // The audio ends 1.5 s and 2 s before the cut.
        made(
            "encoded-cut.mp4",
            &["-ss", "2.5", "-i", &short],
            &["-c:v", "libx264", "-threads:v", "1", "-c:a", "copy"],
        ),
        made(
            "copied-cut.mp4",
            &["-ss", "3", "-i", &short],
            &["-c", "copy"],
        ),
        encoded("intra.mp4", "25", 1, "", &["-g", "1", "-x264-params", hrd]),
    ];
    let (output, reference) = (dir.join("out.ts"), dir.join("reference.ts"));
    for source in &sources {
        for options in [&[][..], &["-bsf:v", "h264_mp4toannexb"], &["-an"]] {
            let source = dir.join(source);
            let args = [
                &["-y", "-i", source.to_str().unwrap(), "-c", "copy"],
                options,
            ]
            .concat();
            success(core(
                &[&args[..], &[output.to_str().unwrap()]].concat(),
                None,
            ));
            run(Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error"])
                .args(&args)
                .arg(&reference));
            // The place of the last audio differs.
            let (ours, theirs) = (fields(&ffprobe, &output), fields(&ffprobe, &reference));
            let case = format!("{} {options:?}", source.display());
            assert_eq!(by_stream(ours), by_stream(theirs), "{case}");
            check_transport(&output);
        }
    }
}

/// An output that cannot be written is an error, not a reason to start FFmpeg.
#[cfg(unix)]
#[test]
fn a_failed_write_keeps_the_destination_and_starts_no_fallback() {
    let Some((ffmpeg, _)) = tools() else {
        return;
    };
    let owner = scratch("write");
    let dir = &owner.0;
    let input = dir.join("input.mp4");
    fixture(&ffmpeg, &input, "30", "0", false, 60);
    std::fs::write(dir.join("out.ts"), b"existing destination").unwrap();
    let before = snapshot(dir);
    // Files of at most one block, and an error past that instead of a signal.
    let result = Command::new("sh")
        .current_dir(dir)
        .args(["-c", "trap '' XFSZ; ulimit -f 1; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_coreav"))
        .args(["ffmpeg", "-y", "-i", "input.mp4", "-c", "copy", "out.ts"])
        .env("COREAV_FALLBACK", &ffmpeg)
        .output()
        .unwrap();
    assert_eq!(
        result.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(snapshot(dir) == before, "a failed write left something");
}
