//! Ogg Opus output (RFC 7845 over RFC 3533), for the packets of a checked
//! Opus encode (`docs/design/transcode.md`, "Ogg Opus output").

use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::io::{Error, ErrorKind, Result, Write};
use std::sync::LazyLock;

use crate::audio::SourceTags;

/// Samples at 48 kHz after which a page ends, as the pinned FFmpeg ends it:
/// one second.
const PAGE_SAMPLES: u64 = 48_000;

/// Segments in a page (RFC 3533 section 6, "page_segments").
const PAGE_SEGMENTS: usize = 255;

const CONTINUED: u8 = 1;
const FIRST: u8 = 2;
const LAST: u8 = 4;

/// RFC 3533 section 6, "CRC_checksum", a byte at a time.
static CRC: LazyLock<[u32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|byte| {
        (0..8).fold((byte as u32) << 24, |sum, _| {
            (sum << 1) ^ ((sum >> 31) * 0x04C1_1DB7)
        })
    })
});

fn crc(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |sum, byte| {
        let index = usize::from((sum >> 24) as u8 ^ byte);
        (sum << 8) ^ CRC.get(index).copied().unwrap_or_default()
    })
}

/// The identification header (RFC 7845 section 5.1) of a stream encoded from
/// samples at `input_rate`: channel mapping family 0 for mono and stereo, 1
/// for more channels.
pub(crate) fn head(channels: u8, pre_skip: u16, input_rate: u32) -> Vec<u8> {
    let mut head = b"OpusHead\x01".to_vec();
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_rate.to_le_bytes());
    head.extend_from_slice(&[0, 0]);
    head.extend_from_slice(&mapping(channels));
    head
}

/// The channel mapping family and its table (RFC 7845 section 5.1.1).
pub(crate) fn mapping(channels: u8) -> Vec<u8> {
    let Some((streams, coupled, places)) = coreav_worker::opus::surround(channels) else {
        return vec![0];
    };
    let mut table = vec![1, streams, coupled];
    table.extend_from_slice(places);
    table
}

/// The comment header (RFC 7845 section 5.2) with `encoder` as its tag of
/// that name and the source's tags as the pinned FFmpeg carries them: the stream's before the file's, a name given
/// twice taken once, and four names in their Vorbis comment spelling. With it,
/// how many of the comments are [`SourceTags::replaced`].
pub(crate) fn tags(encoder: &str, source: SourceTags<'_>) -> Result<(Vec<u8>, usize)> {
    const VENDOR: &[u8] = b"CoreAV";
    let mut file: Vec<_> = source
        .file
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for own in ["creation_time", "encoder"] {
        if let Some(at) = file.iter().position(|(k, _)| k.eq_ignore_ascii_case(own)) {
            file.swap_remove(at);
        }
    }
    let mut seen = HashSet::new();
    let mut replaced = 0;
    let comments: Vec<String> = std::iter::once(("encoder", encoder))
        .chain(source.stream.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .chain(file)
        .filter(|(key, _)| seen.insert(key.to_ascii_lowercase()))
        .map(|(key, value)| {
            replaced += usize::from(source.is_replaced(key, value));
            let name = match key.to_ascii_lowercase().as_str() {
                "album_artist" => "ALBUMARTIST",
                "track" => "TRACKNUMBER",
                "disc" => "DISCNUMBER",
                "comment" => "DESCRIPTION",
                _ => key,
            };
            format!("{name}={value}")
        })
        .collect();
    let size: usize = comments.iter().map(|c| c.len() + 4).sum();
    if size > crate::audio::MAX_TAG_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Opus comments exceed 128 MiB",
        ));
    }
    let mut out = b"OpusTags".to_vec();
    out.extend_from_slice(&(VENDOR.len() as u32).to_le_bytes());
    out.extend_from_slice(VENDOR);
    out.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for comment in &comments {
        out.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        out.extend_from_slice(comment.as_bytes());
    }
    Ok((out, replaced))
}

/// One logical stream's pages, written as they fill.
pub(crate) struct Pages<W> {
    out: W,
    serial: u32,
    sequence: u32,
    /// The granule position the open page counts its duration from.
    origin: u64,
    /// The granule position after the last packet completed in the open page.
    granule: Option<u64>,
    continued: bool,
    /// The open page is the first with audio, and the audio starts late.
    states_start: bool,
    laces: Vec<u8>,
    body: Vec<u8>,
}

impl<W: Write> Pages<W> {
    /// Writes the two header packets. The first audio packet starts at the
    /// granule position `start`.
    pub(crate) fn new(out: W, start: u64, head: &[u8], tags: &[u8]) -> Result<Self> {
        // RFC 3533 section 4 wants a serial number no other stream of a
        // chained file has, so equal inputs still get different ones.
        let serial = std::hash::RandomState::new().build_hasher().finish() as u32;
        let mut pages = Self {
            out,
            serial,
            sequence: 0,
            origin: 0,
            granule: None,
            continued: false,
            states_start: false,
            laces: Vec::with_capacity(PAGE_SEGMENTS),
            body: Vec::new(),
        };
        for header in [head, tags] {
            pages.lace(header)?;
            pages.granule = Some(0);
            pages.end(false)?;
        }
        pages.origin = start;
        pages.states_start = start > 0;
        Ok(pages)
    }

    /// Adds an audio packet that ends at `granule`; `last` ends the stream.
    /// Late audio needs two packets or more: its start is the first audio
    /// page's granule position less the samples on that page, which a last
    /// page that trims its samples cannot state (RFC 7845 section 4.5).
    pub(crate) fn packet(&mut self, packet: &[u8], granule: u64, last: bool) -> Result<()> {
        let fits = self.laces.len() + packet.len() / 255 < PAGE_SEGMENTS;
        if last && fits && self.states_start && self.granule.is_some() {
            self.end(false)?;
        }
        self.lace(packet)?;
        self.granule = Some(granule);
        if last || granule.saturating_sub(self.origin) >= PAGE_SAMPLES {
            self.end(last)?;
        }
        Ok(())
    }

    fn lace(&mut self, packet: &[u8]) -> Result<()> {
        // A packet whose length divides by 255 ends with an empty segment.
        let mut rest = packet;
        loop {
            if self.laces.len() == PAGE_SEGMENTS {
                self.end(false)?;
            }
            let (segment, after) = rest.split_at(rest.len().min(255));
            self.laces.push(segment.len() as u8);
            self.body.extend_from_slice(segment);
            rest = after;
            if segment.len() < 255 {
                return Ok(());
            }
        }
    }

    fn end(&mut self, last: bool) -> Result<()> {
        let mut flags = 0;
        if self.continued {
            flags |= CONTINUED;
        }
        if self.sequence == 0 {
            flags |= FIRST;
        }
        if last {
            flags |= LAST;
        }
        let mut page = b"OggS\0".to_vec();
        page.push(flags);
        page.extend_from_slice(&self.granule.unwrap_or(u64::MAX).to_le_bytes());
        page.extend_from_slice(&self.serial.to_le_bytes());
        page.extend_from_slice(&self.sequence.to_le_bytes());
        page.extend_from_slice(&[0; 4]);
        page.push(self.laces.len() as u8);
        page.extend_from_slice(&self.laces);
        page.extend_from_slice(&self.body);
        let sum = crc(&page).to_le_bytes();
        if let Some(field) = page.get_mut(22..26) {
            field.copy_from_slice(&sum);
        }
        self.out.write_all(&page)?;
        self.continued = self.laces.last() == Some(&255);
        self.states_start &= self.granule.is_none();
        self.origin = self.granule.take().unwrap_or(self.origin);
        self.sequence = self.sequence.wrapping_add(1);
        self.laces.clear();
        self.body.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Flags, granule position, segments and body of each page, each page's
    /// checksum, serial and sequence number checked.
    fn read(mut bytes: &[u8]) -> Vec<(u8, u64, Vec<u8>, Vec<u8>)> {
        let mut pages = Vec::new();
        let serial = bytes[14..18].to_vec();
        while !bytes.is_empty() {
            assert_eq!(&bytes[..5], b"OggS\0");
            let count = usize::from(bytes[26]);
            let laces = bytes[27..27 + count].to_vec();
            let end = 27 + count + laces.iter().map(|l| usize::from(*l)).sum::<usize>();
            let mut page = bytes[..end].to_vec();
            page[22..26].fill(0);
            assert_eq!(crc(&page).to_le_bytes(), bytes[22..26]);
            assert_eq!(page[14..18], serial);
            assert_eq!(page[18..22], (pages.len() as u32).to_le_bytes());
            pages.push((
                page[5],
                u64::from_le_bytes(page[6..14].try_into().unwrap()),
                laces,
                page[27 + count..].to_vec(),
            ));
            bytes = &bytes[end..];
        }
        pages
    }

    fn write(start: u64, tags: &[u8], sizes: &[usize], granule: impl Fn(usize) -> u64) -> Vec<u8> {
        let mut out = Vec::new();
        let mut pages = Pages::new(&mut out, start, b"head", tags).unwrap();
        for (i, size) in sizes.iter().enumerate() {
            let last = i + 1 == sizes.len();
            pages
                .packet(&vec![i as u8; *size], granule(i), last)
                .unwrap();
        }
        out
    }

    #[test]
    fn the_first_page_is_the_pinned_ffmpegs_with_its_serial_number() {
        let mut pages = Pages::new(Vec::new(), 0, &head(1, 312, 48_000), b"tags").unwrap();
        pages.packet(&[0], 1, true).unwrap();
        let mut page = pages.out[..47].to_vec();
        page[14..18].copy_from_slice(&0xBF42_6AF2u32.to_le_bytes());
        page[22..26].fill(0);
        let sum = crc(&page);
        page[22..26].copy_from_slice(&sum.to_le_bytes());
        assert_eq!(
            page,
            b"OggS\0\x02\0\0\0\0\0\0\0\0\xf2\x6a\x42\xbf\0\0\0\0\xc0\xa5\x1b\x47\
              \x01\x13OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0"
        );
    }

    #[test]
    fn pages_end_at_a_second_and_at_the_end() {
        let bytes = write(32_576, b"tags", &[300; 51], |i| {
            32_576 + 960 * (i as u64 + 1).min(50) + u64::from(i == 50)
        });
        let pages = read(&bytes);
        let shape: Vec<_> = pages.iter().map(|p| (p.0, p.1, p.2.len())).collect();
        assert_eq!(
            shape,
            [(2, 0, 1), (0, 0, 1), (0, 80_576, 100), (4, 80_577, 2)]
        );
        let exact = read(&write(0, b"tags", &[300; 50], |i| 960 * (i as u64 + 1)));
        assert_eq!(exact.len(), 3, "no empty page after a full last one");
        assert_eq!((exact[2].0, exact[2].1), (4, 48_000));
    }

    #[test]
    fn late_audio_never_ends_on_its_first_page() {
        let shape = |start: u64, sizes: &[usize]| -> Vec<_> {
            let ends = start + 960 * sizes.len() as u64 - 100;
            let granule = |i: usize| (start + 960 * (i as u64 + 1)).min(ends);
            read(&write(start, b"tags", sizes, granule))
                .iter()
                .skip(2)
                .map(|p| (p.0, p.1, p.2.len()))
                .collect()
        };
        assert_eq!(shape(0, &[300; 3]), [(4, 2_780, 6)]);
        assert_eq!(
            shape(5_000, &[300; 3]),
            [(0, 6_920, 4), (4, 7_780, 2)],
            "the last packet has a page of its own"
        );
        assert_eq!(
            shape(5_000, &[300; 51]),
            [(0, 53_000, 100), (4, 53_860, 2)],
            "a second page needs no other"
        );
        assert_eq!(
            shape(5_000, &[1276; 43]),
            [(0, 45_320, 255), (5, 46_180, 3)],
            "nor does a last packet that crosses to it"
        );
    }

    #[test]
    fn a_full_page_carries_its_packet_over() {
        let pages = read(&write(0, b"tags", &[1276; 106], |i| 960 * (i as u64 + 1)));
        let shape: Vec<_> = pages
            .iter()
            .skip(2)
            .map(|p| (p.0, p.1, p.2.len(), p.2.last().copied()))
            .collect();
        assert_eq!(
            shape,
            [
                (0, 40_320, 255, Some(255)),
                (1, 81_600, 255, Some(1)),
                (4, 101_760, 126, Some(1)),
            ]
        );
        let body: Vec<u8> = pages.iter().skip(2).flat_map(|p| p.3.clone()).collect();
        assert_eq!(body.len(), 1276 * 106);
    }

    #[test]
    fn a_multiple_of_255_bytes_ends_with_an_empty_segment() {
        let pages = read(&write(0, b"tags", &[510], |_| 10));
        assert_eq!(pages[2].2, [255, 255, 0]);
    }

    #[test]
    fn long_comments_span_pages_without_a_granule_position() {
        let tags = vec![7; 255 * 255 + 10];
        let pages = read(&write(0, &tags, &[1], |_| 648));
        let shape: Vec<_> = pages.iter().map(|p| (p.0, p.1, p.2.len())).collect();
        assert_eq!(
            shape,
            [(2, 0, 1), (0, u64::MAX, 255), (1, 0, 1), (4, 648, 1)]
        );
    }

    #[test]
    fn comments_take_the_streams_tags_first_and_rename_four() {
        let pairs = |list: &[(&str, &str)]| -> Vec<(String, String)> {
            list.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect()
        };
        let (header, replaced) = tags(
            "CoreAV libopus",
            SourceTags {
                stream: &pairs(&[("title", "a"), ("ENCODER", "x"), ("creation_time", "t")]),
                file: &pairs(&[
                    ("creation_time", "u"),
                    ("TITLE", "b"),
                    ("track", "1/2"),
                    ("Album_Artist", "c"),
                    ("encoder", "y"),
                    ("disc", "3"),
                    ("COMMENT", "d=e"),
                ]),
                replaced: &Default::default(),
            },
        )
        .unwrap();
        assert_eq!(replaced, 0);
        let mut rest = header.strip_prefix(b"OpusTags").unwrap();
        let word = |rest: &mut &[u8]| {
            let (n, after) = rest.split_at(4);
            *rest = after;
            u32::from_le_bytes(n.try_into().unwrap()) as usize
        };
        let vendor = word(&mut rest);
        assert_eq!(&rest[..vendor], b"CoreAV");
        rest = &rest[vendor..];
        let mut list = Vec::new();
        for _ in 0..word(&mut rest) {
            let n = word(&mut rest);
            list.push(std::str::from_utf8(&rest[..n]).unwrap());
            rest = &rest[n..];
        }
        assert!(rest.is_empty());
        list.sort_unstable();
        assert_eq!(
            list,
            [
                "ALBUMARTIST=c",
                "DESCRIPTION=d=e",
                "DISCNUMBER=3",
                "TRACKNUMBER=1/2",
                "creation_time=t",
                "encoder=CoreAV libopus",
                "title=a",
            ]
        );
    }
}
