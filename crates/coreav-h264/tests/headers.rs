//! `HeaderCheck` on streams built bit by bit: one that conforms, and the
//! same with one value that the specification rules out.
#![allow(clippy::unwrap_used, clippy::indexing_slicing)]
#![forbid(unsafe_code)]

use coreav_h264::HeaderCheck;

#[path = "common/streams.rs"]
mod streams;
use streams::Writer;

/// The values of the headers that the tests change.
#[derive(Clone)]
struct Stream {
    profile: u32,
    level: u32,
    cabac: bool,
    /// frame_mbs_only_flag.
    frames: bool,
    /// transform_8x8_mode_flag, if the picture parameter set goes on to it.
    transform: Option<bool>,
    groups: u32,
    redundant: bool,
    reserved: u32,
    refs: u32,
    reordered: u32,
    buffered: u32,
    aspect: u32,
    video_format: u32,
    primaries: u32,
    chroma_location: u32,
    ticks: u32,
    cpbs: u32,
    after_sps: Vec<u8>,
    after_pps: Vec<u8>,
    sei: Vec<u8>,
    delimiter: Vec<u8>,
    idr_type: u32,
    idr_frame_num: u32,
    idr_reference: u8,
    second_first_mb: u32,
    /// pic_parameter_set_id of the second slice of the IDR picture.
    second_set: u32,
    /// frame_num, and what the marking of each P picture holds.
    pictures: Vec<(u32, Vec<[u32; 3]>)>,
    /// Whether these are B pictures instead.
    bipredicted: bool,
    modification: Option<[u32; 2]>,
    alignment: bool,
}

const SPS: u8 = 0x67;
const PPS: u8 = 0x68;

impl Stream {
    fn new() -> Stream {
        Stream {
            profile: 77,
            level: 40,
            cabac: true,
            frames: true,
            transform: None,
            groups: 1,
            redundant: false,
            reserved: 0,
            refs: 2,
            reordered: 0,
            buffered: 2,
            aspect: 1,
            video_format: 5,
            primaries: 1,
            chroma_location: 0,
            ticks: 1,
            cpbs: 1,
            after_sps: vec![],
            after_pps: vec![],
            sei: [&[5, 17][..], &[7; 17], &[0x80]].concat(),
            delimiter: vec![0xf0],
            idr_type: 7,
            idr_frame_num: 0,
            idr_reference: 3,
            second_first_mb: 1,
            second_set: 0,
            pictures: vec![(1, vec![]), (2, vec![]), (3, vec![])],
            bipredicted: false,
            modification: Some([0, 0]),
            alignment: true,
        }
    }

    fn sps(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u(8, self.profile).u(8, self.reserved).u(8, self.level);
        w.ue(0);
        if self.profile == 100 {
            w.ue(1).ue(0).ue(0).flag(false).flag(false); // 4:2:0 and 8 bits
        }
        w.ue(0).ue(2).ue(self.refs); // frame_num of 4 bits, no order count
        w.flag(false).ue(1).ue(0).flag(self.frames);
        if !self.frames {
            w.flag(false); // mb_adaptive_frame_field_flag
        }
        w.flag(true).flag(false);
        w.flag(true); // vui_parameters_present_flag
        w.flag(true).u(8, self.aspect).flag(false);
        w.flag(true).u(3, self.video_format).flag(false);
        w.flag(true).u(8, self.primaries).u(8, 1).u(8, 1);
        w.flag(true).ue(self.chroma_location).ue(0);
        w.flag(true).u(32, self.ticks).u(32, 50).flag(true);
        w.flag(true).ue(self.cpbs - 1).u(8, 0); // the NAL HRD
        for _ in 0..self.cpbs {
            w.ue(9).ue(9).flag(false);
        }
        w.u(5, 23).u(5, 23).u(5, 23).u(5, 24);
        w.flag(false).flag(false).flag(true); // no VCL HRD, pic_struct
        w.flag(true).flag(true).ue(0).ue(0).ue(9).ue(9);
        w.ue(self.reordered).ue(self.buffered);
        nal(SPS, &[w.finish(), self.after_sps.clone()].concat())
    }

    fn pps(&self, id: u32) -> Vec<u8> {
        let mut w = Writer::default();
        w.ue(id)
            .ue(0)
            .flag(self.cabac)
            .flag(false)
            .ue(self.groups - 1);
        if self.groups > 1 {
            w.ue(1);
        }
        w.ue(0).ue(0);
        w.flag(false).u(2, 0).se(0).se(0).se(0);
        w.flag(false).flag(false).flag(self.redundant);
        if let Some(transform) = self.transform {
            w.flag(transform).flag(false).se(0);
        }
        nal(PPS, &[w.finish(), self.after_pps.clone()].concat())
    }

    fn record(&self) -> Vec<u8> {
        let (sps, first, second) = (self.sps(), self.pps(0), self.pps(1));
        let length = |unit: &[u8]| (unit.len() as u16).to_be_bytes();
        [
            &[1, sps[1], sps[2], sps[3], 0xff, 0xe1][..],
            &length(&sps),
            &sps,
            &[2],
            &length(&first),
            &first,
            &length(&second),
            &second,
        ]
        .concat()
    }

    fn end(&self, w: &mut Writer) -> Vec<u8> {
        w.se(0); // slice_qp_delta
        if self.alignment {
            w.align_one();
        } else {
            w.u(1, 0).align_one();
        }
        // The slice data is not read.
        w.bytes(&[0x55; 9]).finish()
    }

    fn idr(&self) -> Vec<Vec<u8>> {
        let header = self.idr_reference << 5 | 5;
        let slice = |first_mb: u32, set: u32| {
            let mut w = Writer::default();
            w.ue(first_mb).ue(self.idr_type).ue(set);
            w.u(4, self.idr_frame_num);
            if !self.frames {
                w.flag(false); // field_pic_flag
            }
            w.ue(0);
            if self.redundant {
                w.ue(0); // redundant_pic_cnt
            }
            if self.idr_type == 5 {
                w.flag(false).flag(false);
            }
            w.flag(false).flag(false);
            if self.idr_type == 5 {
                w.ue(0);
            }
            nal(header, &self.end(&mut w))
        };
        vec![
            nal(9, &self.delimiter),
            nal(6, &self.sei),
            slice(0, 0),
            slice(self.second_first_mb, self.second_set),
        ]
    }

    fn predicted(&self, frame_num: u32, marking: &[[u32; 3]]) -> Vec<Vec<u8>> {
        let mut w = Writer::default();
        let kind = if self.bipredicted { 6 } else { 5 };
        w.ue(0).ue(kind).ue(0).u(4, frame_num);
        if !self.frames {
            w.flag(false); // field_pic_flag
        }
        if self.redundant {
            w.ue(0); // redundant_pic_cnt
        }
        if self.bipredicted {
            w.flag(true); // direct_spatial_mv_pred_flag
        }
        w.flag(false); // num_ref_idx_active_override_flag
        for _ in 0..=u32::from(self.bipredicted) {
            w.flag(self.modification.is_some());
            if let Some([idc, value]) = self.modification {
                w.ue(idc).ue(value).ue(3);
            }
        }
        w.flag(!marking.is_empty());
        for &[operation, first, second] in marking {
            w.ue(operation);
            if operation != 5 {
                w.ue(first);
            }
            if operation == 3 {
                w.ue(second);
            }
        }
        if !marking.is_empty() {
            w.ue(0);
        }
        if self.cabac {
            w.ue(0); // cabac_init_idc
        }
        vec![nal(0x41, &self.end(&mut w))]
    }

    fn check(&self) -> Result<(), coreav_h264::Error> {
        let mut check = HeaderCheck::new(&self.record())?;
        check.access_unit(&sample(&self.idr()))?;
        for (frame_num, marking) in &self.pictures {
            check.access_unit(&sample(&self.predicted(*frame_num, marking)))?;
        }
        Ok(())
    }
}

/// A NAL unit with its emulation prevention bytes (clause 7.4.1).
fn nal(header: u8, payload: &[u8]) -> Vec<u8> {
    let mut unit = vec![header];
    for &byte in payload {
        if byte <= 3 && unit.ends_with(&[0, 0]) {
            unit.push(3);
        }
        unit.push(byte);
    }
    unit
}

fn sample(units: &[Vec<u8>]) -> Vec<u8> {
    let sized = |unit: &Vec<u8>| [&(unit.len() as u32).to_be_bytes()[..], unit].concat();
    units.iter().flat_map(sized).collect()
}

/// Checks the stream that `change` makes of the conforming one.
fn check(name: &str, conforms: bool, change: impl FnOnce(&mut Stream)) {
    let mut stream = Stream::new();
    change(&mut stream);
    let found = stream.check();
    assert_eq!(found.is_ok(), conforms, "{name}: {found:?}");
}

#[test]
fn parameter_sets_hold_only_what_the_specification_allows() {
    check("unchanged", true, |_| {});
    check("reserved_zero_2bits", false, |s| s.reserved = 1);
    check("a profile of its own", false, |s| s.profile = 99);
    check("a level that is not in the table", false, |s| s.level = 45);
    check("High with 8x8 transforms", true, |s| {
        s.profile = 100;
        s.transform = Some(true);
    });
    check("Main with 8x8 transforms", false, |s| {
        s.transform = Some(true)
    });
    check("Baseline", true, |s| (s.profile, s.cabac) = (66, false));
    check("Baseline with CABAC", false, |s| s.profile = 66);
    check("Main with fields", true, |s| s.frames = false);
    check("Baseline with fields", false, |s| {
        (s.profile, s.cabac, s.frames) = (66, false, false);
    });
    check("slice groups", false, |s| s.groups = 2);
    check("redundant pictures", false, |s| s.redundant = true);
    check("max_num_reorder_frames 2", true, |s| s.reordered = 2);
    check("max_num_reorder_frames 3 of 2", false, |s| s.reordered = 3);
    check("max_dec_frame_buffering below the references", false, |s| {
        s.buffered = 1;
    });
    check("max_dec_frame_buffering 17", false, |s| s.buffered = 17);
    check("aspect_ratio_idc 17", false, |s| s.aspect = 17);
    check("video_format 6", false, |s| s.video_format = 6);
    check("colour_primaries 3", false, |s| s.primaries = 3);
    check("chroma_sample_loc_type 6", false, |s| s.chroma_location = 6);
    check("num_units_in_tick 0", false, |s| s.ticks = 0);
    // Two buffers of the same rate.
    check("bit_rate_value_minus1", false, |s| s.cpbs = 2);
    check("cpb_cnt_minus1 32", false, |s| s.cpbs = 33);
    check("bytes after the sequence parameter set", false, |s| {
        s.after_sps = vec![0x80];
    });
    check("bytes after the picture parameter set", false, |s| {
        s.after_pps = vec![0x80];
    });
}

#[test]
fn slice_headers_hold_only_what_the_specification_allows() {
    check("a P slice in an IDR picture", false, |s| s.idr_type = 5);
    check("frame_num in an IDR picture", false, |s| {
        s.idr_frame_num = 1
    });
    check("nal_ref_idc 0 of an IDR picture", false, |s| {
        s.idr_reference = 0
    });
    check("B slices", true, |s| s.bipredicted = true);
    check("B slices in Baseline", false, |s| {
        (s.profile, s.cabac, s.bipredicted) = (66, false, true);
    });
    check("a slice that starts again at 0", false, |s| {
        s.second_first_mb = 0
    });
    check("slices with two parameter sets", false, |s| {
        s.second_set = 1
    });
    check("a slice past the picture", false, |s| s.second_first_mb = 2);
    check("cabac_alignment_one_bit", false, |s| s.alignment = false);
    check("a gap in frame_num", false, |s| s.pictures[1].0 = 3);
    check("a modification to MaxPicNum", false, |s| {
        s.modification = Some([1, 16]);
    });
    check("an empty delimiter", false, |s| s.delimiter = vec![]);
}

#[test]
fn markings_name_pictures_and_indices_that_exist() {
    let mark = |name: &str, conforms: bool, marking: &[[u32; 3]]| {
        check(name, conforms, |s| {
            // At the second P picture, frames 0 and 1 are kept.
            s.pictures[1].1 = marking.to_vec();
            s.pictures.truncate(2);
        });
    };
    mark("short-term frame 1", true, &[[1, 0, 0]]);
    mark("short-term frame 0", true, &[[1, 1, 0]]);
    mark("a short-term frame that is not there", false, &[[1, 2, 0]]);
    mark("the greatest difference", false, &[[1, u32::MAX - 2, 0]]);
    mark("a long-term frame that is not there", false, &[[2, 0, 0]]);
    mark(
        "a long-term frame",
        true,
        &[[4, 1, 0], [3, 0, 0], [1, 1, 0]],
    );
    mark("too many references", false, &[[4, 1, 0], [3, 0, 0]]);
    mark("an index without a maximum", false, &[[3, 0, 0], [1, 1, 0]]);
    mark(
        "an index past the maximum",
        false,
        &[[4, 1, 0], [3, 0, 1], [1, 1, 0]],
    );
    mark("this picture", true, &[[4, 1, 0], [6, 0, 0], [1, 1, 0]]);
    mark(
        "this picture past the maximum",
        false,
        &[[4, 1, 0], [6, 1, 0], [1, 1, 0]],
    );
    mark(
        "more indices than references",
        false,
        &[[4, 3, 0], [1, 1, 0]],
    );
    mark("all", true, &[[5, 0, 0]]);
    mark("all and one", false, &[[1, 0, 0], [5, 0, 0]]);
    mark("all twice", false, &[[5, 0, 0], [5, 0, 0]]);
}

#[test]
fn supplemental_messages_are_whole() {
    let sei = |name: &str, conforms: bool, bytes: &[u8]| {
        check(name, conforms, |s| s.sei = bytes.to_vec());
    };
    let own = |size: u8, held: usize| [&[5, size][..], &vec![7; held], &[0x80]].concat();
    sei("user data", true, &own(16, 16));
    sei("user data without its identifier", false, &own(15, 15));
    sei("user data past the unit", false, &own(40, 16));
    sei("bytes after the message", false, &own(16, 18));
    // recovery_frame_cnt 0 and 16, exact_match_flag, broken_link_flag and
    // changing_slice_group_idc.
    sei("a recovery point", true, &[6, 1, 0b1100_0100, 0x80]);
    sei(
        "a recovery point too far",
        false,
        &[6, 2, 0b0000_1000, 0b1100_0100, 0x80],
    );
    // Two delays of 24 bits, then pic_struct 0 or 9 without a timestamp.
    sei("a time", true, &[1, 7, 0, 0, 0, 0, 0, 0, 0b0000_0100, 0x80]);
    sei(
        "a time of no structure",
        false,
        &[1, 7, 0, 0, 0, 0, 0, 0, 0b1001_0100, 0x80],
    );
    sei("a cut time", false, &[1, 3, 0, 0, 0, 0x80]);
    // seq_parameter_set_id, then a delay and an offset of 24 bits.
    sei(
        "a buffering period",
        true,
        &[0, 7, 0x80, 0, 0, 0x80, 0, 0, 0x40, 0x80],
    );
    sei(
        "a delay of 0",
        false,
        &[0, 7, 0x80, 0, 0, 0, 0, 0, 0x40, 0x80],
    );
    sei(
        "another parameter set",
        false,
        &[0, 7, 0x40, 0, 0, 0x40, 0, 0, 0x20, 0x80],
    );
    sei("a rare message", false, &[4, 1, 0, 0x80]);
}

#[test]
fn records_and_units_are_whole() {
    let stream = Stream::new();
    let record = stream.record();
    let holds = |record: &[u8]| HeaderCheck::new(record).is_ok();
    assert!(holds(&record));
    for (at, value) in [
        (0, 2),
        (1, 66),
        (3, 41),
        (4, 0xfe),
        (4, 0x3f),
        (5, 0xe2),
        (5, 0xc1),
    ] {
        let mut changed = record.clone();
        changed[at] = value;
        assert!(!holds(&changed), "byte {at} as {value}");
    }
    assert!(!holds(&record[..record.len() - 1]));
    assert!(!holds(&[&record[..], &[0]].concat()));
    // chroma_format 1, 8 bits, and no extension.
    assert!(holds(&[&record[..], &[0xfd, 0xf8, 0xf8, 0]].concat()));
    assert!(!holds(&[&record[..], &[0xfe, 0xf8, 0xf8, 0]].concat()));

    let read = |sample: &[u8]| {
        HeaderCheck::new(&record)
            .unwrap()
            .access_unit(sample)
            .is_ok()
    };
    let units = stream.idr();
    let whole = sample(&units);
    assert!(read(&whole));
    assert!(!read(&[]));
    assert!(!read(&whole[..whole.len() - 1]));
    assert!(!read(&[&whole[..], &[0; 4]].concat()));
    assert!(!read(&sample(&units[..2])));
    // A delimiter after the slices, a unit of filler data, and a P picture
    // first.
    assert!(!read(&sample(&[&units[2..], &units[..1]].concat())));
    assert!(!read(&sample(
        &[&units[..], &[vec![12, 0xff, 0x80]]].concat()
    )));
    assert!(!read(&sample(&stream.predicted(1, &[]))));
    // What emulation prevention rules out.
    for (tail, conforms) in [
        (&[0, 0, 3, 1, 0x80][..], true),
        (&[0, 0, 3, 4, 0x80], false),
        (&[0, 0, 1, 0x80], false),
        (&[0x80, 0], false),
    ] {
        let mut units = units.clone();
        units[3].extend(tail);
        assert_eq!(read(&sample(&units)), conforms, "{tail:x?}");
    }
}
