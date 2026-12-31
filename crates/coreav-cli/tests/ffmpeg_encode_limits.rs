//! `-frames:v` and `-t` on an encoded MP4 output end the video and the
//! encoded audio where the pinned FFmpeg ends them.
#![cfg(all(
    feature = "native-h264",
    feature = "aac",
    any(target_os = "linux", target_os = "macos")
))]
#![allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]

#[path = "../../../test-support/oracle.rs"]
mod test_oracle;

#[path = "support/bounded.rs"]
mod bounded;

mod encoded_mp4;

use std::path::Path;

use encoded_mp4::{Fixture, ffmpeg, movie_timing, native, observed, probe};

/// Sources whose audio frames line up with the video's end at different
/// points: 10 and 30 frames a second beside 48 and 44.1 kHz AAC, audio
/// longer than the video, audio that ends just before, at and just after
/// the third frame's end, 60 frames a second, and a copy whose first
/// presented video frame starts before its presentation, and one frame a
/// second on a clock whose two-frame reorder delay passes 32 bits.
fn fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(&format!("encode-limits-{name}"));
    let dir = &fixture.0;
    let sources = [
        ("ten.mp4", 10, "2", 48_000, "2"),
        ("thirty.mp4", 30, "2", 44_100, "2"),
        ("longer.mp4", 10, "1", 48_000, "2"),
        ("before.mp4", 10, "2", 48_000, "0.299"),
        ("at.mp4", 10, "2", 48_000, "0.3"),
        ("after.mp4", 10, "2", 48_000, "0.301"),
        ("sixty.mp4", 60, "1", 48_000, "1"),
    ];
    for (file, rate, video, hz, audio) in sources {
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=64x48:rate={rate}:duration={video}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=440:sample_rate={hz}:duration={audio}"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-aac_pns",
                "0",
                file,
            ],
            dir,
        );
    }
    ffmpeg(
        &["-ss", "0.55", "-i", "ten.mp4", "-c", "copy", "shifted.mp4"],
        dir,
    );
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "tone.wav",
        ],
        dir,
    );
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x48:rate=1:duration=3",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-video_track_timescale",
            "1500000000",
            "slow.mp4",
        ],
        dir,
    );
    fixture
}

#[test]
fn frame_and_time_limits_match_the_pinned_ffmpeg() {
    let fixture = fixture("match");
    let dir = &fixture.0;
    let cases: &[(&str, &[&str])] = &[
        ("ten.mp4", &["-frames:v", "3"]),
        ("ten.mp4", &["-frames:v", "1"]),
        ("ten.mp4", &["-frames:v", "19"]),
        ("ten.mp4", &["-frames:v", "20"]),
        ("ten.mp4", &["-vframes", "100"]),
        ("ten.mp4", &["-t", "1"]),
        ("ten.mp4", &["-t", "0.33"]),
        ("ten.mp4", &["-t", "0.123456"]),
        ("ten.mp4", &["-t", "3"]),
        ("ten.mp4", &["-an", "-frames:v", "3"]),
        ("ten.mp4", &["-an", "-t", "0.5"]),
        ("thirty.mp4", &["-frames:v", "2"]),
        ("thirty.mp4", &["-frames:v", "13"]),
        ("thirty.mp4", &["-t", "0.05"]),
        ("thirty.mp4", &["-t", "0.33"]),
        // The frame ends before the first whole AAC frame does.
        ("sixty.mp4", &["-frames:v", "1"]),
        ("longer.mp4", &["-frames:v", "5"]),
        ("longer.mp4", &["-frames:v", "10"]),
        ("longer.mp4", &["-frames:v", "11"]),
        ("longer.mp4", &["-t", "1.5"]),
        ("before.mp4", &["-frames:v", "3"]),
        ("at.mp4", &["-frames:v", "3"]),
        ("after.mp4", &["-frames:v", "3"]),
        ("ten.mp4", &["-t", "0.100001"]),
        ("ten.mp4", &["-t", "0.100048"]),
        ("ten.mp4", &["-t", "0.100049"]),
        ("ten.mp4", &["-t", "0.1000499"]),
        ("ten.mp4", &["-an", "-frames:v", "1"]),
        ("ten.mp4", &["-an", "-frames:v", "2"]),
        ("ten.mp4", &["-an", "-frames:v", "4"]),
        (
            "ten.mp4",
            &["-c:v", "copy", "-c:v", "libx264", "-frames:v", "3"],
        ),
    ];
    for (index, (source, options)) in cases.iter().enumerate() {
        let (mine, theirs) = (format!("native-{index}.mp4"), format!("oracle-{index}.mp4"));
        let result = native(dir, &[], source, options, &mine);
        assert!(result.status.success(), "{source} {options:?}: {result:?}");
        ffmpeg(
            &[&["-i", source], *options, &[theirs.as_str()]].concat(),
            dir,
        );
        assert_eq!(
            observed(dir, &mine),
            observed(dir, &theirs),
            "{source} {options:?}"
        );
    }
}

#[test]
fn unmatched_limits_refuse_without_touching_the_destination() {
    let fixture = fixture("refuse");
    let dir = &fixture.0;
    let cases: &[(&str, &[&str])] = &[
        ("ten.mp4", &["-c:a", "copy", "-t", "1"]),
        ("ten.mp4", &["-c:a", "copy", "-frames:v", "3"]),
        ("ten.mp4", &["-c", "copy", "-frames:v", "3"]),
        ("ten.mp4", &["-vn", "-frames:v", "3"]),
        ("ten.mp4", &["-frames:v", "3", "-t", "1"]),
        ("ten.mp4", &["-ss", "0.5", "-to", "1"]),
        ("ten.mp4", &["-t", "1", "-to", "1.5"]),
        ("ten.mp4", &["-frames:v", "0"]),
        ("ten.mp4", &["-fps_mode", "passthrough", "-t", "1"]),
        ("shifted.mp4", &["-frames:v", "1"]),
        ("shifted.mp4", &["-t", "0.7"]),
        ("slow.mp4", &["-an", "-frames:v", "3"]),
        (
            "ten.mp4",
            &["-c:v", "libx264", "-c:v", "copy", "-frames:v", "3"],
        ),
        (
            "ten.mp4",
            &[
                "-i",
                "thirty.mp4",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c",
                "copy",
                "-frames:v",
                "3",
            ],
        ),
        ("tone.wav", &["-frames:v", "3"]),
    ];
    for (source, options) in cases {
        let output = dir.join("kept.mp4");
        std::fs::write(&output, b"kept").unwrap();
        let result = native(dir, &[], source, options, "kept.mp4");
        assert_eq!(
            result.status.code(),
            Some(4),
            "{source} {options:?}: {result:?}"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("not supported by coreav ffmpeg"),
            "{source} {options:?}: {result:?}"
        );
        assert_eq!(
            std::fs::read(&output).unwrap(),
            b"kept",
            "{source} {options:?}"
        );
    }
}

/// A source whose edit ends inside its last frame: limits past its end keep
/// that end, as an encode without a limit does.
#[test]
fn limits_past_the_end_keep_the_end_of_the_source_edit() {
    let fixture = fixture("edit");
    let dir = &fixture.0;
    let mut source = std::fs::read(dir.join("ten.mp4")).unwrap();
    let elst = source.windows(4).position(|kind| kind == b"elst").unwrap();
    let duration = &mut source[elst + 12..elst + 16];
    assert_eq!(*duration, 96_000u32.to_be_bytes());
    duration.copy_from_slice(&93_600u32.to_be_bytes());
    std::fs::write(dir.join("edit.mp4"), source).unwrap();
    let limits: [&[&str]; 4] = [
        &[],
        &["-frames:v", "20"],
        &["-frames:v", "100"],
        &["-t", "4"],
    ];
    for options in limits {
        let options = [&["-an"], options].concat();
        let result = native(dir, &[], "edit.mp4", &options, "out.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        assert_eq!(
            movie_timing(&dir.join("out.mp4")),
            ["movie 39/20", "track 39/20", "edit 39/20 from 1/5"],
            "{options:?}"
        );
    }
}

/// The first frame presented starts an open GOP: the frames before it in the
/// edit are references of the ones after it.
#[test]
fn limits_after_a_leading_edit_in_an_open_gop_match_the_pinned_ffmpeg() {
    let fixture = Fixture::new("encode-limits-open");
    let dir = &fixture.0;
    let video = "testsrc2=size=64x48:rate=30000/1001:duration=2";
    let open = "open-gop=1:keyint=5:min-keyint=5:bframes=3:scenecut=0";
    let coded = ["-c:v", "libx264", "-x264-params", open, "open.mp4"];
    ffmpeg(&[&["-f", "lavfi", "-i", video], &coded[..]].concat(), dir);
    let mut source = std::fs::read(dir.join("open.mp4")).unwrap();
    let elst = source.windows(4).position(|kind| kind == b"elst").unwrap();
    let field = |at: usize| u32::from_be_bytes(source[at..at + 4].try_into().unwrap());
    let (duration, start) = (field(elst + 12), field(elst + 16));
    assert_eq!((duration, start), (60 * 1001, 2 * 1001));
    let cut = 15 * 1001;
    source[elst + 12..elst + 16].copy_from_slice(&(duration - cut).to_be_bytes());
    source[elst + 16..elst + 20].copy_from_slice(&(start + cut).to_be_bytes());
    std::fs::write(dir.join("edited.mp4"), source).unwrap();
    let limits: [&[&str]; 3] = [&["-t", "1.3"], &["-frames:v", "4"], &["-t", "9"]];
    for options in limits {
        let options = [&["-an"], options].concat();
        let result = native(dir, &[], "edited.mp4", &options, "native.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        ffmpeg(
            &[&["-i", "edited.mp4"], &options[..], &["oracle.mp4"]].concat(),
            dir,
        );
        assert_eq!(
            observed(dir, "native.mp4"),
            observed(dir, "oracle.mp4"),
            "{options:?}"
        );
    }
}

/// FFmpeg writes an edit list with every limit, also one that cuts nothing
/// and from a source without one.
#[test]
fn limits_on_a_source_without_an_edit_list_write_the_edit_ffmpeg_writes() {
    let fixture = Fixture::new("encode-limits-no-edit");
    let dir = &fixture.0;
    let video = "testsrc2=size=64x48:rate=10:duration=2";
    let coded = ["-c:v", "libx264", "-bf", "0", "-use_editlist", "0"];
    let input = ["-f", "lavfi", "-i", video];
    ffmpeg(&[&input, &coded[..], &["plain.mp4"]].concat(), dir);
    assert_eq!(
        movie_timing(&dir.join("plain.mp4")),
        ["movie 2/1", "track 2/1"]
    );
    let limits: [(&[&str], &str); 3] = [
        (&["-frames:v", "2"], "1/5"),
        (&["-preset", "ultrafast", "-t", "4"], "2/1"),
        (&["-frames:v", "99", "-preset", "ultrafast"], "2/1"),
    ];
    for (options, end) in limits {
        let options = [&["-an"], options].concat();
        let result = native(dir, &[], "plain.mp4", &options, "native.mp4");
        assert!(result.status.success(), "{options:?}: {result:?}");
        ffmpeg(
            &[&["-i", "plain.mp4"], &options[..], &["oracle.mp4"]].concat(),
            dir,
        );
        assert_eq!(
            observed(dir, "native.mp4"),
            observed(dir, "oracle.mp4"),
            "{options:?}"
        );
        assert_eq!(
            movie_timing(&dir.join("native.mp4")),
            [
                format!("movie {end}"),
                format!("track {end}"),
                format!("edit {end} from 0/1")
            ],
            "{options:?}"
        );
    }
}

#[test]
fn unlimited_encodes_keep_their_decode_times() {
    let fixture = fixture("unlimited");
    let dir = &fixture.0;
    let result = native(dir, &[], "slow.mp4", &["-an"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
}

/// The shape can come from the `pasp` box, the track header's size or the
/// stream, in that order, or from nowhere.
#[test]
fn an_ffv1_encode_states_the_pixel_shape_that_ffmpeg_finds() {
    let fixture = Fixture::new("ffv1-pixel-shape");
    let dir = &fixture.0;
    let input = "testsrc2=s=192x144:r=25:d=0.2,setsar";
    for (name, stream, header, keep_box) in [
        ("box", "16/11", None, true),
        ("header", "1/1", Some(256u32), false),
        ("header-only", "0", Some(256), false),
        ("stream", "4/3", Some(192), false),
        ("nowhere", "0", Some(192), false),
    ] {
        let source = ["-f", "lavfi", "-i", &format!("{input}={stream}")];
        let codec = ["-pix_fmt", "yuv420p", "-c:v", "libx264", "in.mp4"];
        ffmpeg(&[&source[..], &codec].concat(), dir);
        let mut bytes = std::fs::read(dir.join("in.mp4")).unwrap();
        let find = |bytes: &[u8], kind: &[u8]| bytes.windows(4).position(|found| found == kind);
        if let Some(width) = header {
            // Version 0: 76 bytes come before the width in 16.16 fixed point.
            let at = find(&bytes, b"tkhd").unwrap() + 80;
            bytes[at..at + 4].copy_from_slice(&(width << 16).to_be_bytes());
        }
        if let Some(at) = find(&bytes, b"pasp").filter(|_| !keep_box) {
            bytes[at..at + 4].copy_from_slice(b"free");
        }
        std::fs::write(dir.join("in.mp4"), bytes).unwrap();
        let result = native(dir, &[], "in.mp4", &["-c:v", "ffv1"], "ours.mkv");
        assert!(result.status.success(), "{name}: {result:?}");
        ffmpeg(&["-i", "in.mp4", "-c:v", "ffv1", "theirs.mkv"], dir);
        let [ours, theirs] = ["ours.mkv", "theirs.mkv"].map(|file| {
            let entries = "stream=width,height,sample_aspect_ratio,display_aspect_ratio";
            probe(dir, &["-show_entries", entries, "-of", "csv=p=0", file])
        });
        assert_eq!(ours, theirs, "{name}");
        let shape = match name {
            "box" => "16:11,64:33",
            "nowhere" => "N/A,N/A",
            _ => "4:3,16:9",
        };
        assert_eq!(theirs.trim(), format!("192,144,{shape}"), "{name}");
    }
}

/// `-s` is taken where it repeats the size of the container, or the stream's
/// if the output has it. The size before the cropping goes to FFmpeg, which
/// scales to it, except for HLS. The Matroska stream leaves out its cropping,
/// as some encoders do.
#[test]
fn an_encode_takes_a_size_that_the_container_or_the_stream_states() {
    let fixture = Fixture::new("encode-repeated-size");
    let dir = &fixture.0;
    for (size, crop, file) in [
        ("192x160", "crop-rect=0,0,14,14", "cropped.mp4"),
        ("192x152", "crop-rect=0,0,0,0", "whole.mp4"),
    ] {
        let input = format!("color=s={size}:r=25:d=0.4");
        let source = ["-f", "lavfi", "-i", &input, "-c:v", "libx264", "-bf", "0"];
        ffmpeg(&[&source[..], &["-x264-params", crop, file]].concat(), dir);
    }
    let bare = ["-c", "copy", "-bsf:v", "h264_metadata=crop_bottom=0"];
    ffmpeg(
        &[&["-i", "whole.mp4"], &bare[..], &["uncropped.mkv"]].concat(),
        dir,
    );
    for (source, size, code) in [
        ("cropped.mp4", "192x160", 4),
        ("cropped.mp4", "178x146", 0),
        ("cropped.mp4", "190x160", 4),
        ("uncropped.mkv", "192x160", 4),
        ("uncropped.mkv", "192x152", 0),
        ("uncropped.mkv", "190x152", 4),
    ] {
        let _ = std::fs::remove_file(dir.join("out.mp4"));
        let result = native(dir, &[], source, &["-s", size], "out.mp4");
        assert_eq!(
            result.status.code(),
            Some(code),
            "{source} {size}: {result:?}"
        );
        if code == 0 {
            let entries = ["-show_entries", "stream=width,height", "-of", "csv=p=0:s=x"];
            let shown = probe(dir, &[&entries[..], &["out.mp4"]].concat());
            assert_eq!(shown.trim(), size, "{source}");
        } else {
            assert!(!dir.join("out.mp4").exists(), "{source} {size}");
        }
    }
    for source in ["cropped.mp4", "uncropped.mkv"] {
        let result = native(dir, &[], source, &["-s", "192x160"], "out.m3u8");
        assert!(result.status.success(), "{source}: {result:?}");
    }
    // A container that states one row of macroblocks less than the stream.
    state_height(dir, "whole.mp4", 144, "short.mp4");
    for output in ["out.yuv", "out.mp4", "out.m3u8"] {
        let cut = if output == "out.yuv" { 4 } else { 0 };
        for (size, code) in [("192x144", cut), ("192x152", 0), ("190x144", 4)] {
            let result = native(dir, &[], "short.mp4", &["-s", size], output);
            assert_eq!(
                result.status.code(),
                Some(code),
                "{output} {size}: {result:?}"
            );
        }
    }
    // The reported size is the container's, but half a picture is not cut off.
    let flat = "color=s=192x16:r=25:d=0.4";
    let source = ["-f", "lavfi", "-i", flat, "-c:v", "libx264", "flat.mp4"];
    ffmpeg(&source, dir);
    state_height(dir, "flat.mp4", 8, "half.mp4");
    ffmpeg(&["-i", "half.mp4", "-c", "copy", "half.mkv"], dir);
    let result = native(dir, &[], "half.mkv", &["-s", "192x8"], "out.mp4");
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    // Only the size before cropping is checked, not another one that the file
    // states, larger or smaller.
    let some = ["-c", "copy", "-bsf:v", "h264_metadata=crop_bottom=2"];
    ffmpeg(
        &[&["-i", "whole.mp4"], &some[..], &["partly.mkv"]].concat(),
        dir,
    );
    let result = native(dir, &[], "partly.mkv", &["-s", "192x158"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
    state_height(dir, "whole.mp4", 170, "tall.mp4");
    let result = native(dir, &[], "tall.mp4", &["-s", "192x170"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
    state_height(dir, "whole.mp4", 136, "far.mp4");
    let result = native(dir, &[], "far.mp4", &["-s", "192x136"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
}

/// Copies the MP4 file `from` with another height in its sample entry.
fn state_height(dir: &Path, from: &str, height: u16, to: &str) {
    let mut bytes = std::fs::read(dir.join(from)).unwrap();
    let entry = bytes.windows(4).position(|kind| kind == b"stsd").unwrap() + 16;
    bytes[entry + 30..entry + 32].copy_from_slice(&height.to_be_bytes());
    std::fs::write(dir.join(to), bytes).unwrap();
}

/// The container's size is the picture's only where it ends in the same
/// macroblocks as the stream's: 146 lines of 152 do, 144 do not. An `-s` that
/// repeats it still gives that size in an encode. Raw video goes to FFmpeg
/// where it would scale.
#[test]
fn a_picture_is_cut_to_the_container_size_only_where_the_oracle_cuts_it() {
    let fixture = Fixture::new("encode-container-size");
    let dir = &fixture.0;
    let input = "testsrc2=s=192x152:r=25:d=0.2,setsar=4/3";
    let source = ["-f", "lavfi", "-i", input, "-pix_fmt", "yuv420p"];
    ffmpeg(
        &[&source[..], &["-c:v", "libx264", "whole.mp4"]].concat(),
        dir,
    );
    let shown = |file: &str| {
        let entries = "stream=width,height,display_aspect_ratio";
        probe(dir, &["-show_entries", entries, "-of", "csv=p=0", file])
    };
    for height in [144, 146] {
        state_height(dir, "whole.mp4", height, "in.mp4");
        for output in ["mp4", "mkv", "yuv"] {
            let options = [
                "-c:v",
                if output == "yuv" {
                    "rawvideo"
                } else {
                    "libx264"
                },
            ];
            let (ours, theirs) = (format!("ours.{output}"), format!("theirs.{output}"));
            let result = native(dir, &[], "in.mp4", &options, &ours);
            assert!(result.status.success(), "{height} {output}: {result:?}");
            ffmpeg(&[&["-i", "in.mp4"], &options[..], &[&theirs]].concat(), dir);
            if output == "yuv" {
                let read = |file| std::fs::read(dir.join(file)).unwrap();
                assert!(read(ours) == read(theirs), "{height}");
            } else {
                assert_eq!(shown(&ours), shown(&theirs), "{height} {output}");
            }
        }
        let size = format!("192x{height}");
        let result = native(dir, &[], "in.mp4", &["-s", &size], "sized.mp4");
        assert!(result.status.success(), "{size}: {result:?}");
        let stated = shown("sized.mp4");
        assert!(stated.starts_with(&format!("192,{height},")), "{stated}");
        let result = native(dir, &[], "in.mp4", &["-s", &size], "sized.yuv");
        if height == 144 {
            assert_eq!(result.status.code(), Some(4), "raw {size}: {result:?}");
            assert!(!dir.join("sized.yuv").exists());
            continue;
        }
        assert!(result.status.success(), "raw {size}: {result:?}");
        let bytes = std::fs::metadata(dir.join("sized.yuv")).unwrap().len();
        assert_eq!(bytes, 5 * 192 * u64::from(height) * 3 / 2, "raw {size}");
    }
    let turned = ["-display_rotation", "90", "-i", "whole.mp4", "-c", "copy"];
    ffmpeg(&[&turned[..], &["turned.mp4"]].concat(), dir);
    state_height(dir, "turned.mp4", 144, "in.mp4");
    let result = native(dir, &[], "in.mp4", &["-s", "144x192"], "turned.yuv");
    assert_eq!(result.status.code(), Some(4), "turned: {result:?}");
    state_height(dir, "turned.mp4", 146, "in.mp4");
    let result = native(dir, &[], "in.mp4", &["-s", "146x192"], "turned.yuv");
    assert!(result.status.success(), "turned: {result:?}");
    let bytes = std::fs::metadata(dir.join("turned.yuv")).unwrap().len();
    assert_eq!(bytes, 5 * 146 * 192 * 3 / 2);
}

/// An H.264 stream whose headers state several sizes: an avcC record with one
/// size and keyframes with the same and another one, or none of the record's.
fn joined(dir: &Path, sizes: &[&str], to: &str) {
    let parts = sizes.iter().map(|size| part(dir, size, "0"));
    muxed(dir, &parts.collect::<Vec<_>>().concat(), to);
}

/// An H.264 stream whose parameter sets have the number `id`.
fn part(dir: &Path, size: &str, id: &str) -> Vec<u8> {
    let input = format!("testsrc2=s={size}:r=25:d=0.24");
    let source = ["-f", "lavfi", "-i", &input, "-pix_fmt", "yuv420p"];
    let codec = ["-c:v", "libx264", "-bf", "0", "-x264-params"];
    let headers = format!("repeat-headers=1:sps-id={id}");
    ffmpeg(
        &[&source[..], &codec, &[&headers, "part.h264"]].concat(),
        dir,
    );
    std::fs::read(dir.join("part.h264")).unwrap()
}

fn muxed(dir: &Path, stream: &[u8], to: &str) {
    std::fs::write(dir.join("joined.h264"), stream).unwrap();
    ffmpeg(&["-r", "25", "-i", "joined.h264", "-c", "copy", to], dir);
}

/// FFmpeg scales the later pictures to the first one's size, and so do image
/// files. Encodes have no scaler: all are cut to the container's.
#[test]
fn pictures_of_several_sizes_are_cut_to_the_container_size() {
    let fixture = Fixture::new("encode-several-sizes");
    let dir = &fixture.0;
    for sizes in [["192x150", "192x144"], ["192x144", "192x150"]] {
        joined(dir, &sizes, "joined.mp4");
        state_height(dir, "joined.mp4", 144, "in.mp4");
        for (codec, output) in [
            ("libx264", "out.mp4"),
            ("libx264", "out.m3u8"),
            ("libx264", "out.mkv"),
            ("libx264", "out.flv"),
            ("ffv1", "out.mkv"),
            ("png", "out%d.png"),
        ] {
            let result = native(dir, &[], "in.mp4", &["-an", "-c:v", codec], output);
            assert!(result.status.success(), "{codec} {output}: {result:?}");
            let output = output.replace("%d", "1");
            let entries = ["-show_entries", "stream=width,height", "-of", "csv=p=0"];
            let size = probe(dir, &[&entries[..], &[&output]].concat());
            let size = size.lines().next().unwrap();
            let first = sizes[0].replace('x', ",");
            let expected = if codec == "png" { &first } else { "192,144" };
            assert_eq!(size, expected, "{sizes:?} {codec} {output}");
        }
    }
}

/// The parameter sets before the first picture state 166 and 150 lines, and
/// the pictures have 150.
#[test]
fn parameter_sets_of_several_sizes_in_one_place_cut_to_the_container_size() {
    let fixture = Fixture::new("encode-disagreeing-headers");
    let dir = &fixture.0;
    let unused = part(dir, "192x166", "1");
    let next = unused[4..].windows(4).position(|code| code == [0, 0, 0, 1]);
    let set = &unused[..next.unwrap() + 4];
    assert_eq!(set[4] & 31, 7);
    let stream = [set, &part(dir, "192x150", "0")].concat();
    muxed(dir, &stream, "whole.mp4");
    state_height(dir, "whole.mp4", 144, "in.mp4");
    assert_eq!(encoded_size(dir), "192,144");
}

/// The size of the MP4 encode of `in.mp4`.
fn encoded_size(dir: &Path) -> String {
    let result = native(dir, &[], "in.mp4", &["-an", "-c:v", "libx264"], "out.mp4");
    assert!(result.status.success(), "{result:?}");
    let entries = ["-show_entries", "stream=width,height", "-of", "csv=p=0"];
    let size = probe(dir, &[&entries[..], &["out.mp4"]].concat());
    size.trim().to_owned()
}

/// The record states 150 lines and the pictures have 166: cutting them to the
/// 144 of the container and of `-s` would drop more than padding. A container
/// that states 152 is near enough, and the record makes it a second size.
#[test]
fn raw_video_is_cut_only_if_the_decoded_picture_is_near_the_size_asked_for() {
    let fixture = Fixture::new("raw-other-record");
    let dir = &fixture.0;
    let record = |bytes: &[u8]| {
        let at = bytes.windows(4).position(|kind| kind == b"avcC").unwrap();
        let size = u32::from_be_bytes(bytes[at - 4..at].try_into().unwrap());
        at..at - 4 + size as usize
    };
    joined(dir, &["192x150"], "other.mp4");
    joined(dir, &["192x166"], "whole.mp4");
    state_height(dir, "whole.mp4", 144, "in.mp4");
    let other = std::fs::read(dir.join("other.mp4")).unwrap();
    let mut bytes = std::fs::read(dir.join("in.mp4")).unwrap();
    let place = record(&bytes);
    bytes[place].copy_from_slice(&other[record(&other)]);
    std::fs::write(dir.join("mixed.mp4"), bytes).unwrap();
    state_height(dir, "mixed.mp4", 144, "in.mp4");
    let result = native(dir, &[], "in.mp4", &["-s", "192x144"], "out.yuv");
    assert_eq!(result.status.code(), Some(4), "{result:?}");
    assert!(!dir.join("out.yuv").exists());
    state_height(dir, "mixed.mp4", 152, "in.mp4");
    assert_eq!(encoded_size(dir), "192,152");
}
