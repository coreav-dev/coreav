//! `-bsf:a aac_adtstoasc` on a join changes nothing for AAC without ADTS
//! headers, and any other bitstream filter reaches the exact fallback.
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "support/concat_output.rs"]
mod concat_output;

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `mp4`, whose `moov` is last, with another AudioSpecificConfig.
fn configured(mp4: &[u8], config: &[u8]) -> Vec<u8> {
    let esds = mp4.windows(4).position(|w| w == b"esds").unwrap();
    // The last size bytes of the ES, DecoderConfig and DecSpecificInfo
    // descriptors as FFmpeg writes them (ISO/IEC 14496-1 7.2.6).
    let sizes = [esds + 12, esds + 20, esds + 38];
    let start = esds + 39;
    let end = start + usize::from(mp4[sizes[2]]);
    let mut mp4 = mp4.to_vec();
    for size in sizes {
        mp4[size] = u8::try_from(usize::from(mp4[size]) + config.len() + start - end).unwrap();
    }
    for name in [
        b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd", b"mp4a", b"esds",
    ] {
        let at = mp4[..start].windows(4).rposition(|w| w == name).unwrap() - 4;
        let size = u32::from_be_bytes(mp4[at..at + 4].try_into().unwrap());
        let size = usize::try_from(size).unwrap() + config.len() + start - end;
        mp4[at..at + 4].copy_from_slice(&u32::try_from(size).unwrap().to_be_bytes());
    }
    mp4.splice(start..end, config.iter().copied());
    mp4
}

/// An AudioSpecificConfig (ISO/IEC 14496-3 1.6.2.1) of 48 kHz mono audio, with
/// `core` inside the signalling of SBR or PS if it is given, and then `rest`.
fn audio_config(object_type: u8, core: Option<u8>, rest: &[u8]) -> Vec<u8> {
    let name = |object_type: u8| match object_type.checked_sub(32) {
        Some(escaped) => format!("11111{escaped:06b}"),
        None => format!("{object_type:05b}"),
    };
    let mut bits = name(object_type) + "00110001";
    if let Some(core) = core {
        bits += "0011";
        bits += &name(core);
    }
    while bits.len() % 8 != 0 {
        bits.push('0');
    }
    let bytes = (0..bits.len()).step_by(8);
    let mut config: Vec<u8> = bytes
        .map(|at| u8::from_str_radix(&bits[at..at + 8], 2).unwrap())
        .collect();
    config.extend(rest);
    config
}

#[test]
fn aac_filter_takes_only_the_object_types_read_as_aac() {
    let pair = test_oracle::require();
    let ffmpeg = pair.ffmpeg().to_path_buf();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ffmpeg-aac-filter-types-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let owner = FixtureDir(path);
    let dir = &owner.0;
    let generated = Command::new(&ffmpeg)
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=64x48:rate=25:duration=0.32")
        .args(["-f", "lavfi", "-i"])
        .arg("sine=frequency=751:sample_rate=48000:duration=0.298666667")
        .args(["-c:v", "libx264", "-threads:v", "1", "-bf", "0"])
        .args(["-pix_fmt", "yuv420p", "-c:a", "aac", "-use_editlist", "0"])
        .arg(dir.join("source.mp4"))
        .output()
        .unwrap();
    assert!(generated.status.success(), "{generated:?}");
    let source = std::fs::read(dir.join("source.mp4")).unwrap();
    std::fs::write(dir.join("list.txt"), "file 'changed.mp4'\n").unwrap();
    let join = |program: &mut Command, filtered: bool| {
        let _ = std::fs::remove_file(dir.join("out.mp4"));
        let filter: &[&str] = if filtered {
            &["-bsf:a", "aac_adtstoasc"]
        } else {
            &[]
        };
        let result = program
            .args(["-y", "-f", "concat", "-i", "list.txt", "-c", "copy"])
            .args(filter)
            .arg("out.mp4")
            .current_dir(dir)
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .output()
            .unwrap();
        (result, std::fs::read(dir.join("out.mp4")).ok())
    };
    let pinned = || {
        let mut program = Command::new(&ffmpeg);
        program.args(["-nostdin", "-v", "error"]);
        program
    };
    let native = || {
        let mut program = Command::new(env!("CARGO_BIN_EXE_coreav"));
        program.args(["--strict-safe", "ffmpeg"]);
        program
    };
    // FFmpeg takes object type 36 for ALS only with an ALS header (ISO/IEC
    // 14496-3 11.6.1).
    let mut als = b"ALS\0\0\0\xbb\x80\0\0\x38\x40".to_vec();
    als.resize(26, 0);
    let zero = [0; 3];
    let alone = (1..96).filter(|t| ![5, 29, 31].contains(t));
    let cases = alone
        .map(|object_type| (object_type, None, &zero[..]))
        .chain([(36, None, &als[..])])
        .chain([5, 29].into_iter().flat_map(|signalled| {
            [2, 23, 29, 34, 36, 42].map(|core| (signalled, Some(core), &zero[..]))
        }));
    for (object_type, core, rest) in cases {
        let case = format!("{object_type}, {core:?}, {} bytes", rest.len());
        let config = audio_config(object_type, core, rest);
        std::fs::write(dir.join("changed.mp4"), configured(&source, &config)).unwrap();
        let (result, unfiltered) = join(&mut native(), false);
        assert!(result.status.success(), "{case}: {result:?}");
        let (result, output) = join(&mut native(), true);
        if [1, 2, 3, 4, 23, 39].contains(&core.unwrap_or(object_type)) {
            assert!(result.status.success(), "{case}: {result:?}");
            assert!(output == unfiltered, "{case}");
            let (plain, plain_file) = join(&mut pinned(), false);
            let (filtered, filtered_file) = join(&mut pinned(), true);
            assert!(plain.status.success(), "{case}: {plain:?}");
            assert!(filtered.status.success(), "{case}: {filtered:?}");
            assert!(plain_file == filtered_file, "{case}");
        } else {
            assert_eq!(result.status.code(), Some(4), "{case}: {result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("bitstream filters"));
            assert!(output.is_none(), "{case}");
        }
        if rest.len() == als.len() {
            let (plain, _) = join(&mut pinned(), false);
            let (filtered, _) = join(&mut pinned(), true);
            assert!(plain.status.success(), "{case}: {plain:?}");
            assert!(!filtered.status.success(), "{case}: {filtered:?}");
        }
    }
}

#[test]
fn aac_filter_is_an_exact_concat_identity_or_preserved_fallback() {
    let pair = test_oracle::require();
    let ffmpeg = pair.ffmpeg().to_path_buf();
    let ffprobe = pair.ffprobe().to_path_buf();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ffmpeg-aac-filter-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let owner = FixtureDir(path);
    let dir = &owner.0;
    for (name, frequency) in [("first", "751"), ("second", "599")] {
        let generated = Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=64x48:rate=25:duration=0.32",
                "-f",
                "lavfi",
                "-i",
            ])
            .arg(format!(
                "sine=frequency={frequency}:sample_rate=48000:duration=0.298666667"
            ))
            .args([
                "-c:v",
                "libx264",
                "-threads:v",
                "1",
                "-bf",
                "0",
                "-g",
                "8",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
                "-use_editlist",
                "0",
            ])
            .arg(dir.join(format!("{name}.mp4")))
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
    }
    let list = dir.join("concat.txt");
    std::fs::write(&list, "file 'first.mp4'\nfile 'second.mp4'\n").unwrap();
    let bin = env!("CARGO_BIN_EXE_coreav");
    let check_plain = |args: &[&str], output: &Path, reference: &Path, case: &str| {
        for existing in [false, true] {
            if existing {
                std::fs::write(output, b"existing output").unwrap();
                std::fs::write(reference, b"existing output").unwrap();
            }
            let pin = Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-y"])
                .args(args)
                .arg(reference)
                .output()
                .unwrap();
            assert!(pin.status.code().is_some());
            let entries = std::fs::read_dir(dir).unwrap().count();
            let strict = Command::new(bin)
                .args(["--strict-safe", "ffmpeg", "-y"])
                .args(args)
                .arg(output)
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(0),
                "{}",
                String::from_utf8_lossy(&strict.stderr)
            );
            assert!(strict.stdout.is_empty());
            assert!(pin.status.success());
            let list = Path::new(args.windows(2).find(|args| args[0] == "-i").unwrap()[1]);
            concat_output::compare(&ffmpeg, &ffprobe, output, reference, list, case);
            assert_eq!(
                std::fs::read_dir(dir).unwrap().count(),
                entries + usize::from(!existing && output.exists())
            );
            if output.exists() {
                std::fs::remove_file(output).unwrap();
            }
            if reference.exists() {
                std::fs::remove_file(reference).unwrap();
            }
        }
    };
    for video_only in [false, true] {
        let output = dir.join("output.mp4");
        let reference = dir.join("reference.mp4");
        let ordinary = dir.join("ordinary.mp4");
        let plain_reference = dir.join("plain-reference.mp4");
        let mut args = vec![
            "-y",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-bsf:a",
            "aac_adtstoasc",
            "-c",
            "copy",
        ];
        if video_only {
            args.push("-an");
        }
        let pin = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(&args)
            .arg(&reference)
            .output()
            .unwrap();
        assert!(
            pin.status.success(),
            "{}",
            String::from_utf8_lossy(&pin.stderr)
        );
        let plain: Vec<_> = args
            .iter()
            .copied()
            .filter(|arg| !matches!(*arg, "-bsf:a" | "aac_adtstoasc"))
            .collect();
        let unfiltered_pin = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(&plain)
            .arg(&plain_reference)
            .output()
            .unwrap();
        assert!(unfiltered_pin.status.success());
        assert_eq!(
            std::fs::read(&reference).unwrap(),
            std::fs::read(&plain_reference).unwrap()
        );
        check_plain(
            &plain,
            &ordinary,
            &plain_reference,
            if video_only {
                "filter-video"
            } else {
                "filter-av"
            },
        );
        check_plain(
            &args[1..],
            &output,
            &reference,
            if video_only {
                "filter-video"
            } else {
                "filter-av"
            },
        );
        let native = |args: &[&str], output: &Path| {
            let result = Command::new(bin)
                .args(["--strict-safe", "ffmpeg", "-y"])
                .args(args)
                .arg(output)
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            let bytes = std::fs::read(output).unwrap();
            std::fs::remove_file(output).unwrap();
            bytes
        };
        assert_eq!(native(&args[1..], &output), native(&plain, &ordinary));
    }
    let alac = dir.join("alac.mp4");
    let generated = Command::new(&ffmpeg)
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=25:duration=0.32",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=751:sample_rate=48000:duration=0.32",
            "-c:v",
            "libx264",
            "-threads:v",
            "1",
            "-bf",
            "0",
            "-g",
            "8",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "alac",
            "-shortest",
            "-use_editlist",
            "0",
        ])
        .arg(&alac)
        .output()
        .unwrap();
    assert!(generated.status.success());
    let alac_list = dir.join("alac.txt");
    std::fs::write(&alac_list, "file 'alac.mp4'\nfile 'alac.mp4'\n").unwrap();
    let position = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "packet=pos",
            "-of",
            "json",
        ])
        .arg(dir.join("second.mp4"))
        .output()
        .unwrap();
    assert!(position.status.success());
    let position: Value = serde_json::from_slice(&position.stdout).unwrap();
    let at = position["packets"][0]["pos"]
        .as_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let mut transport = std::fs::read(dir.join("second.mp4")).unwrap();
    transport[at..at + 2].copy_from_slice(&[0xff, 0xf1]);
    std::fs::write(dir.join("transport-like.mp4"), transport).unwrap();
    let transport_list = dir.join("transport.txt");
    std::fs::write(
        &transport_list,
        "file 'first.mp4'\nfile 'transport-like.mp4'\n",
    )
    .unwrap();
    let mut unconfigured = std::fs::read(dir.join("first.mp4")).unwrap();
    let esds = unconfigured.windows(4).position(|w| w == b"esds").unwrap();
    // DecSpecificInfoTag (ISO/IEC 14496-1 7.2.2.1), and the first size byte.
    let tag = unconfigured[esds..]
        .windows(2)
        .position(|w| w == [0x05, 0x80])
        .unwrap();
    unconfigured[esds + tag] = 0x7f;
    std::fs::write(dir.join("unconfigured.mp4"), unconfigured).unwrap();
    let unconfigured_list = dir.join("unconfigured.txt");
    std::fs::write(&unconfigured_list, "file 'unconfigured.mp4'\n").unwrap();
    let unfiltered = dir.join("unconfigured-native.mp4");
    let result = Command::new(bin)
        .args(["--strict-safe", "ffmpeg", "-f", "concat", "-i"])
        .arg(&unconfigured_list)
        .args(["-c", "copy"])
        .arg(&unfiltered)
        .env_remove("COREAV_FALLBACK_ACTIVE")
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let audio = |file: &Path| {
        let packets = Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "a", "-show_entries"])
            .args(["packet=size", "-of", "csv=p=0"])
            .arg(file)
            .output()
            .unwrap();
        String::from_utf8(packets.stdout).unwrap()
    };
    assert!(!audio(&unfiltered).trim().is_empty());
    assert_eq!(
        audio(&unfiltered).trim(),
        audio(&dir.join("unconfigured.mp4")).trim()
    );
    for (list, name) in [(&alac_list, "alac"), (&transport_list, "transport")] {
        check_plain(
            &[
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                list.to_str().unwrap(),
                "-c",
                "copy",
            ],
            &dir.join(format!("{name}-native.mp4")),
            &dir.join(format!("{name}-reference.mp4")),
            if name == "alac" {
                "filter-alac"
            } else {
                "filter-transport-like"
            },
        );
    }
    for (file, filter) in [
        ("other.ts", &[][..]),
        ("other.mkv", &[]),
        ("other.avi", &["-bsf:v", "h264_mp4toannexb"]),
    ] {
        let copied = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(dir.join("second.mp4"))
            .args(["-c", "copy"])
            .args(filter)
            .arg(dir.join(file))
            .output()
            .unwrap();
        assert!(copied.status.success(), "{copied:?}");
    }
    std::fs::write(dir.join("empty.mp4"), b"").unwrap();
    let whole = std::fs::read(dir.join("second.mp4")).unwrap();
    std::fs::write(dir.join("cut.mp4"), &whole[..whole.len() / 2]).unwrap();
    let failing_lists = [
        "other.ts",
        "other.mkv",
        "other.avi",
        "missing.mp4",
        "empty.mp4",
        "cut.mp4",
    ]
    .map(|file| {
        let list = dir.join(format!("{file}.txt"));
        std::fs::write(&list, format!("file 'first.mp4'\nfile '{file}'\n")).unwrap();
        list
    });
    // A listed file in no format that CoreAV reads is left to FFmpeg.
    for (list, code) in failing_lists.iter().zip([1, 1, 4, 3, 4, 1]) {
        let fallback = if code == 4 {
            Path::new("none")
        } else {
            &ffmpeg
        };
        let unfiltered = Command::new(bin)
            .args(["ffmpeg", "-y", "-f", "concat", "-i"])
            .arg(list)
            .args(["-c", "copy"])
            .arg(dir.join("unfiltered.mp4"))
            .env("COREAV_FALLBACK", fallback)
            .env_remove("COREAV_STRICT_SAFE")
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .output()
            .unwrap();
        assert_eq!(unfiltered.status.code(), Some(code), "{unfiltered:?}");
        assert!(!dir.join("unfiltered.mp4").exists());
    }
    let mut layer3 = std::fs::read(dir.join("first.mp4")).unwrap();
    // The AudioSpecificConfig follows its tag and four size bytes; these bits
    // name object type 34.
    layer3[esds + tag + 5..esds + tag + 7].copy_from_slice(&[0xf8, 0x46]);
    std::fs::write(dir.join("layer3.mp4"), layer3).unwrap();
    let layer3_list = dir.join("layer3.txt");
    std::fs::write(&layer3_list, "file 'layer3.mp4'\n").unwrap();
    let output = dir.join("refused output.mp4");
    let reference = dir.join("refused reference.mp4");
    let ordinary_input = dir.join("first.mp4");
    let cases = [
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            alac_list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            transport_list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            unconfigured_list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            layer3_list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[0].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[1].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[2].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[3].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[4].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            failing_lists[5].to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "null",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc,aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc=1",
        ],
        vec![
            "-bsf:a",
            "aac_adtstoasc",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:v",
            "h264_mp4toannexb",
        ],
        vec![
            "-i",
            ordinary_input.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a",
            "aac_adtstoasc",
        ],
        vec![
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            list.to_str().unwrap(),
            "-c",
            "copy",
            "-bsf:a:0",
            "aac_adtstoasc",
        ],
    ];
    for (index, args) in cases.iter().enumerate() {
        for existing in [false, true] {
            for path in [&output, &reference] {
                if existing {
                    std::fs::write(path, b"existing output").unwrap();
                }
            }
            let pin = Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-y"])
                .args(args)
                .arg(&reference)
                .output()
                .unwrap();
            assert!(pin.status.code().is_some());
            let entries = std::fs::read_dir(dir).unwrap().count();
            let strict = Command::new(bin)
                .args(["--strict-safe", "ffmpeg", "-y"])
                .args(args)
                .arg(&output)
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .output()
                .unwrap();
            assert_eq!(
                strict.status.code(),
                Some(4),
                "{args:?}: {}",
                String::from_utf8_lossy(&strict.stderr)
            );
            assert!(strict.stdout.is_empty());
            if index < 4 {
                assert!(String::from_utf8_lossy(&strict.stderr).contains("bitstream filters"));
            }
            if existing {
                assert_eq!(std::fs::read(&output).unwrap(), b"existing output");
            } else {
                assert!(!output.exists());
            }
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), entries);
            let fallback = Command::new(bin)
                .args(["ffmpeg", "-y"])
                .args(args)
                .arg(&output)
                .env("COREAV_FALLBACK", &ffmpeg)
                .env_remove("COREAV_STRICT_SAFE")
                .env_remove("COREAV_FALLBACK_ACTIVE")
                .output()
                .unwrap();
            assert_eq!(
                fallback.status.code(),
                pin.status.code(),
                "{args:?}: {}",
                String::from_utf8_lossy(&fallback.stderr)
            );
            assert_eq!(output.exists(), reference.exists());
            if output.exists() {
                assert_eq!(
                    std::fs::read(&output).unwrap(),
                    std::fs::read(&reference).unwrap(),
                    "{args:?}"
                );
            }
            for path in [&output, &reference] {
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mock = dir.join("fallback-bin");
            std::fs::create_dir_all(&mock).unwrap();
            let program = mock.join("ffmpeg");
            std::fs::write(&program, "#!/bin/sh\nprintf '%s\\0' \"$@\"\nexit 19\n").unwrap();
            std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
            let replay = Command::new(bin)
                .args(["ffmpeg", "-y"])
                .args(args)
                .arg(&output)
                .env_clear()
                .env("PATH", &mock)
                .output()
                .unwrap();
            assert_eq!(replay.status.code(), Some(19));
            let expected = std::iter::once("-hide_banner")
                .chain(std::iter::once("-y"))
                .chain(args.iter().copied())
                .chain(std::iter::once(output.to_str().unwrap()))
                .flat_map(|arg| arg.bytes().chain([0]))
                .collect::<Vec<_>>();
            assert_eq!(replay.stdout, expected);
            assert!(!output.exists());
        }
    }
}

/// Where each audio packet of `file` is, and its size.
fn audio_packets(ffprobe: &Path, file: &Path) -> Vec<(usize, usize)> {
    let listed = Command::new(ffprobe)
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "packet=pos,size", "-of", "json"])
        .arg(file)
        .output()
        .unwrap();
    assert!(listed.status.success());
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let number = |packet: &Value, key: &str| packet[key].as_str().unwrap().parse().unwrap();
    let packets = listed["packets"].as_array().unwrap().iter();
    packets
        .map(|p| (number(p, "pos"), number(p, "size")))
        .collect()
}

/// The filter changes a packet, wherever it is, that starts with twelve one
/// bits or has a single byte, and no other. The first packet of the list is
/// left out: FFmpeg changes it without the filter too.
#[test]
fn aac_filter_refuses_every_packet_the_pinned_ffmpeg_changes() {
    let pair = test_oracle::require();
    let ffmpeg = pair.ffmpeg().to_path_buf();
    let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("ffmpeg-aac-filter-packets-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let owner = FixtureDir(path);
    let dir = &owner.0;
    for (name, codec) in [("first", "aac"), ("second", "aac"), ("alac", "alac")] {
        let generated = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=64x48:rate=25:duration=0.32")
            .args(["-f", "lavfi", "-i"])
            .arg("sine=frequency=751:sample_rate=48000:duration=0.298666667")
            .args(["-c:v", "libx264", "-threads:v", "1", "-bf", "0", "-g", "8"])
            .args(["-pix_fmt", "yuv420p", "-shortest", "-use_editlist", "0"])
            .args(["-c:a", codec])
            .arg(dir.join(format!("{name}.mp4")))
            .output()
            .unwrap();
        assert!(generated.status.success(), "{generated:?}");
    }
    let originals = ["first", "second"].map(|name| {
        let file = dir.join(format!("{name}.mp4"));
        let packets = audio_packets(pair.ffprobe(), &file);
        (std::fs::read(file).unwrap(), packets)
    });
    let last = originals[0].1.len() - 1;
    let (_, shortest) = originals[1].1[last];
    assert!((2..200).contains(&shortest), "{shortest}");
    let join = |program: &mut Command, files: [&str; 2], options: &[&str], output: &str| {
        let list = files.map(|file| format!("file '{file}'\n")).concat();
        std::fs::write(dir.join("list.txt"), list).unwrap();
        let _ = std::fs::remove_file(dir.join(output));
        let result = program
            .args(["-y", "-f", "concat", "-i", "list.txt", "-c", "copy"])
            .args(options)
            .arg(output)
            .current_dir(dir)
            .env("COREAV_FALLBACK", &ffmpeg)
            .env_remove("COREAV_STRICT_SAFE")
            .env_remove("COREAV_FALLBACK_ACTIVE")
            .output()
            .unwrap();
        (result, std::fs::read(dir.join(output)).ok())
    };
    let pinned = || {
        let mut program = Command::new(&ffmpeg);
        program.args(["-nostdin", "-v", "error"]);
        program
    };
    let native = |strict: bool| {
        let mut program = Command::new(env!("CARGO_BIN_EXE_coreav"));
        program
            .args(strict.then_some("--strict-safe"))
            .arg("ffmpeg");
        program
    };
    let filter = ["-bsf:a", "aac_adtstoasc"];
    let cases: &[(usize, usize, &[u8], bool)] = &[
        (0, 1, &[0xff, 0xf1], true),
        (0, 5, &[0xff, 0xf0], true),
        (1, last - 1, &[0xff, 0xf9], true),
        (1, last, &[0xff, 0xff], true),
        (0, last, &[0xe0], true),
        (1, last, &[0x21], true),
        (0, 5, &[0xff, 0xe0], false),
        (1, 0, &[0xff, 0xef], false),
    ];
    for &(file, packet, start, refused) in cases {
        let case = format!("file {file}, packet {packet}, {start:02x?}");
        for (index, (original, packets)) in originals.iter().enumerate() {
            let mut bytes = original.clone();
            if index == file {
                let (at, size) = packets[packet];
                bytes[at..at + start.len()].copy_from_slice(start);
                if start.len() == 1 {
                    let sizes: Vec<u8> = packets
                        .iter()
                        .flat_map(|p| u32::try_from(p.1).unwrap().to_be_bytes())
                        .collect();
                    let table = bytes.windows(sizes.len()).position(|w| w == sizes).unwrap();
                    let entry = table + 4 * packet;
                    assert_eq!(bytes[entry + 3], u8::try_from(size).unwrap());
                    bytes[entry + 3] = 1;
                }
            }
            std::fs::write(dir.join(format!("changed-{index}.mp4")), bytes).unwrap();
        }
        let files = ["changed-0.mp4", "changed-1.mp4"];
        let (plain, plain_file) = join(&mut pinned(), files, &[], "pinned.mp4");
        let (filtered, filtered_file) = join(&mut pinned(), files, &filter, "pinned.mp4");
        assert!(
            plain.status.success() && filtered.status.success(),
            "{case}"
        );
        assert_eq!(plain_file != filtered_file, refused, "{case}");
        let (result, unfiltered) = join(&mut native(true), files, &[], "native.mp4");
        assert!(result.status.success(), "{case}: {result:?}");
        let (result, output) = join(&mut native(true), files, &filter, "native.mp4");
        if refused {
            assert_eq!(result.status.code(), Some(4), "{case}: {result:?}");
            assert!(String::from_utf8_lossy(&result.stderr).contains("bitstream filters"));
            assert!(output.is_none(), "{case}");
            let (result, output) = join(&mut native(false), files, &filter, "native.mp4");
            assert!(result.status.success(), "{case}: {result:?}");
            assert!(output == filtered_file, "{case}");
        } else {
            assert!(result.status.success(), "{case}: {result:?}");
            assert!(output == unfiltered, "{case}");
        }
    }
    let files = ["alac.mp4", "alac.mp4"];
    let (_, unfiltered) = join(&mut native(true), files, &["-an"], "native.mp4");
    let options = [&filter[..], &["-an"]].concat();
    let (result, output) = join(&mut native(true), files, &options, "native.mp4");
    assert!(result.status.success(), "{result:?}");
    assert!(output.is_some() && output == unfiltered);
}
