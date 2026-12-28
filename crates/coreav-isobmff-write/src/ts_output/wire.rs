//! Transport packets (ITU-T H.222.0 2.4.3).

use super::unsupported;
use crate::ExtractError;
use std::io::Write;

const PACKET: usize = 188;
const PMT: u16 = 0x1000;
const VIDEO: u16 = 0x100;
const AUDIO: u16 = 0x101;
const SDT: u16 = 0x11;
/// How far the clock is behind the decode time of what is sent, in ticks of
/// 90 kHz.
const LEAD: u64 = 63_000;
/// Most ticks between two clocks: 100 ms (H.222.0 2.7.2).
const CLOCK_TICKS: u64 = 9_000;
const PROGRAM_TICKS: u64 = 9_000;
/// Bytes written at once.
const WRITE: usize = 256 << 10;
const SERVICE_TICKS: u64 = 45_000;

pub(super) struct Writer<W> {
    out: W,
    /// Packets not yet written to `out`.
    packets: Vec<u8>,
    /// The language of the audio, where there is an audio and it has one.
    audio: Option<Option<[u8; 3]>>,
    /// The descriptors of the video.
    video: Vec<u8>,
    /// Whether the tables also stand where no segment and no keyframe starts.
    repeats: bool,
    clock: Option<u64>,
    programs: Option<u64>,
    service: Option<u64>,
    /// The continuity counters of the PAT, the PMT, the SDT, the video and the
    /// audio.
    counters: [u8; 5],
}

/// What the first packet of a PES packet states.
#[derive(Clone, Copy, Default)]
struct Start {
    clock: Option<u64>,
    random_access: bool,
}

impl<W: Write> Writer<W> {
    /// A writer of one program: a video with its descriptors, and an audio with
    /// its language.
    pub(super) fn new(
        out: W,
        video: Vec<u8>,
        audio: Option<Option<[u8; 3]>>,
        repeats: bool,
    ) -> Self {
        Self {
            out,
            packets: Vec::with_capacity(WRITE),
            audio,
            video,
            repeats,
            clock: None,
            programs: None,
            service: None,
            counters: [0; 5],
        }
    }

    pub(super) fn video(
        &mut self,
        pts: u64,
        dts: u64,
        random_access: bool,
        data: &[u8],
    ) -> Result<(), ExtractError> {
        let clock = self.advance(dts)?;
        self.tables(clock, random_access)?;
        let mut header = vec![0, 0, 1, 0xe0, 0, 0, 0x80];
        if pts == dts {
            header.extend_from_slice(&[0x80, 5]);
            header.extend_from_slice(&time(pts, 2));
        } else {
            header.extend_from_slice(&[0xc0, 10]);
            header.extend_from_slice(&time(pts, 3));
            header.extend_from_slice(&time(dts, 1));
        }
        let start = Start {
            clock: Some(clock),
            random_access,
        };
        self.clock = Some(clock);
        self.pes(VIDEO, 3, start, &header, data)
    }

    /// Audio whose first frame is at `pts`, sent when the stream has come to
    /// the decode time `now`.
    pub(super) fn audio(&mut self, pts: u64, now: u64, data: &[u8]) -> Result<(), ExtractError> {
        let clock = self.advance(now)?;
        if self.clock.is_none() {
            self.state(clock)?;
        }
        if self.clock.is_some_and(|clock| clock >= pts) {
            return Err(unsupported("audio with a gap into MPEG-TS"));
        }
        self.tables(clock, false)?;
        let size = data.len().checked_add(8);
        let size = size.and_then(|size| u16::try_from(size).ok());
        let [high, low] = size
            .ok_or_else(|| unsupported("an audio packet too long for MPEG-TS"))?
            .to_be_bytes();
        let mut header = vec![0, 0, 1, 0xc0, high, low, 0x80, 0x80, 5];
        header.extend_from_slice(&time(pts, 2));
        let start = Start {
            clock: None,
            random_access: true,
        };
        self.pes(AUDIO, 4, start, &header, data)
    }

    /// Finishes the output and goes on in the one `open` gives, from the video
    /// frame with the decode time `dts`.
    pub(super) fn cut(
        &mut self,
        dts: u64,
        open: impl FnOnce() -> std::io::Result<W>,
    ) -> Result<(), ExtractError> {
        self.advance(dts)?;
        self.finish()?;
        self.packets.clear();
        self.out = open()?;
        (self.programs, self.service) = (None, None);
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Result<(), ExtractError> {
        self.out.write_all(&self.packets)?;
        self.out.flush()?;
        Ok(())
    }

    /// Brings the clock to where it is for the decode time `dts`, in steps
    /// that state it often enough.
    fn advance(&mut self, dts: u64) -> Result<u64, ExtractError> {
        let clock = clock(dts)?;
        while let Some(last) = self.clock
            && clock.saturating_sub(last) > CLOCK_TICKS
        {
            self.state(last.saturating_add(CLOCK_TICKS))?;
        }
        Ok(clock)
    }

    /// Writes a packet with only the clock.
    fn state(&mut self, clock: u64) -> Result<(), ExtractError> {
        self.tables(clock, false)?;
        let mut packet = [0xff; PACKET];
        // Without a payload the counter does not advance (2.4.3.3).
        let counter = self.counters.get(3).copied().unwrap_or(0).wrapping_sub(1);
        head(&mut packet, VIDEO, false, 2, counter);
        adaptation(&mut packet, 184, Some(clock), false);
        self.put(&packet)?;
        self.clock = Some(clock);
        Ok(())
    }

    fn tables(&mut self, clock: u64, force: bool) -> Result<(), ExtractError> {
        let repeats = self.repeats;
        let due = |last: Option<u64>, ticks| {
            last.is_none_or(|last| repeats && clock.saturating_sub(last) >= ticks)
        };
        if due(self.service, SERVICE_TICKS) {
            let table = [
                &[0x42, 0xf0, 37, 0, 1, 0xc1, 0, 0, 0xff, 1, 0xff, 0, 1, 0xfc][..],
                &[0x80, 20, 0x48, 18, 1, 6],
                b"FFmpeg",
                &[9],
                b"Service01",
            ];
            self.table(SDT, 2, &table.concat())?;
            self.service = Some(clock);
        }
        if force || due(self.programs, PROGRAM_TICKS) {
            self.table(0, 0, &[0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0])?;
            let audio = match self.audio {
                Some(Some([a, b, c])) => &[0x0f, 0xe1, 1, 0xf0, 6, 0x0a, 4, a, b, c, 0][..],
                Some(None) => &[0x0f, 0xe1, 1, 0xf0, 0],
                None => &[],
            };
            let described = u8::try_from(self.video.len()).unwrap_or(0);
            let size = u8::try_from(audio.len()).unwrap_or(0).saturating_add(18);
            let size = size.saturating_add(described);
            let table = [
                &[2, 0xb0, size, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0][..],
                &[0x1b, 0xe1, 0, 0xf0, described],
                &self.video,
                audio,
            ];
            self.table(PMT, 1, &table.concat())?;
            self.programs = Some(clock);
        }
        Ok(())
    }

    fn table(&mut self, pid: u16, counter: usize, section: &[u8]) -> Result<(), ExtractError> {
        let mut packet = [0xff; PACKET];
        head(&mut packet, pid, true, 1, self.count(counter));
        let crc = coreav_mpegts::crc32(section).to_be_bytes();
        let bytes = core::iter::once(0)
            .chain(section.iter().copied())
            .chain(crc);
        for (place, byte) in packet.iter_mut().skip(4).zip(bytes) {
            *place = byte;
        }
        self.put(&packet)?;
        Ok(())
    }

    fn pes(
        &mut self,
        pid: u16,
        counter: usize,
        start: Start,
        header: &[u8],
        data: &[u8],
    ) -> Result<(), ExtractError> {
        let (mut header, mut data) = (header, data);
        let mut start = Some(start);
        while !header.is_empty() || !data.is_empty() {
            let left = header.len().saturating_add(data.len());
            let first = start.take();
            let Start {
                clock,
                random_access,
            } = first.unwrap_or_default();
            let needed = match (clock, random_access) {
                (Some(_), _) => 8,
                (None, true) => 2,
                (None, false) => 0,
            };
            let field = needed.max(184usize.saturating_sub(left));
            let mut packet = [0xff; PACKET];
            let control = if field > 0 { 3 } else { 1 };
            head(
                &mut packet,
                pid,
                first.is_some(),
                control,
                self.count(counter),
            );
            adaptation(&mut packet, field, clock, random_access);
            let mut payload = packet
                .get_mut(field.saturating_add(4)..)
                .unwrap_or_default();
            for bytes in [&mut header, &mut data] {
                let size = bytes.len().min(payload.len());
                let (now, later) = bytes.split_at(size);
                let (place, free) = payload.split_at_mut(size);
                place.copy_from_slice(now);
                (*bytes, payload) = (later, free);
            }
            self.put(&packet)?;
        }
        Ok(())
    }

    fn put(&mut self, packet: &[u8; PACKET]) -> Result<(), ExtractError> {
        self.packets.extend_from_slice(packet);
        if self.packets.len() >= WRITE {
            self.out.write_all(&self.packets)?;
            self.packets.clear();
        }
        Ok(())
    }

    fn count(&mut self, counter: usize) -> u8 {
        self.counters.get_mut(counter).map_or(0, |counter| {
            let now = *counter;
            *counter = counter.wrapping_add(1);
            now
        })
    }
}

/// The clock when a packet with the decode time `dts` is sent.
pub(super) fn clock(dts: u64) -> Result<u64, ExtractError> {
    dts.checked_sub(LEAD).ok_or_else(super::range)
}

/// The latest that the clock can be when what is sent with the video at `dts`
/// has arrived: the next one stated, `following` being the next video.
pub(super) fn next_clock(dts: u64, following: Option<u64>) -> Result<u64, ExtractError> {
    let latest = clock(dts)?.saturating_add(CLOCK_TICKS);
    following.map_or(Ok(latest), |following| Ok(clock(following)?.min(latest)))
}

fn head(packet: &mut [u8; PACKET], pid: u16, start: bool, control: u8, counter: u8) {
    let [high, low] = pid.to_be_bytes();
    if let Some(head) = packet.first_chunk_mut() {
        *head = [
            0x47,
            high | if start { 0x40 } else { 0 },
            low,
            control << 4 | counter & 15,
        ];
    }
}

/// Writes an adaptation field of `size` bytes, its length byte included
/// (2.4.3.4). What it does not use stays stuffing.
fn adaptation(packet: &mut [u8; PACKET], size: usize, clock: Option<u64>, random_access: bool) {
    let mut fields = Vec::with_capacity(8);
    if let Some(length) = size.checked_sub(1).and_then(|n| u8::try_from(n).ok()) {
        fields.push(length);
        if length > 0 {
            let clocked = if clock.is_some() { 0x10 } else { 0 };
            fields.push(clocked | if random_access { 0x40 } else { 0 });
        }
        if let Some(clock) = clock {
            // The base in 33 bits, 6 reserved bits and an extension of 0.
            let [_, _, a, b, c, d, e, f] = (clock << 15 | 0x7e00).to_be_bytes();
            fields.extend_from_slice(&[a, b, c, d, e, f]);
        }
    }
    for (place, byte) in packet.iter_mut().skip(4).zip(fields) {
        *place = byte;
    }
}

/// A PTS or DTS field (2.4.3.6).
fn time(ticks: u64, prefix: u8) -> [u8; 5] {
    let bits = |shift: u32| u8::try_from(ticks >> shift & 0xff).unwrap_or(0);
    [
        prefix << 4 | (bits(30) & 7) << 1 | 1,
        bits(22),
        bits(14) | 1,
        bits(7),
        bits(0) << 1 | 1,
    ]
}
