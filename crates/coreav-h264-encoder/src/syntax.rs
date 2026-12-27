#![forbid(unsafe_code)]

use crate::{
    Deblocking, Encoder, Result,
    bits::{Bits, Sink},
    lookahead::Brightness,
};

pub(crate) fn sps(w: &mut Bits, e: &Encoder) -> Result<()> {
    let high = e.sizes_transform();
    w.u(8, if high { 100 } else { 77 })?;
    w.u(8, if high { 0 } else { 0x40 })?;
    w.u(8, 51)?;
    w.ue(0)?;
    if high {
        w.ue(1)?;
        w.ue(0)?;
        w.ue(0)?;
        w.flag(false)?;
        w.flag(false)?;
    }
    w.ue(0)?;
    let reorders = e.reorders() != 0;
    if reorders {
        w.ue(0)?;
        w.ue(POC_LSB_BITS - 4)?;
        w.ue(e.reference_frames())?;
    } else {
        w.ue(2)?;
        w.ue(1)?;
    }
    w.flag(false)?;
    w.ue((e.coded_width / 16 - 1) as u32)?;
    w.ue((e.coded_height / 16 - 1) as u32)?;
    w.flag(true)?;
    w.flag(true)?;
    let crop = e.coded_width != e.settings.width || e.coded_height != e.settings.height;
    w.flag(crop)?;
    if crop {
        w.ue(0)?;
        w.ue(((e.coded_width - e.settings.width) / 2) as u32)?;
        w.ue(0)?;
        w.ue(((e.coded_height - e.settings.height) / 2) as u32)?;
    }
    w.flag(true)?;
    let sar = e.settings.sample_aspect_ratio;
    w.flag(sar.present)?;
    if sar.present {
        let idc = match sar.as_ratio() {
            (1, 1) => 1,
            (12, 11) => 2,
            (10, 11) => 3,
            (16, 11) => 4,
            (40, 33) => 5,
            (24, 11) => 6,
            (20, 11) => 7,
            (32, 11) => 8,
            (80, 33) => 9,
            (18, 11) => 10,
            (15, 11) => 11,
            (64, 33) => 12,
            (160, 99) => 13,
            (4, 3) => 14,
            (3, 2) => 15,
            (2, 1) => 16,
            _ => 255,
        };
        w.u(8, idc)?;
        if idc == 255 {
            w.u(16, u64::from(sar.width))?;
            w.u(16, u64::from(sar.height))?;
        }
    }
    w.flag(false)?;
    w.flag(true)?;
    w.u(3, 5)?;
    w.flag(e.settings.colour.full_range)?;
    w.flag(true)?;
    w.u(8, u64::from(e.settings.colour.primaries))?;
    w.u(8, u64::from(e.settings.colour.transfer))?;
    w.u(8, u64::from(e.settings.colour.matrix))?;
    w.flag(true)?;
    w.ue(u32::from(e.settings.colour.chroma_location))?;
    w.ue(u32::from(e.settings.colour.chroma_location))?;
    w.flag(true)?;
    let (tick, scale) = e.settings.frame_rate.timing();
    w.u(32, u64::from(tick))?;
    w.u(32, scale)?;
    w.flag(true)?;
    w.flag(false)?;
    w.flag(false)?;
    w.flag(false)?;
    w.flag(reorders)?;
    if reorders {
        w.flag(true)?;
        w.ue(0)?;
        w.ue(0)?;
        w.ue(13)?;
        w.ue(11)?;
        w.ue(u32::from(e.reorders()))?;
        w.ue(e.reference_frames())?;
    }
    Ok(())
}

/// The bits of pic_order_cnt_lsb. A picture is at most 3 * (B_PICTURES + 1)
/// in picture order count from the reference picture before it in decoding
/// order (the reference picture after a run, from the run before's middle B
/// picture), which must stay below half of MaxPicOrderCntLsb (clause
/// 8.2.1.1).
pub(crate) const POC_LSB_BITS: u32 = 5;
const _: () = assert!(3 * (crate::api::B_PICTURES as u32 + 1) < 1 << (POC_LSB_BITS - 1));

/// The picture parameter set for slices with or without CABAC and the 8x8
/// transform.
pub(crate) fn pps(w: &mut Bits, e: &Encoder, cabac: bool, eight: bool) -> Result<()> {
    w.ue(pps_id(e, cabac, eight))?;
    w.ue(0)?;
    w.flag(cabac)?;
    w.flag(false)?;
    w.ue(0)?;
    w.ue(0)?;
    w.ue(0)?;
    w.flag(false)?;
    w.u(2, 0)?;
    w.se(0)?;
    w.se(0)?;
    w.se(0)?;
    w.flag(filter_control(e, cabac, eight))?;
    w.flag(true)?;
    w.flag(false)?;
    if eight {
        w.flag(true)?;
        w.flag(false)?;
        w.se(0)?;
    }
    Ok(())
}

/// How a P picture becomes the only long-term reference picture, with
/// LongTermFrameIdx 0, in place of the one before it (clause 8.2.5.4).
#[derive(Clone, Copy)]
pub(crate) struct Keep {
    /// There is a long-term reference picture before it, and list 0 is
    /// modified to start with that picture (clause 8.2.4.3.2).
    pub(crate) first: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Slice {
    pub(crate) idr: bool,
    /// A B slice.
    pub(crate) b: bool,
    /// The picture is a reference picture (nal_ref_idc is not 0). Every I
    /// and P picture is one; a B picture is one only in the middle of a run
    /// of three.
    pub(crate) reference: bool,
    /// A P slice coded while the decoded picture buffer still holds the
    /// middle B picture of the run before: list 0 is modified to start with
    /// the reference picture before that B picture, and the B picture is
    /// marked unused for reference after decoding (clauses 8.2.4.3.1 and
    /// 8.2.5.4.1).
    pub(crate) release: bool,
    /// A P slice whose picture becomes the long-term reference picture.
    pub(crate) keep: Option<Keep>,
    /// How many frame_num values back the short-term reference picture is
    /// that a P slice marks unused for reference.
    pub(crate) dropped: Option<u8>,
    /// The long-term reference picture is marked unused for reference.
    pub(crate) forget: bool,
    /// The number of active entries in each reference picture list.
    pub(crate) active: [u8; 2],
    pub(crate) id: u32,
    pub(crate) frame_num: u8,
    /// The picture's position in output order since its IDR picture.
    pub(crate) order: u32,
    pub(crate) qp: u8,
    /// Not part of the header: the slice's intra macroblocks are decided for
    /// size.
    pub(crate) compact: bool,
    /// Not part of the header: the largest change of brightness among the
    /// pictures coded together, and [`Brightness::Shifted`] only where their
    /// reference picture shifts the way the one before it changed.
    pub(crate) brightness: Brightness,
    /// The picture parameter set allows the 8x8 transform.
    pub(crate) eight: bool,
}

impl Slice {
    /// The NAL unit header byte of the slice.
    pub(crate) fn nal_header(self) -> u8 {
        if self.idr {
            0x65
        } else if !self.reference {
            0x01
        } else if self.b {
            0x41
        } else {
            0x61
        }
    }
}

/// The parameter set of a slice coded with or without CABAC and the 8x8
/// transform. Where the sequence may use that transform, a CAVLC slice without
/// it has the header it has in other sequences, so its bytes are the same.
fn pps_id(e: &Encoder, cabac: bool, eight: bool) -> u32 {
    match (cabac, e.sizes_transform(), eight) {
        (true, false, _) | (true, true, true) => 0,
        (false, false, _) | (false, true, false) => 1,
        (true, true, false) => 2,
        (false, true, true) => 3,
    }
}

/// Whether slice headers name the deblocking filter. Those of a CABAC slice
/// without the 8x8 transform do so only to disable it, which makes up for
/// their longer pic_parameter_set_id.
fn filter_control(e: &Encoder, cabac: bool, eight: bool) -> bool {
    pps_id(e, cabac, eight) != 2 || e.settings.deblocking == Deblocking::Disabled
}

/// The slice header; pic_order_cnt_lsb is present when the sequence may
/// reorder pictures (pic_order_cnt_type 0), and absent otherwise (type 2).
pub(crate) fn slice(w: &mut Bits, e: &Encoder, slice: Slice, cabac: bool) -> Result<()> {
    w.ue(0)?;
    w.ue(if slice.idr {
        7
    } else if slice.b {
        6
    } else {
        5
    })?;
    w.ue(pps_id(e, cabac, slice.eight))?;
    w.u(4, u64::from(slice.frame_num))?;
    if slice.idr {
        w.ue(slice.id)?;
    }
    if e.reorders() != 0 {
        w.u(
            POC_LSB_BITS,
            u64::from(slice.order.wrapping_mul(2) % (1 << POC_LSB_BITS)),
        )?;
    }
    if slice.b {
        w.flag(true)?;
    }
    if !slice.idr {
        let [first, second] = slice.active;
        let overridden = first > 1 || (slice.b && second > 1);
        w.flag(overridden)?;
        if overridden {
            w.ue(u32::from(first.max(1) - 1))?;
            if slice.b {
                w.ue(u32::from(second.max(1) - 1))?;
            }
        }
        let first = slice.keep.is_some_and(|keep| keep.first);
        w.flag(slice.release || first)?;
        if first {
            w.ue(2)?;
            w.ue(0)?;
        }
        if slice.release {
            w.ue(0)?;
            w.ue(1)?;
        }
        if slice.release || first {
            w.ue(3)?;
        }
        if slice.b {
            w.flag(false)?;
        }
    }
    if slice.idr {
        w.flag(false)?;
        w.flag(false)?;
    } else if slice.reference {
        let marks =
            slice.release || slice.keep.is_some() || slice.dropped.is_some() || slice.forget;
        w.flag(marks)?;
        if slice.release {
            w.ue(1)?;
            w.ue(0)?;
        }
        if let Some(back) = slice.dropped {
            w.ue(1)?;
            w.ue(u32::from(back.saturating_sub(1)))?;
        }
        if slice.keep.is_some() {
            w.ue(4)?;
            w.ue(1)?;
            w.ue(6)?;
            w.ue(0)?;
        }
        if slice.forget {
            w.ue(2)?;
            w.ue(0)?;
        }
        if marks {
            w.ue(0)?;
        }
    }
    if cabac && !slice.idr {
        w.ue(0)?;
    }
    w.se(i32::from(slice.qp) - 26)?;
    if !filter_control(e, cabac, slice.eight) {
        return Ok(());
    }
    match e.settings.deblocking {
        Deblocking::Disabled => w.ue(1),
        Deblocking::Enabled => {
            w.ue(0)?;
            w.se(0)?;
            w.se(0)
        }
    }
}
