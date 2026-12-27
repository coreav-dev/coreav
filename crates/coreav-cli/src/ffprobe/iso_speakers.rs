//! The speakers that PCM audio states in ISO base media and QuickTime files.

use super::names;
use coreav_isobmff::FourCc;
use coreav_isobmff::metadata::{EntryBox, SampleEntry};

/// The channel layout `ffprobe` names for a track of `channels` channels of
/// PCM, G.711 or QuickTime IMA ADPCM, which state their speakers in the sample
/// entry alone: `Some(None)` where it names none, `None` for other entries.
/// The last box that states as many speakers as there are channels decides,
/// those of a `wave` box included.
pub fn layout(entry: &SampleEntry, channels: u32) -> Option<Option<String>> {
    if !matches!(
        &entry.kind.0,
        b"ipcm"
            | b"fpcm"
            | b"sowt"
            | b"twos"
            | b"in24"
            | b"in32"
            | b"fl32"
            | b"fl64"
            | b"lpcm"
            | b"raw "
            | b"ulaw"
            | b"alaw"
            | b"ima4"
    ) {
        return None;
    }
    let channels = usize::try_from(channels).ok()?;
    let stated = entry.children.iter().rev().find_map(|child| {
        if child.kind == FourCc(*b"wave") {
            let inner = child.children();
            return inner
                .iter()
                .rev()
                .find_map(|inner| speakers(inner, channels));
        }
        speakers(child, channels)
    });
    Some(stated.and_then(|speakers| names::speaker_layout(&speakers)))
}

fn speakers(child: &EntryBox, channels: usize) -> Option<Vec<&'static str>> {
    match &child.kind.0 {
        b"chan" => described(&child.payload, channels),
        b"chnl" => positioned(&child.payload, channels),
        _ => None,
    }
    .filter(|speakers| speakers.len() == channels)
}

/// The speakers of a QuickTime `chan` box (QuickTime File Format, "Audio
/// channel layout"): a Core Audio layout tag, or, where that says so, a bitmap
/// or one description for each channel. A box that holds fewer descriptions than
/// it states counts as none, whatever its tag.
fn described(payload: &[u8], channels: usize) -> Option<Vec<&'static str>> {
    let word = |at: usize| {
        let bytes = payload.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    let (tag, bitmap) = (word(4)?, word(8)?);
    let descriptions = usize::try_from(word(12)?).ok()?;
    let stored = payload.get(16..)?.chunks_exact(20);
    if stored.len() < descriptions {
        return None;
    }
    match tag {
        0 => {
            if descriptions < channels {
                return None;
            }
            let label = |description: &[u8]| {
                let label = description.first_chunk().copied().map(u32::from_be_bytes);
                label.map_or(UNKNOWN, labelled)
            };
            Some(stored.take(channels).map(label).collect())
        }
        0x1_0000 => names::mask_speakers(bitmap),
        _ => {
            let speakers: Vec<_> = tagged(tag >> 16)?.split('+').collect();
            (usize::try_from(tag & 0xffff) == Ok(speakers.len())).then_some(speakers)
        }
    }
}

/// The speakers of a `chnl` box (ISO/IEC 14496-12 12.2.4) that describes
/// channels, whether or not it describes objects too.
fn positioned(payload: &[u8], channels: usize) -> Option<Vec<&'static str>> {
    let (explicit, stated, omitted, rest) = match payload {
        [0, 0, 0, 0, structure, 0, rest @ ..] if structure & 1 != 0 => (true, 0, None, rest),
        [0, 0, 0, 0, structure, defined, rest @ ..] if structure & 1 != 0 => {
            (false, *defined, Some(rest), rest)
        }
        // The structure and the order of formats, then the count of base
        // channels, which `ffprobe` wants to cover the positions.
        [1, 0, 0, 0, structure, base, 0, count, rest @ ..] if structure & 0x10 != 0 => {
            if usize::from(*count) != channels || base < count {
                return None;
            }
            (true, 0, None, rest)
        }
        // Only the first channel order is the one of the defined layouts.
        [1, 0, 0, 0, structure, _, defined, order, rest @ ..]
            if structure & 0x10 != 0 && order & 0xe == 0 =>
        {
            (false, *defined, (order & 1 != 0).then_some(rest), rest)
        }
        _ => return None,
    };
    if explicit {
        let mut rest = rest.iter();
        return (0..channels)
            .map(|_| {
                let position = *rest.next()?;
                if position == 126 {
                    // An azimuth and an elevation follow.
                    rest.nth(2)?;
                }
                let known = POSITIONS.get(usize::from(position));
                Some(known.copied().unwrap_or(UNKNOWN))
            })
            .collect();
    }
    let omitted = match omitted {
        Some(rest) => u64::from_be_bytes(*rest.first_chunk()?),
        None => 0,
    };
    let speakers: Vec<_> = configured(stated)?.split('+').collect();
    if omitted >> speakers.len() != 0 {
        return None;
    }
    let kept = speakers.into_iter().enumerate();
    let kept = kept.filter(|(i, _)| omitted >> i & 1 == 0);
    Some(kept.map(|(_, speaker)| speaker).collect())
}

/// What `ffprobe` calls a speaker it has no name for.
const UNKNOWN: &str = "UNK";

/// The speaker of a Core Audio channel label. `ffprobe` knows none from 49 on
/// (docs/known-divergences-ffprobe9.md).
fn labelled(label: u32) -> &'static str {
    match label {
        0 => "UNSD",
        35 => "WL",
        36 => "WR",
        37 => "LFE2",
        38 => "DL",
        39 => "DR",
        49 => "TSL",
        51 => "TSR",
        52 => "TBL",
        53 => "TBC",
        54 => "TBR",
        55 => "SSL",
        56 => "SSR",
        57 => "BFL",
        58 => "BFR",
        59 => "BFC",
        _ => usize::try_from(label)
            .ok()
            .and_then(|label| names::SPEAKERS.get(label.checked_sub(1)?).copied())
            .unwrap_or(UNKNOWN),
    }
}

/// The speakers of the `OutputChannelPosition` values (ISO/IEC 23091-3).
const POSITIONS: [&str; 32] = [
    "FL", "FR", "FC", "LFE", "SL", "SR", "FLC", "FRC", "BL", "BR", "BC", "SDL", "SDR", "SSL",
    "SSR", "WL", "WR", "TFL", "TFR", "TFC", "TBL", "TBR", "TBC", "TSL", "TSR", "TC", "LFE2", "BFL",
    "BFR", "BFC", "TTL", "TTR",
];

/// The speakers of a `ChannelConfiguration` (ISO/IEC 23091-3), in its order.
fn configured(configuration: u8) -> Option<&'static str> {
    Some(match configuration {
        1 => "FC",
        2 => "FL+FR",
        3 => "FC+FL+FR",
        4 => "FC+FL+FR+BC",
        5 => "FC+FL+FR+SL+SR",
        6 => "FC+FL+FR+SL+SR+LFE",
        7 => "FC+FLC+FRC+FL+FR+SL+SR+LFE",
        9 => "FL+FR+BC",
        10 => "FL+FR+SL+SR",
        11 => "FC+FL+FR+SL+SR+BC+LFE",
        12 => "FC+FL+FR+SL+SR+BL+BR+LFE",
        13 => {
            "FC+FLC+FRC+FL+FR+SSL+SSR+BL+BR+BC+LFE+LFE2+TFC+TFL+TFR+TSL+TSR+TC+TBL+TBR+TBC+BFC+BFL+BFR"
        }
        14 => "FC+FL+FR+SL+SR+LFE+TFL+TFR",
        _ => return None,
    })
}

/// The speakers of a Core Audio layout tag, without its channel count, in its
/// order. `ffprobe` names none from 183 on
/// (docs/known-divergences-ffprobe9.md); those left out here have a channel that
/// it has no name for.
fn tagged(tag: u32) -> Option<&'static str> {
    Some(match tag {
        100 => "FC",
        101 | 102 | 104 | 105 | 106 => "FL+FR",
        103 => "DL+DR",
        107 => "AMBI0+AMBI3+AMBI1+AMBI2",
        108 => "FL+FR+BL+BR",
        109 => "FL+FR+BL+BR+FC",
        110 => "FL+FR+BL+BR+FC+BC",
        111 => "FL+FR+BL+BR+FC+BC+SL+SR",
        112 => "FL+FR+BL+BR+TFL+TFR+TBL+TBR",
        113 => "FL+FR+FC",
        114 => "FC+FL+FR",
        115 => "FL+FR+FC+BC",
        116 => "FC+FL+FR+BC",
        117 => "FL+FR+FC+SL+SR",
        118 => "FL+FR+SL+SR+FC",
        119 => "FL+FC+FR+SL+SR",
        120 => "FC+FL+FR+SL+SR",
        121 => "FL+FR+FC+LFE+SL+SR",
        122 => "FL+FR+SL+SR+FC+LFE",
        123 => "FL+FC+FR+SL+SR+LFE",
        124 => "FC+FL+FR+SL+SR+LFE",
        125 => "FL+FR+FC+LFE+SL+SR+BC",
        126 => "FL+FR+FC+LFE+SL+SR+FLC+FRC",
        127 => "FC+FLC+FRC+FL+FR+SL+SR+LFE",
        128 => "FL+FR+FC+LFE+SL+SR+BL+BR",
        129 => "FL+FR+SL+SR+FC+LFE+FLC+FRC",
        130 => "FL+FR+FC+LFE+SL+SR+DL+DR",
        131 => "FL+FR+BC",
        132 => "FL+FR+SL+SR",
        133 => "FL+FR+LFE",
        134 => "FL+FR+LFE+BC",
        135 => "FL+FR+LFE+SL+SR",
        136 => "FL+FR+FC+LFE",
        137 => "FL+FR+FC+LFE+BC",
        138 => "FL+FR+SL+SR+LFE",
        139 => "FL+FR+SL+SR+FC+BC",
        140 => "FL+FR+SL+SR+FC+BL+BR",
        141 => "FC+FL+FR+SL+SR+BC",
        142 => "FC+FL+FR+SL+SR+BC+LFE",
        143 => "FC+FL+FR+SL+SR+BL+BR",
        144 => "FC+FL+FR+SL+SR+BL+BR+BC",
        145 => "FL+FR+FC+TFC+SDL+SDR+SL+SR+TFL+TFR+WL+WR+UNK+BC+LFE+LFE2",
        146 => "FL+FR+FC+TFC+SDL+SDR+SL+SR+TFL+TFR+WL+WR+UNK+BC+LFE+LFE2+FLC+FRC+UNK+UNK+UNK",
        148 => "FL+FR+SL+SR+FC+FLC+FRC",
        149 => "FC+LFE",
        150 => "FL+FC+FR",
        151 => "FL+FC+FR+BC",
        152 => "FL+FC+FR+LFE",
        153 => "FL+FR+BC+LFE",
        154 => "FL+FC+FR+BC+LFE",
        155 => "FL+FC+FR+SL+SR+BC",
        156 => "FL+FC+FR+SL+SR+BL+BR",
        157 => "FL+FC+FR+SL+SR+LFE+BC",
        158 => "FL+FC+FR+SL+SR+LFE+TC",
        159 => "FL+FC+FR+SL+SR+LFE+TFC",
        160 => "FL+FC+FR+SL+SR+LFE+BL+BR",
        161 => "FL+FC+FR+SL+SR+LFE+FLC+FRC",
        162 => "FL+FC+FR+SL+SR+LFE+SDL+SDR",
        163 => "FL+FC+FR+SL+SR+LFE+WL+WR",
        164 => "FL+FC+FR+SL+SR+LFE+TFL+TFR",
        165 => "FL+FC+FR+SL+SR+LFE+BC+TC",
        166 => "FL+FC+FR+SL+SR+LFE+BC+TFC",
        167 => "FL+FC+FR+SL+SR+LFE+TC+TFC",
        168 => "FC+FL+FR+LFE",
        169 => "FC+FL+FR+BC+LFE",
        170 => "FLC+FRC+FL+FR+SL+SR",
        171 => "FC+FL+FR+BL+BR+TC",
        172 => "FC+BC+FL+FR+BL+BR",
        173 => "FLC+FRC+FL+FR+SL+SR+LFE",
        174 => "FC+FL+FR+BL+BR+TC+LFE",
        175 => "FC+BC+FL+FR+BL+BR+LFE",
        176 => "FLC+FC+FRC+FL+FR+SL+SR",
        177 => "FLC+FC+FRC+FL+FR+SL+SR+LFE",
        178 => "FLC+FRC+FL+FR+SL+SR+BL+BR",
        179 => "FLC+FC+FRC+FL+FR+SL+BC+SR",
        180 => "FLC+FRC+FL+FR+SL+SR+BL+BR+LFE",
        181 => "FLC+FC+FRC+FL+FR+SL+BC+SR+LFE",
        182 => "FC+FL+FR+SL+SR+LFE+BC",
        183 => "FC+FL+FR+SL+SR+BL+BR+LFE",
        184 => "FC+FL+FR+SL+SR+LFE+TFL+TFR",
        185 => "FL+FR+BL+BR",
        186 => "FL+FR+FC+BL+BR",
        187 => "FL+FR+FC+LFE+BL+BR",
        188 => "FL+FR+FC+LFE+BC+SL+SR",
        189 => "FL+FR+FC+LFE+BL+BR+SL+SR",
        192 => "FL+FR+FC+LFE+SL+SR+BL+BR+TFL+TFR+TBL+TBR",
        193 => "FL+FR+FC+LFE+SL+SR+BL+BR+WL+WR+TFL+TFR+TSL+TSR+TBL+TBR",
        194 => "FL+FR+FC+LFE+SL+SR+TSL+TSR",
        195 => "FL+FR+FC+LFE+SL+SR+TFL+TFR+TBL+TBR",
        196 => "FL+FR+FC+LFE+SL+SR+BL+BR+TSL+TSR",
        197 => "FL+FR+BC+FC",
        198 => "FL+FR+SL+SR+BC+FC",
        199 => "FL+FR+SL+SR+BC+FC+LFE",
        200 => "FL+FC+FR+SL+BC+SR+LFE",
        201 => "FL+FR+SL+SR+BL+BR+FC+LFE",
        202 => "FL+FR+BL+BR+SL+SR+FC+LFE+TFL+TFR+TBL+TBR",
        203 => "FL+FR+BL+BR+SL+SR+FC+LFE+TFL+TFR+TSL+TSR+TBL+TBR",
        205 => "FL+FR+FC+LFE+SL+SR+TFL+TFR",
        210 => "FL+FR+FC+LFE+BL+BR+SSL+SSR+TFL+TFR+TBL+TBR",
        212 => "FL+FC+FR+BL+BR",
        213 => "FL+FC+FR+BL+BR+LFE",
        214 => "FL+FC+FR+SL+SR+BC+LFE",
        215 => "FL+FC+FR+SL+SR+BL+BR+LFE",
        216 => "FL+FR+BL+BR+FC",
        217 => "FL+FR+BL+BR+FC+LFE",
        218 => "FL+FR+SL+SR+FC+BC+LFE",
        219 => "FL+FR+BL+BR+SL+SR+FC+LFE",
        _ => return None,
    })
}
