//! x264's Matroska output as an Annex B byte stream
//! (`docs/design/transcode.md`, "The rates as FFmpeg gives them to libx264").
//!
//! x264's rate control counts the parameter sets it writes into a raw
//! stream. In Matroska they stand in the track's `CodecPrivate`, an
//! `avcC` record (ISO/IEC 14496-15, 5.3.3.1), and each picture is one
//! `SimpleBlock` of length-prefixed NAL units (RFC 9559, 5.1.3.4). The
//! reader needs no other element, so it reads the elements one after
//! another and does not check that they fit their parents. Segments and
//! clusters may have an unknown size (RFC 8794, 6.2).
//!
//! x264 states a fixed frame rate in the SPS when it gets a rate instead of
//! times, also for a source whose times are not even. FFmpeg's libx264 never
//! does, so the reader clears that flag.

use coreav_decode::{Error, ErrorKind};

const SEGMENT: u64 = 0x1853_8067;
const TRACKS: u64 = 0x1654_AE6B;
const TRACK_ENTRY: u64 = 0xAE;
const CODEC_PRIVATE: u64 = 0x63A2;
const CLUSTER: u64 = 0x1F43_B675;
const SIMPLE_BLOCK: u64 = 0xA3;

/// The longest element header: a 4-byte ID and an 8-byte size.
const MAX_HEADER: usize = 12;

const START_CODE: [u8; 4] = [0, 0, 0, 1];

fn invalid(what: &str) -> Error {
    Error::new(
        ErrorKind::Backend,
        format!("x264's Matroska output: {what}"),
    )
}

/// An element whose bytes the reader needs whole.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Configuration,
    Block,
}

#[derive(Debug)]
enum State {
    /// The bytes of an element's header read so far.
    Header,
    /// The bytes left of an element that is not needed.
    Skip(u64),
    /// An element that is kept until its `size` bytes are there.
    Keep(Kind, usize),
}

/// Reads x264's Matroska output incrementally.
#[derive(Debug)]
pub struct Reader {
    state: State,
    kept: Vec<u8>,
    max_bytes: usize,
    /// Bytes of a NAL unit's length, once the configuration has been read.
    length_size: Option<usize>,
}

impl Reader {
    /// A reader that keeps elements of at most `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            state: State::Header,
            kept: Vec::new(),
            max_bytes,
            length_size: None,
        }
    }

    /// Reads the next `bytes` and appends the NAL units they complete to
    /// `out`, each after a start code.
    pub fn push(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        while !bytes.is_empty() {
            match self.state {
                State::Header => {
                    let (byte, rest) = bytes.split_at(1);
                    self.kept.extend_from_slice(byte);
                    bytes = rest;
                    if let Some((id, size)) = header(&self.kept)? {
                        self.kept.clear();
                        self.state = self.enter(id, size)?;
                    }
                }
                State::Skip(left) => {
                    let taken = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len());
                    bytes = bytes.get(taken..).unwrap_or_default();
                    self.state = match left.saturating_sub(taken as u64) {
                        0 => State::Header,
                        left => State::Skip(left),
                    };
                }
                State::Keep(kind, size) => {
                    let missing = size.saturating_sub(self.kept.len());
                    let (taken, rest) = bytes.split_at(missing.min(bytes.len()));
                    self.kept.extend_from_slice(taken);
                    bytes = rest;
                    if self.kept.len() == size {
                        match kind {
                            Kind::Configuration => self.configuration(out)?,
                            Kind::Block => self.block(out)?,
                        }
                        self.kept.clear();
                        self.state = State::Header;
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks that the output does not end inside an element.
    pub fn finish(&self) -> Result<(), Error> {
        match self.state {
            State::Header if self.kept.is_empty() => Ok(()),
            _ => Err(invalid("it ends inside an element")),
        }
    }

    fn enter(&self, id: u64, size: Option<u64>) -> Result<State, Error> {
        if matches!(id, SEGMENT | TRACKS | TRACK_ENTRY | CLUSTER) {
            return Ok(State::Header);
        }
        let size = size.ok_or_else(|| invalid("an element of unknown size"))?;
        let kind = match id {
            CODEC_PRIVATE => Kind::Configuration,
            SIMPLE_BLOCK => Kind::Block,
            _ if size == 0 => return Ok(State::Header),
            _ => return Ok(State::Skip(size)),
        };
        match usize::try_from(size) {
            Ok(0) => Err(invalid("an empty element")),
            Ok(size) if size <= self.max_bytes => Ok(State::Keep(kind, size)),
            _ => Err(Error::new(
                ErrorKind::Limit,
                "x264's Matroska output: a picture over the size limit",
            )),
        }
    }

    fn configuration(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        let broken = || invalid("a broken avcC record");
        let [1, _, _, _, lengths, sequence_sets, rest @ ..] = self.kept.as_slice() else {
            return Err(broken());
        };
        let mut rest = rest;
        for _ in 0..sequence_sets & 31 {
            rest = append(unit(rest, 2).ok_or_else(broken)?, out)?;
        }
        let (picture_sets, mut rest) = rest.split_first().ok_or_else(broken)?;
        for _ in 0..*picture_sets {
            rest = append(unit(rest, 2).ok_or_else(broken)?, out)?;
        }
        self.length_size = Some(usize::from(lengths & 3) + 1);
        Ok(())
    }

    fn block(&mut self, out: &mut Vec<u8>) -> Result<(), Error> {
        let length_size = self
            .length_size
            .ok_or_else(|| invalid("a picture before the avcC record"))?;
        // Track 1, a 16-bit time and flags without lacing.
        let [0x81, _, _, flags, units @ ..] = self.kept.as_slice() else {
            return Err(invalid("a block of another track"));
        };
        if flags & 0x06 != 0 {
            return Err(invalid("a laced block"));
        }
        let mut rest = units;
        while !rest.is_empty() {
            let next = unit(rest, length_size)
                .ok_or_else(|| invalid("a NAL unit past the end of its block"))?;
            rest = append(next, out)?;
        }
        Ok(())
    }
}

/// The NAL unit that starts `bytes` with a length of `length_size` bytes,
/// and what follows it.
fn unit(bytes: &[u8], length_size: usize) -> Option<(&[u8], &[u8])> {
    let (length, rest) = bytes.split_at_checked(length_size)?;
    let length = length
        .iter()
        .fold(0usize, |sum, byte| (sum << 8) | usize::from(*byte));
    rest.split_at_checked(length)
}

/// Appends the NAL unit to `out`, a sequence parameter set without a fixed
/// frame rate, and returns what follows it.
fn append<'a>((unit, rest): (&[u8], &'a [u8]), out: &mut Vec<u8>) -> Result<&'a [u8], Error> {
    out.extend_from_slice(&START_CODE);
    if unit.first().is_some_and(|header| header & 31 == 7) {
        let changed = crate::annexb::without_fixed_frame_rate(unit)
            .map_err(|error| invalid(&format!("a broken sequence parameter set: {error}")))?;
        out.extend_from_slice(&changed);
    } else {
        out.extend_from_slice(unit);
    }
    Ok(rest)
}

/// The ID and size (`None` when unknown) of an element whose header
/// `bytes` hold, or `None` while bytes are missing (RFC 8794, 4 and 5).
fn header(bytes: &[u8]) -> Result<Option<(u64, Option<u64>)>, Error> {
    let bad = || invalid("a broken element header");
    if bytes.len() > MAX_HEADER {
        return Err(bad());
    }
    let Some(first) = bytes.first() else {
        return Ok(None);
    };
    let id_length = first.leading_zeros() as usize + 1;
    if id_length > 4 {
        return Err(bad());
    }
    let Some((id, size)) = bytes.split_at_checked(id_length) else {
        return Ok(None);
    };
    let Some(first) = size.first() else {
        return Ok(None);
    };
    let size_length = first.leading_zeros() as usize + 1;
    if size_length > 8 {
        return Err(bad());
    }
    if size.len() < size_length {
        return Ok(None);
    }
    let number = |bytes: &[u8]| {
        bytes
            .iter()
            .fold(0u64, |sum, byte| (sum << 8) | u64::from(*byte))
    };
    let ones = (1u64 << (7 * size_length)) - 1;
    let size = number(size) & ones;
    Ok(Some((number(id), (size != ones).then_some(size))))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// An SPS of x264 with a fixed frame rate: bit 0x08 of byte 18 is the flag.
    const SPS: [u8; 23] = [
        0x67, 0x64, 0, 0x0D, 0xAC, 0xD9, 0x41, 0x41, 0xFB, 0x01, 0x10, 0, 0, 0x3E, 0x90, 0, 0x0E,
        0xA6, 0x08, 0xF1, 0x42, 0x99, 0x60,
    ];

    fn avcc() -> Vec<u8> {
        let head = [1, 100, 0, 13, 0xFF, 0xE1, 0, SPS.len() as u8];
        [&head[..], &SPS, &[1, 0, 2, 0x68, 3]].concat()
    }

    /// The SPS that the reader makes of [`SPS`].
    fn free() -> Vec<u8> {
        let mut free = SPS.to_vec();
        free[18] = 0x00;
        free
    }

    fn element(id: &[u8], data: &[u8]) -> Vec<u8> {
        let size = u8::try_from(data.len()).unwrap() | 0x80;
        [id, &[size], data].concat()
    }

    /// The elements as x264 nests them: a Segment of unknown size, a tag it
    /// does not need, the track, and a cluster of two pictures.
    fn stream() -> Vec<u8> {
        let track = element(&[0x63, 0xA2], &avcc());
        let track = element(&[0xAE], &[element(&[0xD7], &[1]), track].concat());
        let blocks = [
            element(&[0xE7], &[0]),
            element(
                &[0xA3],
                &[0x81, 0, 0, 0x80, 0, 0, 0, 2, 6, 9, 0, 0, 0, 1, 0x65],
            ),
            element(
                &[0xA3],
                &[
                    &[0x81, 0, 40, 0, 0, 0, 0, SPS.len() as u8],
                    &SPS[..],
                    &[0, 0, 0, 1, 0x41],
                ]
                .concat(),
            ),
        ]
        .concat();
        [
            element(&[0x1A, 0x45, 0xDF, 0xA3], &[1, 2, 3]),
            vec![0x18, 0x53, 0x80, 0x67, 0xFF],
            element(&[0x15, 0x49, 0xA9, 0x66], &[]),
            element(&[0x16, 0x54, 0xAE, 0x6B], &track),
            element(&[0x1F, 0x43, 0xB6, 0x75], &blocks),
        ]
        .concat()
    }

    fn read(stream: &[u8], chunk: usize, max: usize) -> Result<Vec<u8>, Error> {
        let mut reader = Reader::new(max);
        let mut out = Vec::new();
        for bytes in stream.chunks(chunk) {
            reader.push(bytes, &mut out)?;
        }
        reader.finish()?;
        Ok(out)
    }

    #[test]
    fn the_units_come_out_in_order_whatever_the_chunks() {
        let free = free();
        let units: [&[u8]; 6] = [&free, &[0x68, 3], &[6, 9], &[0x65], &free, &[0x41]];
        let expected: Vec<u8> = units
            .iter()
            .flat_map(|unit| [&START_CODE[..], unit].concat())
            .collect();
        let stream = stream();
        for chunk in 1..=stream.len() {
            assert_eq!(read(&stream, chunk, 100).unwrap(), expected, "{chunk}");
        }
    }

    #[test]
    fn broken_streams_are_errors() {
        let whole = stream();
        let message = |stream: &[u8], max| read(stream, 7, max).unwrap_err().message;
        assert!(message(&whole[..whole.len() - 1], 100).contains("ends inside"));
        assert_eq!(read(&whole, 7, 35).unwrap_err().kind, ErrorKind::Limit);
        let block = |data: &[u8]| [&whole[..], &element(&[0xA3], data)].concat();
        for (data, what) in [
            (&[0x82, 0, 0, 0, 0, 0, 0, 1, 1][..], "another track"),
            (&[0x81, 0, 0, 2, 0, 0, 0, 1, 1], "laced"),
            (&[0x81, 0, 0, 0, 0, 0, 0, 2, 1], "past the end"),
            (&[0x81, 0, 0, 0, 0, 0], "past the end"),
            (&[0x81, 0, 0, 0, 0, 0, 0, 2, 0x67, 100], "broken sequence"),
            (&[], "empty"),
        ] {
            let found = message(&block(data), 100);
            assert!(found.contains(what), "{found}");
        }
        let early = element(&[0xA3], &[0x81, 0, 0, 0, 0, 0, 0, 1, 1]);
        assert!(message(&early, 100).contains("before the avcC"));
        let short = element(&[0x63, 0xA2], &avcc()[..avcc().len() - 1]);
        assert!(message(&short, 100).contains("broken avcC"));
        assert!(message(&[0xA3, 0xFF], 100).contains("unknown size"));
        assert!(message(&[0x08, 0x80], 100).contains("header"));
        assert!(message(&[0xA3, 0], 100).contains("header"));
    }
}
