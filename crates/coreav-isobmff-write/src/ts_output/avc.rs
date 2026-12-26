//! H.264 samples as a byte stream with access unit delimiters.

use super::unsupported;
use crate::ExtractError;

const DELIMITER: [u8; 6] = [0, 0, 0, 1, 9, 0xf0];

/// Turns length-prefixed samples into the byte stream of H.264 Annex B, as the
/// pinned FFmpeg does (`docs/design/mpegts-copy.md`, "H.264 bytes").
pub(super) struct Converter<'a> {
    length: usize,
    sps: &'a [u8],
    pps: &'a [u8],
    /// Whether the last picture was an IDR picture.
    after_idr: bool,
    repeats_sets: bool,
    encoded: bool,
}

impl<'a> Converter<'a> {
    /// `repeats_sets` is as in [`super::Streams`], and `encoded` as in
    /// [`super::Cutting`].
    pub(super) fn read(
        record: &'a [u8],
        repeats_sets: bool,
        encoded: bool,
    ) -> Result<Self, ExtractError> {
        let sets = coreav_isobmff::avc_parameter_sets(record).unwrap_or_default();
        let ([sps, pps], Some(length)) = (sets.as_slice(), record.get(4)) else {
            return Err(unsupported(
                "H.264 without one SPS and one PPS into MPEG-TS",
            ));
        };
        if kind(sps) != 7 || kind(pps) != 8 {
            return Err(unsupported(
                "H.264 parameter sets of another kind into MPEG-TS",
            ));
        }
        Ok(Self {
            length: usize::from(length & 3) + 1,
            sps,
            pps,
            after_idr: false,
            repeats_sets,
            encoded,
        })
    }

    /// Writes `sample` to `out`. One that `starts` a segment always gets the
    /// parameter sets, which FFmpeg writes only for some.
    pub(super) fn convert(
        &mut self,
        sample: &[u8],
        starts: bool,
        out: &mut Vec<u8>,
    ) -> Result<(), ExtractError> {
        out.clear();
        let (mut buffering, mut idr) = (false, false);
        let (mut delimited, mut own_sets, mut coded) = (false, (0, 0), false);
        for nal in self.nals(sample) {
            let nal = nal?;
            match kind(nal) {
                1 | 5 => (coded, idr) = (true, kind(nal) == 5),
                6 if buffering_period_follows(nal) => {
                    return Err(unsupported("this order of H.264 SEI into MPEG-TS"));
                }
                6 => buffering |= nal.get(1) == Some(&0),
                7 if nal == self.sps => own_sets.0 += 1,
                8 if nal == self.pps => own_sets.1 += 1,
                9 => delimited = true,
                _ => return Err(unsupported("these H.264 NAL units into MPEG-TS")),
            }
        }
        if !coded || !matches!(own_sets, (0, 0) | (1, 1)) {
            return Err(unsupported("these H.264 samples into MPEG-TS"));
        }
        if !delimited {
            out.extend_from_slice(&DELIMITER);
        }
        // With a buffering period right after an IDR picture, FFmpeg writes them
        // in front, and only where its filter is asked for.
        let mut leads = self.encoded && idr;
        let again = buffering && self.after_idr && !leads;
        let mut sets_due = own_sets == (0, 0) && !again;
        let front = if again {
            starts || idr && self.repeats_sets
        } else {
            starts && !idr && !buffering
        };
        let mut sets_in_front = own_sets == (0, 0) && front;
        let mut first = true;
        for nal in self.nals(sample) {
            let nal = nal?;
            let kind = kind(nal);
            let starts = leads || kind == 5 || kind == 6 && nal.get(1) == Some(&0);
            if sets_in_front && kind != 9 {
                put(out, true, self.sps);
                put(out, true, self.pps);
                (sets_in_front, first) = (false, true);
            }
            if sets_due && starts {
                put(out, true, self.sps);
                put(out, true, self.pps);
                (sets_due, first) = (false, false);
            }
            let long = first || matches!(kind, 7 | 8) || kind == 5 && leads;
            leads &= kind != 5;
            put(out, long, nal);
            first = false;
        }
        self.after_idr = idr;
        Ok(())
    }

    fn nals<'s>(
        &self,
        mut sample: &'s [u8],
    ) -> impl Iterator<Item = Result<&'s [u8], ExtractError>> + use<'s> {
        let length = self.length;
        core::iter::from_fn(move || {
            if sample.is_empty() {
                return None;
            }
            let nal = sample.split_at_checked(length).and_then(|(size, rest)| {
                let size = size.iter().fold(0, |v, b| v << 8 | usize::from(*b));
                rest.split_at_checked(size).filter(|_| size > 0)
            });
            let Some((nal, rest)) = nal else {
                sample = &[];
                return Some(Err(unsupported("a damaged H.264 sample into MPEG-TS")));
            };
            sample = rest;
            Some(Ok(nal))
        })
    }
}

fn kind(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |head| head & 0x1f)
}

fn put(out: &mut Vec<u8>, long: bool, nal: &[u8]) {
    out.extend_from_slice(if long { &[0, 0, 0, 1] } else { &[0, 0, 1] });
    out.extend_from_slice(nal);
}

/// Whether a message after the first of an SEI NAL unit is a buffering period
/// (H.264 7.3.2.3.1, D.1.1).
fn buffering_period_follows(nal: &[u8]) -> bool {
    let mut zeros = 0;
    let mut bytes = nal.iter().skip(1).copied().filter(move |byte| {
        let prevention = zeros >= 2 && *byte == 3;
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        !prevention
    });
    let mut first = true;
    loop {
        let mut field = || -> Option<usize> {
            let mut value = 0usize;
            loop {
                let byte = bytes.next()?;
                value = value.checked_add(usize::from(byte))?;
                if byte != 0xff {
                    return Some(value);
                }
            }
        };
        let Some(kind) = field() else { return false };
        // The trailing bits read as a type of 128 without a size.
        let Some(size) = field() else { return false };
        if kind == 0 && !first {
            return true;
        }
        first = false;
        if size > 0 && bytes.nth(size - 1).is_none() {
            return false;
        }
    }
}
