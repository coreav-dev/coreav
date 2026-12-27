//! The headers of a stream in MP4, held to what the specification allows.
//!
//! [`crate::Decoder`] decodes what it can of a stream that does not conform.
//! This reads the same headers for a caller that has to know that a stream has
//! no fault. It takes frames of one sequence parameter set, the NAL units and
//! SEI messages that common encoders write, and nothing else.
#![forbid(unsafe_code)]

use crate::bits::{BitReader, stop_bit};
use crate::decoder::max_dpb_frames;
use crate::error::{Error, Result, require};
use crate::nal::rbsp;
use crate::params::{Pps, Sps, read_pps, read_sps};
use crate::slice::{Mmco, SliceHeader, SliceType, parse_slice_header};
use crate::tables as t;

/// The bytes of a slice that are read for its header, which takes less than
/// half of them with every list and table at its largest.
const SLICE_PREFIX: usize = 4 << 10;

/// hrd_parameters() (clause E.1.2), as far as SEI messages need it.
#[derive(Clone, Copy)]
struct Hrd {
    cpbs: u32,
    initial_delay_bits: u32,
    removal_delay_bits: u32,
    output_delay_bits: u32,
    time_offset_bits: u32,
}

/// A sequence parameter set, its bytes and what SEI messages need of it.
struct Sequence {
    bytes: Vec<u8>,
    sps: Sps,
    /// NAL and VCL.
    hrds: [Option<Hrd>; 2],
    pic_struct: bool,
}

/// A picture parameter set and its bytes.
struct PictureSet {
    bytes: Vec<u8>,
    pps: Pps,
}

/// A frame that is marked as used for reference.
struct Reference {
    frame_num: u32,
    /// LongTermFrameIdx of a long-term one.
    long: Option<u32>,
}

/// The first slice of the picture that an access unit holds.
struct Picture {
    header: SliceHeader,
    marking: Vec<u8>,
    /// first_mb_in_slice of its latest slice.
    last_mb: u32,
}

/// Checks the headers of a stream in MP4, access unit by access unit.
pub struct HeaderCheck {
    length_size: usize,
    sequence: Option<Sequence>,
    sets: Vec<Option<PictureSet>>,
    /// A sequence parameter set changed: an IDR picture has to follow.
    changed: bool,
    references: Vec<Reference>,
    /// MaxLongTermFrameIdx.
    max_long: Option<u32>,
    prev_ref_frame_num: u32,
}

impl HeaderCheck {
    /// Reads an AVCDecoderConfigurationRecord (ISO/IEC 14496-15 5.3.3.1).
    pub fn new(record: &[u8]) -> Result<HeaderCheck> {
        const CUT: Error = Error::Truncated("the configuration record");
        let head = record.first_chunk::<6>().ok_or(CUT)?;
        let length_size = usize::from(head[4] & 3) + 1;
        require(
            head[0] == 1 && head[4] >> 2 == 0x3f && head[5] >> 5 == 7 && length_size != 3,
            "the configuration record",
        )?;
        let mut check = HeaderCheck {
            length_size,
            sequence: None,
            sets: (0..crate::params::MAX_PPS).map(|_| None).collect(),
            changed: true,
            references: Vec::new(),
            max_long: None,
            prev_ref_frame_num: 0,
        };
        let mut rest = record.get(6..).ok_or(CUT)?;
        require(
            head[5] & 0x1f == 1,
            "another count than one sequence parameter set",
        )?;
        let sequence = recorded(&mut rest, 7)?;
        require(
            sequence.get(1..4) == head.get(1..4),
            "a profile or level that contradicts the configuration record",
        )?;
        check.unit(sequence, &mut None)?;
        let (&count, after) = rest.split_first().ok_or(CUT)?;
        rest = after;
        require(count > 0, "no picture parameter set")?;
        for _ in 0..count {
            check.unit(recorded(&mut rest, 8)?, &mut None)?;
        }
        // chroma_format, the bit depths and no sequence parameter set
        // extension, which some writers leave out.
        let sps = check.sequence.as_ref().map(|sequence| &sequence.sps);
        let extension = sps.map(|sps| {
            [
                0xfc | sps.chroma_format_idc as u8,
                0xf8 | (sps.bit_depth_luma - 8) as u8,
                0xf8 | (sps.bit_depth_chroma - 8) as u8,
                0,
            ]
        });
        require(
            rest.is_empty() || extension.is_some_and(|extension| rest == extension),
            "the end of the configuration record",
        )?;
        Ok(check)
    }

    /// Reads an access unit: one sample of the track.
    pub fn access_unit(&mut self, sample: &[u8]) -> Result<()> {
        let mut picture = None;
        let mut rest = sample;
        while !rest.is_empty() {
            let (length, after) = rest
                .split_at_checked(self.length_size)
                .ok_or(Error::Truncated("the length of a NAL unit"))?;
            let length = length.iter().fold(0, |n, &b| n << 8 | usize::from(b));
            let (unit, after) = after
                .split_at_checked(length)
                .ok_or(Error::Truncated("a NAL unit"))?;
            rest = after;
            self.unit(unit, &mut picture)?;
        }
        require(picture.is_some(), "an access unit without a picture")
    }

    /// Reads a NAL unit. `picture` is what its access unit has so far.
    fn unit(&mut self, unit: &[u8], picture: &mut Option<Picture>) -> Result<()> {
        let (&header, payload) = unit
            .split_first()
            .ok_or(Error::Truncated("the NAL unit header"))?;
        let (reference, kind) = (header >> 5, header & 0x1f);
        require(reference < 4, "forbidden_zero_bit")?;
        require(
            match kind {
                1 => true,
                5 | 7 | 8 => reference != 0,
                6 | 9 => reference == 0,
                _ => return Err(Error::Unsupported("a NAL unit of a rare type")),
            },
            "nal_ref_idc",
        )?;
        require(!has_forbidden_bytes(payload), "a start code in a NAL unit")?;
        if matches!(kind, 1 | 5) {
            let mut bytes = Vec::new();
            rbsp(payload.get(..SLICE_PREFIX).unwrap_or(payload), &mut bytes);
            return self.slice(&bytes, kind, reference, picture);
        }
        require(
            picture.is_none(),
            "a header after the slices of its picture",
        )?;
        let mut bytes = Vec::new();
        rbsp(payload, &mut bytes);
        match kind {
            6 => self.sei(&bytes),
            7 => self.sequence_set(bytes),
            8 => self.picture_set(bytes),
            // primary_pic_type has three bits, and any value is one.
            _ => {
                let mut r = BitReader::new(&bytes);
                r.u(3)?;
                ends(&r)
            }
        }
    }

    fn sequence_set(&mut self, bytes: Vec<u8>) -> Result<()> {
        if let Some(sequence) = &self.sequence {
            if sequence.bytes == bytes {
                return Ok(());
            }
        }
        let mut r = BitReader::new(&bytes);
        let (sps, has_vui) = read_sps(&mut r)?;
        require(sps.constraint_flags & 3 == 0, "reserved_zero_2bits")?;
        // Baseline, Main and High, and those of High for more bits or colour.
        require(
            matches!(sps.profile_idc, 66 | 77 | 100 | 110 | 122 | 244)
                && (sps.profile_idc != 66 || sps.frame_mbs_only),
            "profile_idc",
        )?;
        let mut levels = t::MAX_DPB_MBS.iter();
        require(
            levels.any(|(level, _)| *level == sps.level_idc),
            "level_idc",
        )?;
        if let Some(sequence) = &self.sequence {
            if sequence.sps.id != sps.id {
                return Err(Error::Unsupported("several sequence parameter sets"));
            }
        }
        let mbs = sps.width_mbs as usize * sps.frame_height_mbs() as usize;
        let max_frames = max_dpb_frames(&sps, mbs.max(1)).max(1) as u32;
        let (mut hrds, mut pic_struct) = ([None, None], false);
        if has_vui {
            (hrds, pic_struct) = vui(&mut r, &sps, max_frames)?;
        }
        ends(&r)?;
        self.sets.iter_mut().for_each(|set| *set = None);
        self.changed = true;
        self.sequence = Some(Sequence {
            sps,
            hrds,
            pic_struct,
            bytes,
        });
        Ok(())
    }

    fn picture_set(&mut self, bytes: Vec<u8>) -> Result<()> {
        let id = BitReader::new(&bytes).ue()? as usize;
        let slot = self
            .sets
            .get_mut(id)
            .ok_or(Error::Invalid("pic_parameter_set_id"))?;
        if slot.as_ref().is_some_and(|set| set.bytes == bytes) {
            return Ok(());
        }
        let sequence = self.sequence.as_ref();
        let profile = sequence.map(|sequence| sequence.sps.profile_idc);
        let mut r = BitReader::new(&bytes);
        let pps = read_pps(&mut r, |id| {
            let sps = sequence.map(|sequence| &sequence.sps);
            sps.filter(|sps| sps.id == id).cloned()
        })?;
        ends(&r)?;
        // What the profile allows (clause A.2). Common encoders write neither
        // slice groups nor redundant pictures in any.
        let main = !pps.cabac && !pps.weighted_pred && pps.weighted_bipred_idc == 0;
        require(
            pps.num_slice_groups == 1
                && !pps.redundant_pic_cnt_present
                && (main || profile != Some(66))
                && (!pps.extended || !matches!(profile, Some(66 | 77))),
            "a picture parameter set that its profile does not allow",
        )?;
        *slot = Some(PictureSet { bytes, pps });
        Ok(())
    }

    /// The messages of an SEI NAL unit (clauses 7.3.2.3 and D.1).
    fn sei(&self, bytes: &[u8]) -> Result<()> {
        let mut rest = bytes;
        while rest != [0x80] {
            let mut coded = || -> Result<usize> {
                let mut value = 0;
                loop {
                    let (&byte, after) = rest
                        .split_first()
                        .ok_or(Error::Truncated("an SEI message"))?;
                    rest = after;
                    value += usize::from(byte);
                    if byte != 255 {
                        return Ok(value);
                    }
                }
            };
            let (kind, size) = (coded()?, coded()?);
            let (payload, after) = rest
                .split_at_checked(size)
                .ok_or(Error::Truncated("an SEI message"))?;
            rest = after;
            self.message(kind, payload)?;
        }
        Ok(())
    }

    fn message(&self, kind: usize, payload: &[u8]) -> Result<()> {
        let sequence = self.sequence.as_ref().ok_or(Error::Invalid(
            "an SEI message without a sequence parameter set",
        ))?;
        let mut r = BitReader::new(payload);
        match kind {
            // buffering_period (clause D.1.2).
            0 => {
                require(r.ue()? == sequence.sps.id, "seq_parameter_set_id")?;
                for hrd in sequence.hrds.iter().flatten() {
                    for _ in 0..hrd.cpbs {
                        require(
                            r.u(hrd.initial_delay_bits)? > 0,
                            "initial_cpb_removal_delay",
                        )?;
                        r.u(hrd.initial_delay_bits)?;
                    }
                }
            }
            1 => pic_timing(&mut r, sequence)?,
            // user_data_unregistered, after its UUID.
            5 => return require(payload.len() >= 16, "user_data_unregistered"),
            // recovery_point (clause D.1.8).
            6 => {
                let max = sequence.sps.max_frame_num() - 1;
                r.ue_max(max, "recovery_frame_cnt")?;
                r.u(2)?;
                require(r.u(2)? == 0, "changing_slice_group_idc")?;
            }
            _ => return Err(Error::Unsupported("an SEI message of a rare type")),
        }
        if r.bits_left() == 0 {
            return Ok(());
        }
        ends(&r)
    }

    fn slice(
        &mut self,
        bytes: &[u8],
        kind: u8,
        reference: u8,
        picture: &mut Option<Picture>,
    ) -> Result<()> {
        let sequence = self
            .sequence
            .as_ref()
            .ok_or(Error::Invalid("a slice without a sequence parameter set"))?;
        let sps = &sequence.sps;
        let mut r = BitReader::new(bytes);
        r.ue()?;
        r.ue()?;
        let set = r.ue()? as usize;
        let set = self
            .sets
            .get(set)
            .and_then(Option::as_ref)
            .ok_or(Error::Invalid(
                "a slice names a missing picture parameter set",
            ))?;
        let mut r = BitReader::new(bytes);
        let header = parse_slice_header(&mut r, kind, reference, sps, &set.pps)?;
        if header.field_pic {
            return Err(Error::Unsupported("field pictures"));
        }
        let max_frame_num = sps.max_frame_num();
        require(
            header.first_mb < sps.width_mbs * sps.frame_height_mbs(),
            "first_mb_in_slice",
        )?;
        require(
            !header.idr || header.slice_type.is_intra() && header.frame_num == 0,
            "an IDR picture that is not one",
        )?;
        require(header.idr_pic_id <= 0xffff, "idr_pic_id")?;
        if matches!(header.slice_type, SliceType::Sp | SliceType::Si)
            || header.slice_type == SliceType::B && sps.profile_idc == 66
        {
            return Err(Error::Unsupported("a slice of a rare type"));
        }
        let mut modifications = header.list_mods.iter().flatten();
        require(
            modifications.all(|change| change.idc == 2 || change.value < max_frame_num),
            "abs_diff_pic_num_minus1",
        )?;
        if set.pps.cabac {
            while !r.byte_aligned() {
                require(r.flag()?, "cabac_alignment_one_bit")?;
            }
        }
        // What the slices of a picture have in common.
        let marking = format!(
            "{:?}",
            (
                header.long_term_reference,
                header.no_output_of_prior_pics,
                header.adaptive_marking,
                &header.mmcos
            )
        )
        .into_bytes();
        if let Some(picture) = picture {
            let first = &picture.header;
            require(
                header.first_mb > picture.last_mb
                    && first.pps_id == header.pps_id
                    && first.idr == header.idr
                    && (first.nal_ref_idc == 0) == (header.nal_ref_idc == 0)
                    && first.frame_num == header.frame_num
                    && first.idr_pic_id == header.idr_pic_id
                    && first.poc_lsb == header.poc_lsb
                    && first.delta_poc_bottom == header.delta_poc_bottom
                    && first.delta_poc == header.delta_poc
                    && picture.marking == marking,
                "slices of a picture that contradict each other",
            )?;
            picture.last_mb = header.first_mb;
            return Ok(());
        }
        require(header.first_mb == 0, "a picture without its first slice")?;
        if header.idr {
            self.references.clear();
            self.max_long = header.long_term_reference.then_some(0);
        } else {
            require(
                !self.changed,
                "a sequence that does not start with an IDR picture",
            )?;
            require(
                header.frame_num == (self.prev_ref_frame_num + 1) % max_frame_num,
                "a gap in frame_num",
            )?;
        }
        self.changed = false;
        if reference != 0 {
            let max = sps.max_num_ref_frames.max(1) as usize;
            self.mark(&header, max, max_frame_num)?;
        }
        *picture = Some(Picture {
            header,
            marking,
            last_mb: 0,
        });
        Ok(())
    }

    /// Marks reference pictures (clauses 7.4.3.3 and 8.2.5).
    fn mark(&mut self, header: &SliceHeader, max: usize, max_frame_num: u32) -> Result<()> {
        const MISSING: Error = Error::Invalid("a marking of a missing picture");
        let current = header.frame_num;
        let wrapped = |frame_num: u32| {
            i64::from(frame_num)
                - if frame_num > current {
                    i64::from(max_frame_num)
                } else {
                    0
                }
        };
        let mut long = header.long_term_reference.then_some(0);
        let mut frame_num = current;
        if header.idr {
        } else if header.adaptive_marking {
            let times = |op: u32| header.mmcos.iter().filter(|m| m.op == op).count();
            let resets = times(5) > 0;
            require(
                times(4) <= 1
                    && times(5) <= 1
                    && times(6) <= 1
                    && !(resets && times(1) + times(3) > 0),
                "memory_management_control_operation",
            )?;
            for operation in &header.mmcos {
                let Mmco {
                    long_term_frame_idx: index,
                    ..
                } = *operation;
                let short = |references: &[Reference]| {
                    let number =
                        i64::from(current) - i64::from(operation.difference_of_pic_nums_minus1) - 1;
                    let found = references
                        .iter()
                        .position(|r| r.long.is_none() && wrapped(r.frame_num) == number);
                    found.ok_or(MISSING)
                };
                let allowed = |max_long: Option<u32>| {
                    let held = max_long.is_some_and(|most| index <= most);
                    require(held, "long_term_frame_idx")
                };
                match operation.op {
                    1 => {
                        let at = short(&self.references)?;
                        self.references.remove(at);
                    }
                    2 => {
                        let named = Some(operation.long_term_pic_num);
                        let at = self.references.iter().position(|r| r.long == named);
                        self.references.remove(at.ok_or(MISSING)?);
                    }
                    3 => {
                        allowed(self.max_long)?;
                        let at = short(&self.references)?;
                        let mut moved = self.references.remove(at);
                        moved.long = Some(index);
                        self.references.retain(|r| r.long != Some(index));
                        self.references.push(moved);
                    }
                    4 => {
                        let count = operation.max_long_term_frame_idx_plus1;
                        require(count as usize <= max, "max_long_term_frame_idx_plus1")?;
                        self.max_long = count.checked_sub(1);
                        self.references
                            .retain(|r| r.long.is_none_or(|index| index < count));
                    }
                    5 => {
                        self.references.clear();
                        self.max_long = None;
                        frame_num = 0;
                    }
                    _ => {
                        allowed(self.max_long)?;
                        self.references.retain(|r| r.long != Some(index));
                        long = Some(index);
                    }
                }
            }
        } else if self.references.len() >= max {
            let oldest = (0..self.references.len())
                .filter_map(|at| Some((at, self.references.get(at)?)))
                .filter(|(_, r)| r.long.is_none())
                .min_by_key(|(_, r)| wrapped(r.frame_num));
            let (at, _) = oldest.ok_or(MISSING)?;
            self.references.remove(at);
        }
        require(
            self.references.len() < max,
            "more reference pictures than max_num_ref_frames",
        )?;
        self.references.push(Reference { frame_num, long });
        self.prev_ref_frame_num = frame_num;
        Ok(())
    }
}

/// Takes a NAL unit of type `kind` from the start of what is left of the
/// configuration record.
fn recorded<'a>(rest: &mut &'a [u8], kind: u8) -> Result<&'a [u8]> {
    const CUT: Error = Error::Truncated("the configuration record");
    let (&length, after) = rest.split_first_chunk::<2>().ok_or(CUT)?;
    let length = usize::from(u16::from_be_bytes(length));
    let (unit, after) = after.split_at_checked(length).ok_or(CUT)?;
    *rest = after;
    require(
        unit.first().is_some_and(|first| first & 0x9f == kind),
        "a NAL unit of another type in the configuration record",
    )?;
    Ok(unit)
}

/// Whether the bytes of a NAL unit hold what emulation prevention rules out
/// (clause 7.4.1).
fn has_forbidden_bytes(payload: &[u8]) -> bool {
    let mut at = 2;
    while let Some(&byte) = payload.get(at) {
        if byte > 3 {
            at += 3;
            continue;
        }
        if payload.get(at - 2..at) == Some(&[0, 0])
            && (byte < 3 || payload.get(at + 1).is_some_and(|&next| next > 3))
        {
            return true;
        }
        at += 1;
    }
    payload.last() == Some(&0)
}

/// rbsp_trailing_bits() (clause 7.3.2.11), and nothing after them.
fn ends(r: &BitReader) -> Result<()> {
    let holds = stop_bit(r.data()) == Some(r.pos()) && r.bits_left() <= 8;
    require(holds, "the end of a header")
}

/// vui_parameters() (clauses E.1.1 and E.2.1).
fn vui(r: &mut BitReader, sps: &Sps, max_frames: u32) -> Result<([Option<Hrd>; 2], bool)> {
    if r.flag()? {
        let aspect = r.u(8)?;
        require(aspect <= 16 || aspect == 255, "aspect_ratio_idc")?;
        if aspect == 255 {
            r.u(32)?;
        }
    }
    if r.flag()? {
        r.u(1)?;
    }
    if r.flag()? {
        require(r.u(3)? <= 5, "video_format")?;
        r.u(1)?;
        if r.flag()? {
            let (primaries, transfer, matrix) = (r.u(8)?, r.u(8)?, r.u(8)?);
            require(
                matches!(primaries, 1 | 2 | 4..=12 | 22)
                    && matches!(transfer, 1 | 2 | 4..=18)
                    && matches!(matrix, 0..=2 | 4..=14),
                "colour_description",
            )?;
            // Matrix 0 is for samples of 4:4:4.
            require(
                matrix != 0 || sps.chroma_format_idc == 3,
                "matrix_coefficients",
            )?;
        }
    }
    if r.flag()? {
        r.ue_max(5, "chroma_sample_loc_type_top_field")?;
        r.ue_max(5, "chroma_sample_loc_type_bottom_field")?;
    }
    if r.flag()? {
        require(r.u(32)? > 0 && r.u(32)? > 0, "timing_info")?;
        r.u(1)?;
    }
    let mut hrds = [None, None];
    for hrd in &mut hrds {
        if r.flag()? {
            *hrd = Some(read_hrd(r)?);
        }
    }
    if hrds.iter().any(Option::is_some) {
        r.u(1)?;
    }
    let pic_struct = r.flag()?;
    if r.flag()? {
        r.u(1)?;
        r.ue_max(16, "max_bytes_per_pic_denom")?;
        r.ue_max(16, "max_bits_per_mb_denom")?;
        r.ue_max(16, "log2_max_mv_length_horizontal")?;
        r.ue_max(16, "log2_max_mv_length_vertical")?;
        let reordered = r.ue()?;
        let buffered = r.ue()?;
        require(reordered <= buffered, "max_num_reorder_frames")?;
        require(
            (sps.max_num_ref_frames..=max_frames.max(sps.max_num_ref_frames)).contains(&buffered),
            "max_dec_frame_buffering",
        )?;
    }
    Ok((hrds, pic_struct))
}

/// hrd_parameters() (clauses E.1.2 and E.2.2).
fn read_hrd(r: &mut BitReader) -> Result<Hrd> {
    let cpbs = 1 + r.ue_max(31, "cpb_cnt_minus1")?;
    r.u(8)?;
    let mut last = None;
    for _ in 0..cpbs {
        let (rate, size) = (r.ue()?, r.ue()?);
        require(
            rate < u32::MAX && size < u32::MAX && last.is_none_or(|last| rate > last),
            "bit_rate_value_minus1",
        )?;
        last = Some(rate);
        r.u(1)?;
    }
    Ok(Hrd {
        cpbs,
        initial_delay_bits: 1 + r.u(5)?,
        removal_delay_bits: 1 + r.u(5)?,
        output_delay_bits: 1 + r.u(5)?,
        time_offset_bits: r.u(5)?,
    })
}

/// pic_timing() (clauses D.1.3 and D.2.3).
fn pic_timing(r: &mut BitReader, sequence: &Sequence) -> Result<()> {
    let hrd = sequence.hrds.iter().flatten().next();
    if let Some(hrd) = hrd {
        r.u(hrd.removal_delay_bits)?;
        r.u(hrd.output_delay_bits)?;
    }
    if !sequence.pic_struct {
        return Ok(());
    }
    let stamps = match r.u(4)? {
        0..=2 => 1,
        3 | 4 | 7 => 2,
        5 | 6 | 8 => 3,
        _ => return Err(Error::Invalid("pic_struct")),
    };
    for _ in 0..stamps {
        if !r.flag()? {
            continue;
        }
        require(r.u(2)? < 3, "ct_type")?;
        r.u(1)?;
        require(r.u(5)? <= 6, "counting_type")?;
        let full = r.flag()?;
        r.u(2 + 8)?;
        // Without a full timestamp each value has a flag, and the next one
        // follows only a value.
        for (bits, most) in [(6, 59), (6, 59), (5, 23)] {
            if !full && !r.flag()? {
                break;
            }
            require(r.u(bits)? <= most, "a clock timestamp")?;
        }
        r.u(hrd.map_or(24, |hrd| hrd.time_offset_bits))?;
    }
    Ok(())
}
