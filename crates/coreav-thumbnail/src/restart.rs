//! Packets a decoder can start at and return every later picture as a
//! decode of the whole stream does (`docs/design/transcode.md`, "Seeks and
//! output limits").
//!
//! A sync sample is not enough. An open GOP starts with an I picture that
//! writers mark as one, but pictures decoded after it and shown before it
//! reference the GOP before (ITU-T H.264 D.2.8, H.265 3.1 on RASL
//! pictures), and a decoder that never got that GOP can fail on them.

use coreav_decode::Codec;
use coreav_isobmff::Source;

use crate::{Error, StreamPacket, VideoStream, skip};

/// Most NAL units read before a packet's first slice.
const MAX_UNITS: usize = 64;
/// Largest parameter set compared.
const MAX_SET_BYTES: u64 = 1 << 16;

/// What an H.264 or H.265 packet holds up to its first slice.
struct Heading {
    /// Its parameter sets.
    sets: Vec<Vec<u8>>,
    /// The first slice belongs to an IDR picture.
    idr: bool,
}

impl VideoStream {
    /// The packet, in decode order, to start decoding at: the last one that
    /// no presented picture precedes and that needs nothing decoded before
    /// it, else the first packet. Such a packet is
    ///
    /// - in H.264 and H.265 an IDR picture, when the parameter sets passed
    ///   over are all in the configuration record or in that packet;
    /// - in AV1 a sequence header and a key frame shown at once;
    /// - in VP9 a key frame;
    /// - in ProRes and Motion JPEG any packet.
    ///
    /// # Errors
    ///
    /// What `source` returns.
    pub fn decode_start<S: Source>(&self, source: &mut S) -> Result<usize, Error> {
        let presented = || self.packets.iter().filter(|p| p.presented);
        let (Some(first), Some(earliest)) = (
            self.packets.iter().position(|p| p.presented),
            presented().map(|p| p.pts).min(),
        ) else {
            return Ok(0);
        };
        if !self.prefix.is_empty() || !self.in_band.before.is_empty() {
            return Ok(0);
        }
        if matches!(self.stream.codec, Codec::ProRes | Codec::Mjpeg) {
            return Ok(first);
        }
        let candidates = self.packets.iter().enumerate().take(first + 1).rev();
        for (index, packet) in candidates.filter(|(_, p)| p.keyframe && p.pts <= earliest) {
            let independent = match self.stream.codec {
                Codec::H264 | Codec::Hevc => match self.heading(source, packet)? {
                    Some(heading) if heading.idr => {
                        let known = self.knows_sets(source, index, heading.sets)?;
                        return Ok(if known { index } else { 0 });
                    }
                    _ => false,
                },
                Codec::Av1 => av1_sync(source, packet)?,
                Codec::Vp9 => vp9_key_frame(source, packet)?,
                _ => return Ok(0),
            };
            if independent {
                return Ok(index);
            }
        }
        Ok(0)
    }

    /// Whether every parameter set in the packets before `index` is in the
    /// configuration record or one of `sets`.
    fn knows_sets<S: Source>(
        &self,
        source: &mut S,
        index: usize,
        sets: Vec<Vec<u8>>,
    ) -> Result<bool, Error> {
        let record = self
            .stream
            .config
            .as_ref()
            .map_or(&[][..], |config| &config.data);
        let mut known = sets;
        for packet in self.packets.iter().take(index) {
            let Some(heading) = self.heading(source, packet)? else {
                return Ok(false);
            };
            for set in heading.sets {
                if known.contains(&set) {
                    continue;
                }
                if !record.windows(set.len()).any(|bytes| bytes == set) {
                    return Ok(false);
                }
                known.push(set);
            }
        }
        Ok(true)
    }

    /// The units of `packet` up to its first slice; `None` when they cannot
    /// be read.
    fn heading<S: Source>(
        &self,
        source: &mut S,
        packet: &StreamPacket,
    ) -> Result<Option<Heading>, Error> {
        let codec = self.stream.codec;
        let Some(rule) = skip::Rule::of(codec, self.stream.config.as_ref()) else {
            return Ok(None);
        };
        let length = rule.length();
        let mut sets = Vec::new();
        let mut at = 0u64;
        for _ in 0..MAX_UNITS {
            // The length prefix and the first byte of the unit's header.
            let mut head = [0u8; 5];
            let Some(head) = head.get_mut(..length + 1) else {
                return Ok(None);
            };
            let body = at.saturating_add(length as u64);
            let Some(offset) = packet.offset.checked_add(at) else {
                return Ok(None);
            };
            if body >= packet.size {
                return Ok(None);
            }
            source.read_exact_at(offset, head)?;
            let (size, unit) = head.split_at(length);
            let size = size.iter().fold(0u64, |v, b| (v << 8) | u64::from(*b));
            let end = body.saturating_add(size);
            if size == 0 || end > packet.size {
                return Ok(None);
            }
            let first = unit.first().copied().unwrap_or_default();
            let (slice, idr, set) = match codec {
                Codec::Hevc => {
                    let kind = (first >> 1) & 0x3F;
                    (kind < 32, matches!(kind, 19 | 20), matches!(kind, 32..=34))
                }
                _ => {
                    let kind = first & 0x1F;
                    (
                        matches!(kind, 1..=5),
                        kind == 5,
                        matches!(kind, 7 | 8 | 13 | 15),
                    )
                }
            };
            if slice {
                return Ok(Some(Heading { sets, idr }));
            }
            if set {
                if size > MAX_SET_BYTES {
                    return Ok(None);
                }
                let mut bytes = Vec::new();
                let from = packet.offset.saturating_add(body);
                source.read_append(from, size as usize, &mut bytes)?;
                sets.push(bytes);
            }
            at = end;
        }
        Ok(None)
    }
}

fn av1_sync<S: Source>(source: &mut S, packet: &StreamPacket) -> Result<bool, Error> {
    let sync =
        coreav_isobmff::access::read_av1_sync(source, packet.offset, packet.size, &mut || Ok(()))?;
    Ok(sync == Some(true))
}

/// Whether the packet's first frame is a key frame, which replaces every
/// reference frame and context (VP9 bitstream specification 6.2 and 7.2).
fn vp9_key_frame<S: Source>(source: &mut S, packet: &StreamPacket) -> Result<bool, Error> {
    if packet.size == 0 {
        return Ok(false);
    }
    let mut head = [0u8; 1];
    source.read_exact_at(packet.offset, &mut head)?;
    let [bits] = head;
    // frame_marker (2), the profile's two bits, a reserved bit in profile
    // 3, show_existing_frame, frame_type (0 for a key frame).
    let flags = if bits & 0x30 == 0x30 { bits << 1 } else { bits };
    Ok(bits >> 6 == 2 && flags & 0x0C == 0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::{Container, InBand};
    use coreav_decode::{CodecConfig, ConfigKind, StreamConfig};
    use coreav_isobmff::{Rational, SliceSource};

    const IDR: &[u8] = &[0x65, 1];
    const I: &[u8] = &[0x41, 2];
    const SPS: &[u8] = &[0x67, 3];
    const OTHER_SPS: &[u8] = &[0x67, 4];

    /// Where decoding H.264 packets of `units` starts when the packets from
    /// `first` are presented. Every packet is marked as a sync sample, and
    /// the configuration record holds `SPS`.
    fn start(packets: &[&[&[u8]]], first: usize) -> usize {
        let mut bytes = Vec::new();
        let packets = packets
            .iter()
            .enumerate()
            .map(|(index, units)| {
                let offset = bytes.len() as u64;
                for unit in *units {
                    bytes.extend_from_slice(&u32::try_from(unit.len()).unwrap().to_be_bytes());
                    bytes.extend_from_slice(unit);
                }
                StreamPacket {
                    offset,
                    size: bytes.len() as u64 - offset,
                    pts: index as i64,
                    time: None,
                    dts: Some(index as i64),
                    duration: Some(1),
                    keyframe: true,
                    presented: index >= first,
                }
            })
            .collect();
        let mut stream = StreamConfig::new(Codec::H264);
        stream.config = Some(CodecConfig {
            kind: ConfigKind::Avcc,
            data: [&[1, 0, 0, 0, 0xff, 0xe1, 0, 2], SPS].concat(),
        });
        let video = VideoStream {
            container_color: Default::default(),
            indexed: false,
            lasts: false,
            container: Container::Mp4,
            stream_index: 0,
            stream,
            pixel_aspect: None,
            orientation: Some(coreav_frame::Orientation::UPRIGHT),
            time_base: Rational::from_int(1),
            presentation: None,
            packets,
            warnings: Vec::new(),
            prefix: Vec::new(),
            in_band: InBand::default(),
        };
        video.decode_start(&mut SliceSource::new(&bytes)).unwrap()
    }

    #[test]
    fn decoding_starts_at_the_last_idr_picture_not_at_a_sync_sample() {
        assert_eq!(start(&[&[IDR], &[I], &[IDR], &[I], &[I]], 4), 2);
        assert_eq!(start(&[&[IDR], &[I], &[I], &[I]], 3), 0);
        assert_eq!(start(&[&[I], &[I], &[I]], 2), 0);
        assert_eq!(start(&[&[IDR], &[IDR], &[IDR]], 1), 1);
    }

    #[test]
    fn parameter_sets_only_in_the_packets_passed_over_are_decoded() {
        assert_eq!(start(&[&[SPS, IDR], &[I], &[IDR]], 2), 2);
        assert_eq!(start(&[&[OTHER_SPS, IDR], &[I], &[IDR]], 2), 0);
        let repeated: &[&[&[u8]]] = &[&[OTHER_SPS, IDR], &[I], &[OTHER_SPS, IDR]];
        assert_eq!(start(repeated, 2), 2);
    }

    #[test]
    fn unreadable_packets_are_not_passed_over() {
        assert_eq!(start(&[&[IDR], &[&[]], &[IDR]], 2), 0);
        assert_eq!(start(&[&[IDR], &[IDR], &[&[]]], 2), 1);
    }
}
