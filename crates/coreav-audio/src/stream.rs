//! One decoding request after its track is chosen: the decoder, the
//! accounting of samples (trimming, concealment, limits, warnings) and,
//! with several threads, the pool that decodes packets in parallel
//! (`docs/design/audio-decode.md`, "Threads").

#[cfg(feature = "aac")]
use crate::aac::{self, AacDecoder};
use crate::conversion::Plan;
use crate::convert::{default_mask, interleave};
use crate::decode::{
    Codec, Gaps, Options, OutputFormat, SampleFormat, SilenceSpan, Sink, StreamFormat, Summary,
    Timeline, jump_in, part, scale,
};
use crate::flac::{FlacDecoder, StreamInfo};
use crate::mp3::{self, Mp3Decoder};
use crate::{Error, LimitKind, Limits, Pcm, Warning};
use core::ops::Range;
use coreav_opus::{Head, MultistreamDecoder};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{Scope, ScopedJoinHandle};

/// The most threads a request uses.
pub const MAX_THREADS: usize = 16;

/// What a job of the pool may cost, in bytes (see [`cost`]).
const JOB_BYTES: u64 = 2 << 20;
/// Packets in one job at most.
const JOB_PACKETS: usize = 256;
/// Bytes the pool may hold, in packets read and samples decoded or being
/// decoded, before they are written: 64 MiB, plus at most one job. A
/// packet costs its bytes plus 8 bytes for each sample it decodes to (its
/// planar buffer and its output), the sample count read from its frame
/// header before it is decoded, so the bound holds whatever a frame codes
/// (RFC 9639 section 11) and however large its packets are.
const IN_FLIGHT_BYTES: u64 = 64 << 20;

/// The cost of a packet of `bytes` bytes that decodes to `samples`
/// samples, all channels counted, with 128 bytes for its bookkeeping (its
/// buffer's header and allocation, its place in a job and in the results).
fn cost(bytes: usize, samples: u64) -> u64 {
    (bytes as u64)
        .saturating_add(samples.saturating_mul(8))
        .saturating_add(128)
}

/// The largest packet buffer kept for reuse, and the most kept in all:
/// buffers outside the bound are freed when their packet is written, so a
/// buffer that once held a large packet does not stay large unseen.
const SPARE_BUFFER_BYTES: usize = 1 << 20;
const SPARE_TOTAL_BYTES: usize = 16 << 20;

/// The most packets, and bytes, a job's priming copies (`Worker::priming`).
const MAX_PRIMING: usize = 64;
const MAX_PRIMING_BYTES: usize = 256 << 10;

/// The most samples per channel a damaged packet is replaced by: 2^16, the
/// largest frame of the codecs decoded (FLAC's 65,535).
const MAX_CONCEALED: u64 = 1 << 16;

/// Packets held back at most until it is known whether an offset lasts
/// ([`Output::settle`]), for packets of very few samples.
const MAX_HELD: usize = 1024;

#[derive(Clone)]
enum Decoder {
    Flac(FlacDecoder),
    Mp3(Box<Mp3Decoder>),
    Opus(Box<Opus>),
    #[cfg(feature = "aac")]
    Aac(Box<AacDecoder>),
}

/// What decoding left that packets after the next can need, beyond the
/// priming ones ([`Worker::priming`]): AAC's coupling channels.
#[derive(Clone, Default)]
struct History {
    #[cfg(feature = "aac")]
    coupling: coreav_aac::CouplingOverlaps,
}

impl History {
    /// Takes what it lacks of the packets passed over from `before`, which
    /// they left.
    fn take_over(&mut self, before: &Self) -> Result<(), Error> {
        #[cfg(feature = "aac")]
        self.coupling
            .take_over(&before.coupling)
            .map_err(crate::aac::convert)?;
        #[cfg(not(feature = "aac"))]
        let _ = before;
        Ok(())
    }
}

/// An Opus track's decoder, the order of its channels in the output and
/// the planes of the sample being decoded.
#[derive(Clone)]
struct Opus {
    decoder: MultistreamDecoder,
    layout: coreav_opus::Layout,
    /// The output order is the header's, so the planes are taken as they
    /// are.
    in_order: bool,
    planes: Vec<f32>,
}

/// A decoder with its buffer: the one of a single-threaded request, or one
/// per thread of the pool.
#[derive(Clone)]
struct Worker {
    decoder: Decoder,
    pcm: Pcm,
    format: SampleFormat,
}

/// What decoding one packet gave besides its samples.
#[derive(Clone, Copy, Debug)]
struct Decoded {
    /// Samples per channel.
    frames: u64,
    crc_ok: bool,
    trailing: bool,
}

impl Worker {
    /// Starts a job: a decoder whose frames depend on the ones before
    /// forgets them (the job's priming packets set its state again).
    /// A job's first packet, its priming included, is packet `position`
    /// of the stream (counted from 0): AAC's noise depends on it.
    fn reset(&mut self, position: u64) {
        match &mut self.decoder {
            Decoder::Flac(_) => {}
            Decoder::Mp3(decoder) => decoder.reset(),
            Decoder::Opus(opus) => opus.decoder.reset(),
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => {
                decoder.reset();
                decoder.set_position(position);
            }
        }
        let _ = position;
    }

    /// The packets at the end of `packets` that a job starting after them
    /// decodes first, so that its first packet decodes as it would in one
    /// pass (`docs/design/audio-decode.md`, "Threads"): none for FLAC, whose
    /// frames stand alone. An MP3 frame needs the state of the filter
    /// banks, which each channel's two last granules set (the synthesis
    /// filter reads back into the granule before the last, through its
    /// IMDCT overlap): the frames back to the second granule of each
    /// channel, the second channel only once a stereo frame has passed
    /// (`stereo`; before, its state is the reset one). Those frames need
    /// the main data of the frames before them (`main_data_begin`, at most
    /// 511 bytes back): before them, frames with at least 511 bytes of it.
    /// At most [`MAX_PRIMING`] packets and [`MAX_PRIMING_BYTES`] bytes: a
    /// stream that needs more (frames without main data, long runs of one
    /// channel) is primed with that much, and its job boundaries may then
    /// differ from one pass. An AAC frame needs the overlap and window
    /// shape of the frame before, which that frame alone sets: one packet.
    /// A coupling channel that frame lacks needs an earlier one: the job is
    /// then decoded again after the ones before it ([`Done::after`]).
    fn priming(&self, packets: &[&[u8]], stereo: bool) -> usize {
        match &self.decoder {
            Decoder::Flac(_) | Decoder::Opus(_) => 0,
            #[cfg(feature = "aac")]
            Decoder::Aac(_) => packets.len().min(1),
            Decoder::Mp3(_) => {
                let mut count = 0;
                let mut bytes = 0usize;
                let mut granules = [0usize; 2];
                let needed = [2, if stereo { 2 } else { 0 }];
                let mut main = 0;
                for packet in packets.iter().rev() {
                    bytes = bytes.saturating_add(packet.len());
                    if count >= MAX_PRIMING || bytes > MAX_PRIMING_BYTES {
                        break;
                    }
                    count += 1;
                    if granules[0] < needed[0] || granules[1] < needed[1] {
                        if let Ok(header) = mp3::Header::parse(packet) {
                            granules[0] += header.granules();
                            if header.channels() == 2 {
                                granules[1] += header.granules();
                            }
                        }
                    } else {
                        main += mp3::main_bytes(packet);
                        if main >= mp3::RESERVOIR {
                            break;
                        }
                    }
                }
                count
            }
        }
    }

    /// Decodes `data` and writes its samples, interleaved in the output
    /// format, into `out` from byte `at` on, growing it as needed; bytes
    /// past them are left as they were.
    fn decode(&mut self, data: &[u8], out: &mut Vec<u8>, at: usize) -> Result<Decoded, Error> {
        let decoded = match &mut self.decoder {
            Decoder::Flac(decoder) => {
                let frame = decoder.decode(data, &mut self.pcm)?;
                Decoded {
                    frames: u64::from(frame.block_size),
                    crc_ok: frame.crc_ok,
                    trailing: frame.bytes < data.len(),
                }
            }
            Decoder::Mp3(decoder) => {
                let frame = decoder.decode(data, &mut self.pcm)?;
                Decoded {
                    frames: frame.header.samples() as u64,
                    crc_ok: frame.crc_ok,
                    trailing: frame.bytes < data.len(),
                }
            }
            Decoder::Opus(opus) => {
                let frames = opus.decoder.decode(data, &mut opus.planes)?;
                let channels = opus.decoder.channels();
                if opus.in_order {
                    self.pcm.swap_float(channels, frames, &mut opus.planes);
                } else {
                    let planes = self.pcm.float_buffer(channels, frames);
                    // WAV's channel order, from the header's.
                    for (channel, plane) in planes.chunks_exact_mut(frames.max(1)).enumerate() {
                        let first = opus.layout.opus_channel(channel) * frames;
                        if let Some(decoded) = opus.planes.get(first..first + frames) {
                            plane.copy_from_slice(decoded);
                        }
                    }
                }
                Decoded {
                    frames: frames as u64,
                    crc_ok: true,
                    trailing: false,
                }
            }
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => Decoded {
                frames: decoder.decode(data, &mut self.pcm)?,
                crc_ok: true,
                trailing: false,
            },
        };
        interleave(&self.pcm, 0, self.pcm.frames(), self.format, out, at);
        Ok(decoded)
    }

    /// Packets before the last one decoded were passed over
    /// ([`Stream::skip`]).
    fn pass_over(&mut self) {
        #[cfg(feature = "aac")]
        if let Decoder::Aac(decoder) = &mut self.decoder {
            decoder.pass_over();
        }
    }

    /// Whether the last packet was not decoded because it needs one passed
    /// over.
    fn lacks_history(&self) -> bool {
        match &self.decoder {
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => decoder.lacks_history(),
            _ => false,
        }
    }

    /// What the packets decoded so far leave to later ones.
    fn history(&self) -> History {
        match &self.decoder {
            Decoder::Flac(_) | Decoder::Mp3(_) | Decoder::Opus(_) => History::default(),
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => History {
                coupling: decoder.coupling().clone(),
            },
        }
    }

    /// Takes what this decoder lacks of the packets passed over from
    /// `before`, which they left.
    fn take_over(&mut self, before: &History) -> Result<(), Error> {
        #[cfg(feature = "aac")]
        if let Decoder::Aac(decoder) = &mut self.decoder {
            decoder.take_over(&before.coupling)?;
        }
        #[cfg(not(feature = "aac"))]
        let _ = before;
        Ok(())
    }

    /// Decodes `job`'s packets, after its priming ones and with what
    /// `before`, which the job before left, adds to them. Without it,
    /// stops at a packet that needs it ([`Done::after`]).
    fn run(
        &mut self,
        job: Job,
        before: Option<&History>,
        scratch: &mut Vec<u8>,
    ) -> Result<Done, Error> {
        self.reset(job.position);
        for pending in &job.prime {
            let _ = self.decode(&pending.data, scratch, 0);
        }
        if job.position > 0 {
            self.pass_over();
        }
        if let Some(before) = before {
            self.take_over(before)?;
        }
        let mut bytes = Vec::new();
        let mut results = Vec::with_capacity(job.packets.len());
        for pending in &job.packets {
            let at = bytes.len();
            let result = self.decode(&pending.data, &mut bytes, at);
            if self.lacks_history() {
                break;
            }
            results.push((result, bytes.len()));
        }
        Ok(Done {
            after: self.history(),
            job,
            bytes,
            results,
        })
    }

    /// The samples per channel every packet decodes to, for a codec whose
    /// packets all decode to as many.
    fn packet_frames(&self) -> Option<u64> {
        match &self.decoder {
            Decoder::Flac(_) | Decoder::Mp3(_) | Decoder::Opus(_) => None,
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => Some(decoder.frame_length() as u64),
        }
    }

    /// The samples per channel a packet will decode to, from its header.
    fn frames_hint(&self, data: &[u8]) -> Option<u64> {
        match &self.decoder {
            Decoder::Flac(_) => crate::flac::frame_samples(data).map(u64::from),
            Decoder::Mp3(_) => mp3::Header::parse(data).ok().map(|h| h.samples() as u64),
            Decoder::Opus(_) => None,
            #[cfg(feature = "aac")]
            Decoder::Aac(decoder) => Some(decoder.frame_length() as u64),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Trim {
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// The duration the packet ends at when it decodes to more.
    pub(crate) declared: Option<Duration>,
    /// When the container says the packet starts.
    pub(crate) time: Option<Time>,
    /// When the packet after it starts, in samples from the first packet's
    /// start, where an edit list ends by these times.
    pub(crate) next: Option<u64>,
}

/// Corrections with less sound than this between them can cancel out
/// ([`Output::comes_back`]), in seconds.
const CORRECTED_TOGETHER: u64 = 10;

/// Corrections of the output with [`Gaps::Fill`], close together.
#[derive(Clone, Copy, Default)]
struct Corrected {
    /// The sample of the first one, moved past the silence written since.
    from: u64,
    /// Samples per channel written as silence, less those left out.
    by: i64,
    /// Whether one of them cut a burst.
    burst: bool,
}

/// What to write of a decoded packet.
#[derive(Clone, Copy)]
struct Packet {
    /// Samples per channel it decoded to.
    frames: u64,
    /// Samples to leave out at its start and end.
    start: u64,
    end: u64,
    time: Option<Time>,
    next: Option<u64>,
}

/// A packet's start.
#[derive(Clone, Copy)]
pub(crate) struct Time {
    /// Samples from the first packet's start.
    pub(crate) at: u64,
    /// The samples a tick of the container's clock lasts, rounded up.
    pub(crate) tick: u64,
}

/// A packet's duration in an MP4 track.
#[derive(Clone, Copy)]
pub(crate) struct Duration {
    /// Ticks from the first packet to this one.
    pub(crate) start: u64,
    pub(crate) ticks: u32,
    /// Ticks a second.
    pub(crate) timescale: u64,
    /// The first sample presented, counted from the first packet.
    pub(crate) presented: u64,
}

impl Duration {
    /// How many of a packet's `frames` samples at `rate` the duration
    /// covers. One less than a tick short of the packet is the packet's own
    /// duration, rounded: its timescale cannot state the whole packet.
    fn covers(self, frames: u64, rate: u64) -> u64 {
        let next = (u128::from(self.ticks) + 1) * u128::from(rate);
        if next > u128::from(frames) * u128::from(self.timescale) {
            frames
        } else {
            scale(u64::from(self.ticks), rate, self.timescale)
        }
    }

    /// How many of the `frames` samples from sample `position` on stay: all
    /// of them when the duration ends before anything is presented.
    fn keeps(self, position: u64, frames: u64, rate: u64) -> u64 {
        let covered = self.covers(frames, rate);
        if position.saturating_add(covered) <= self.presented {
            frames
        } else {
            covered
        }
    }

    /// Whether the packet's time puts its start at sample `position`, to
    /// within a tick.
    fn starts_at(self, position: u64, rate: u64) -> bool {
        let time = u128::from(self.start) * u128::from(rate);
        let frames = u128::from(position) * u128::from(self.timescale);
        time.abs_diff(frames) <= u128::from(rate)
    }
}

/// A packet handed to the pool.
struct Pending {
    data: Vec<u8>,
    duration: Option<u64>,
    trim: Trim,
}

/// Packets for one thread, in stream order.
struct Job {
    seq: u64,
    cost: u64,
    /// The stream position of the job's first packet, priming included.
    position: u64,
    /// Copies of the packets before `packets`, decoded first for the
    /// decoder's state, their samples dropped ([`Worker::priming`]).
    prime: Vec<Pending>,
    packets: Vec<Pending>,
}

/// A decoded job: the packets' samples back to back in `bytes`, and per
/// packet its result and where its samples end. Fewer results than packets
/// say that the next packet needs one before the priming ones.
struct Done {
    job: Job,
    bytes: Vec<u8>,
    results: Vec<(Result<Decoded, Error>, usize)>,
    /// What the job left.
    after: History,
}

/// What a thread of the pool sends back.
enum Message {
    Done(Box<Done>),
    /// The thread stopped before the queue closed.
    Stopped,
}

/// Sends [`Message::Stopped`] when dropped armed: when its thread unwinds.
struct Alive {
    sender: mpsc::Sender<Message>,
    armed: bool,
}

impl Alive {
    /// The thread ends normally.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.sender.send(Message::Stopped);
        }
    }
}

/// Threads that decode jobs as they come, while the caller's thread reads
/// packets and writes what was decoded, in order.
struct Pool<'scope> {
    jobs: Option<mpsc::Sender<Job>>,
    done: mpsc::Receiver<Message>,
    _threads: Vec<ScopedJoinHandle<'scope, ()>>,
    job: Vec<Pending>,
    job_cost: u64,
    /// The priming packets of the next job, and their cost.
    prime: Vec<Pending>,
    prime_cost: u64,
    /// Whether an MP3 frame of two channels has been handed out.
    stereo: bool,
    /// Packets handed to the pool so far.
    handed: u64,
    next_seq: u64,
    next_commit: u64,
    waiting: BTreeMap<u64, Done>,
    in_flight: u64,
    /// Decodes a job again that needs `history`.
    worker: Worker,
    /// What the last job written left.
    history: History,
    /// Packet buffers of written jobs, reused.
    spare: Vec<Vec<u8>>,
    /// The capacity of the buffers in `spare`.
    spare_bytes: usize,
}

impl<'scope> Pool<'scope> {
    fn start<'env>(scope: &'scope Scope<'scope, 'env>, threads: usize, worker: &Worker) -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (finished, done) = mpsc::channel::<Message>();
        let queue = Arc::new(Mutex::new(queue));
        let handles = (0..threads)
            .map(|_| {
                let queue = Arc::clone(&queue);
                let finished = finished.clone();
                let mut worker = worker.clone();
                scope.spawn(move || {
                    // Tells the caller's thread if this one stops early,
                    // which none should: a job it held would never come
                    // back, and the caller would wait for it forever.
                    let guard = Alive {
                        sender: finished.clone(),
                        armed: true,
                    };
                    // The samples of priming packets, dropped.
                    let mut scratch = Vec::new();
                    loop {
                        let job = match queue.lock() {
                            Ok(queue) => queue.recv(),
                            Err(_) => return,
                        };
                        // A closed queue: the request is done.
                        let Ok(job) = job else {
                            break;
                        };
                        // The guard reports the error.
                        let Ok(done) = worker.run(job, None, &mut scratch) else {
                            return;
                        };
                        if finished.send(Message::Done(Box::new(done))).is_err() {
                            break;
                        }
                    }
                    guard.disarm();
                })
            })
            .collect();
        Self {
            jobs: Some(jobs),
            done,
            _threads: handles,
            job: Vec::new(),
            job_cost: 0,
            prime: Vec::new(),
            prime_cost: 0,
            stereo: false,
            handed: 0,
            next_seq: 0,
            next_commit: 0,
            waiting: BTreeMap::new(),
            in_flight: 0,
            worker: worker.clone(),
            history: History::default(),
            spare: Vec::new(),
            spare_bytes: 0,
        }
    }
}

/// A piece of a stream's presentation timeline, in samples per channel
/// (`docs/design/audio-decode.md`, "Edit lists").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Piece {
    /// Silence: an empty edit.
    Silence(u64),
    /// The decoded samples `from..to`, counted from the stream's first
    /// packet.
    Media { from: u64, to: u64 },
}

/// What [`Output::emit`] writes.
#[derive(Clone, Copy)]
enum Samples<'a> {
    /// These, interleaved.
    Decoded(&'a [u8]),
    Silence,
    /// Nothing: they only take time.
    Missing,
}

/// The accounting of a request: what was decoded and written, the
/// trimming, the limits and the warnings.
pub(crate) struct Output {
    pub(crate) format: StreamFormat,
    pub(crate) output: OutputFormat,
    limits: Limits,
    /// What is still to write, in order: by default every decoded sample.
    pub(crate) plan: VecDeque<Piece>,
    /// Samples per channel written before the first presented media sample,
    /// once one is written.
    media_start: Option<u64>,
    /// The spans of silence the empty edits wrote.
    silence: Vec<SilenceSpan>,
    /// Where the next packet starts in the media, in samples per channel from
    /// the first one: those decoded so far, before trimming, and the jumps.
    decoded: u64,
    /// Samples per channel of the output so far, wanted by the sink or not.
    written: u64,
    /// When the next sample is presented: `written` and the jumps.
    at: u64,
    /// Samples per channel the sink got.
    sent: u64,
    gaps: Gaps,
    /// With [`Gaps::Fill`]: packets held back until it is known whether they
    /// stay off their place, and their samples per channel together.
    held: VecDeque<(Packet, Option<Vec<u8>>)>,
    held_frames: u64,
    /// Samples per channel still to leave out for an overlap.
    cut: u64,
    /// Whether the last packet was cut, so that the next can still be late.
    late: bool,
    /// How far behind the last packets are, in samples per channel.
    unsettled: u64,
    /// Samples per channel of the silence written for gaps.
    filled: u64,
    /// Samples per channel left out for overlaps.
    left_out: u64,
    corrected: Corrected,
    /// Whether sound came in a burst at the start, or one that the times later
    /// make up for.
    burst: bool,
    /// Samples per channel of the gaps too long to keep.
    closed: u64,
    /// The samples per channel of the output the sink wants.
    wanted: Range<u64>,
    packets: u64,
    /// Samples per channel of the last packet that decoded.
    last_frames: u64,
    concealed: u64,
    first_error: Option<String>,
    crc_failures: u64,
    trailing: u64,
    pub(crate) warnings: Vec<Warning>,
}

impl Output {
    /// Accounts for one decoded packet, in stream order, and writes its kept
    /// samples (`bytes`, interleaved), or silence for a packet that failed.
    fn commit(
        &mut self,
        result: Result<Decoded, Error>,
        bytes: &[u8],
        duration: Option<u64>,
        trim: Trim,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        self.packets += 1;
        let (frames, bytes) = match result {
            Ok(decoded) => {
                self.crc_failures += u64::from(!decoded.crc_ok);
                self.trailing += u64::from(decoded.trailing);
                self.last_frames = decoded.frames;
                (decoded.frames, Some(bytes))
            }
            // Limits, and streams the decoder refuses as a whole (a frame
            // that changes the format), end the request; anything else is a
            // damaged packet.
            Err(error @ (Error::LimitExceeded(_) | Error::Unsupported(_))) => return Err(error),
            Err(error) => {
                self.concealed += 1;
                if self.concealed > self.limits.max_decode_errors {
                    return Err(Error::LimitExceeded(LimitKind::DecodeErrors));
                }
                self.first_error.get_or_insert_with(|| error.to_string());
                let frames = duration.unwrap_or(self.last_frames).min(MAX_CONCEALED);
                (frames, None)
            }
        };
        let rate = u64::from(self.format.sample_rate.max(1));
        let frames = trim.declared.map_or(frames, |declared| {
            declared.keeps(self.decoded, frames, rate)
        });
        let packet = Packet {
            frames,
            start: trim.start,
            end: trim.end,
            time: trim.time,
            next: trim.next,
        };
        if self.gaps != Gaps::Fill {
            if let (Gaps::Report, Some(time)) = (self.gaps, trim.time) {
                self.follow(time, sink)?;
            }
            return self.play(packet, bytes, sink);
        }
        self.burst |= self.comes_back(&packet);
        if self.held.is_empty() && self.off(&packet, self.decoded).is_none() {
            return self.play(packet, bytes, sink);
        }
        self.held_frames = self.held_frames.saturating_add(frames);
        // `bytes` can be a reused buffer that is longer than the packet.
        let frame = usize::from(self.output.channels).saturating_mul(self.output.format.bytes());
        let length = usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .saturating_mul(frame);
        let bytes = bytes.map(|bytes| bytes.get(..length).unwrap_or(bytes).to_vec());
        self.held.push_back((packet, bytes));
        self.settle(false, sink)
    }

    /// How far from its time `packet` would start at sample `at`, when that
    /// is more than a tick of the container's clock and, unless an overlap is
    /// being cut, than 20 ms.
    fn off(&self, packet: &Packet, at: u64) -> Option<i64> {
        let time = packet.time?;
        let near = match self.late {
            true => 0,
            false => u64::from(self.format.sample_rate) * 20 / 1000,
        };
        let to = time.at.saturating_sub(self.closed);
        let off = i64::try_from(i128::from(to) - i128::from(at)).unwrap_or(i64::MAX);
        (off.unsigned_abs() > near.max(time.tick)).then_some(off)
    }

    /// Whether `packet` is where it would be without the last corrections, one
    /// of them for a burst.
    fn comes_back(&self, packet: &Packet) -> bool {
        let Corrected { from, by, burst } = self.corrected;
        let rate = u64::from(self.format.sample_rate);
        let at = self
            .decoded
            .saturating_add(self.held_frames)
            .saturating_sub(self.cut);
        let old = at.saturating_sub(from) > rate.saturating_mul(CORRECTED_TOGETHER);
        let Some(time) = packet.time.filter(|_| burst && !old) else {
            return false;
        };
        let to = i128::from(time.at.saturating_sub(self.closed));
        let off = to - i128::from(at) + i128::from(by);
        off.unsigned_abs() <= u128::from(by.unsigned_abs() / 4)
    }

    /// Adds a correction of `by` samples to those close before it; `burst` when
    /// it cuts one.
    fn correct(&mut self, by: i64, burst: bool) {
        let last = u64::from(self.format.sample_rate).saturating_mul(CORRECTED_TOGETHER);
        if self.corrected.by == 0 || self.decoded.saturating_sub(self.corrected.from) > last {
            self.corrected = Corrected {
                from: self.decoded,
                ..Corrected::default()
            };
        }
        self.corrected.by = self.corrected.by.saturating_add(by);
        self.corrected.burst |= burst;
    }

    /// With [`Gaps::Fill`]: writes the packets held back whose place is known,
    /// all of them at the end of the stream (`last`). Packets that arrive in
    /// bursts share a time and are off their place until the next burst, so an
    /// offset is corrected only when it lasts for a second of sound.
    fn settle(&mut self, last: bool, sink: &mut dyn Sink) -> Result<(), Error> {
        while let Some((front, _)) = self.held.front() {
            let front = *front;
            if self.cut == 0
                && let Some(off) = self.off(&front, self.decoded)
            {
                // The least that the packets from here on are behind, so that
                // an overlap in the middle of a burst is not cut twice.
                let mut behind = off;
                let mut at = self.decoded;
                let mut returns = false;
                // Whether the times grow by less than half of the sound.
                let mut burst = false;
                for (packet, _) in &self.held {
                    if packet.time.is_some() {
                        let next = self.off(packet, at).unwrap_or(0);
                        returns = next.signum() != off.signum();
                        if returns {
                            break;
                        }
                        behind = behind.max(next);
                        let half = i64::try_from((at - self.decoded) / 2).unwrap_or(i64::MAX);
                        burst = off.saturating_sub(next) > half;
                    }
                    at = at.saturating_add(packet.frames);
                }
                let lasts = self.held_frames >= u64::from(self.format.sample_rate)
                    || self.held.len() >= MAX_HELD;
                if !returns && !lasts && !last {
                    return Ok(());
                }
                burst &= lasts && !returns;
                // Nothing makes up for the first segments of a live stream.
                // Later, times that stand still are also how FFmpeg copies an
                // overlap where two files are joined.
                let start = u64::from(self.format.sample_rate) / 5;
                self.burst |= burst && self.decoded <= start;
                if !returns && off > 0 {
                    self.correct(off, false);
                    self.fill(off.unsigned_abs(), sink)?;
                } else if !returns && !lasts {
                    // Too few packets are left to tell, so they are joined.
                    self.unsettled = off.unsigned_abs();
                } else if !returns {
                    let tick = front.time.map_or(0, |time| time.tick);
                    let near = off.abs_diff(behind) <= tick;
                    let cut = if near { off } else { behind };
                    self.correct(cut, burst);
                    self.cut = cut.unsigned_abs();
                }
            }
            self.late = self.cut > 0;
            let Some((mut packet, bytes)) = self.held.pop_front() else {
                return Ok(());
            };
            self.held_frames = self.held_frames.saturating_sub(packet.frames);
            let cut = self.cut.min(packet.frames);
            self.cut -= cut;
            self.left_out = self.left_out.saturating_add(cut);
            packet.start = packet.start.saturating_add(cut);
            self.play(packet, bytes.as_deref(), sink)?;
        }
        Ok(())
    }

    /// Writes `samples` of silence, or closes a gap that would take the output
    /// past `max_output_samples`.
    fn fill(&mut self, samples: u64, sink: &mut dyn Sink) -> Result<(), Error> {
        if self.fits(samples) {
            self.filled = self.filled.saturating_add(samples);
            self.corrected.from = self.corrected.from.saturating_add(samples);
            self.emit(samples, 0, Samples::Silence, sink)
        } else {
            self.closed = self.closed.saturating_add(samples);
            Ok(())
        }
    }

    /// Whether the output can go on `samples` later.
    fn fits(&self, samples: u64) -> bool {
        self.at
            .saturating_add(samples)
            .saturating_mul(u64::from(self.output.channels))
            <= self.limits.max_output_samples
    }

    /// Writes what `packet` keeps of its samples (`bytes`), or of silence.
    fn play(
        &mut self,
        packet: Packet,
        bytes: Option<&[u8]>,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        let start = packet.start.min(packet.frames);
        let kept = packet
            .frames
            .saturating_sub(start)
            .saturating_sub(packet.end);
        // An edit list ends by the packets' times, so samples that run into
        // the next packet's time do not count towards its end.
        let over = packet.time.map_or(0, |time| {
            let over = match packet.next {
                Some(next) => self
                    .decoded
                    .saturating_add(kept)
                    .saturating_sub(next.saturating_sub(self.closed)),
                None => self
                    .decoded
                    .saturating_sub(time.at.saturating_sub(self.closed)),
            };
            if over > time.tick { over } else { 0 }
        });
        let bytes = bytes.map(|bytes| {
            let frame =
                usize::from(self.output.channels).saturating_mul(self.output.format.bytes());
            let offset = usize::try_from(start)
                .unwrap_or(usize::MAX)
                .saturating_mul(frame);
            bytes.get(offset..).unwrap_or_default()
        });
        self.emit(
            kept,
            over,
            bytes.map_or(Samples::Silence, Samples::Decoded),
            sink,
        )
    }

    /// With [`Gaps::Report`]: goes to the time a packet starts at. A gap that
    /// would take the output past `max_output_samples` is closed.
    fn follow(&mut self, time: Time, sink: &mut dyn Sink) -> Result<(), Error> {
        let mut to = time.at.saturating_sub(self.closed);
        let off = to.abs_diff(self.decoded);
        if off <= time.tick {
            return Ok(());
        }
        if to > self.decoded {
            if self.fits(off) {
                return self.emit(off, 0, Samples::Missing, sink);
            }
            self.closed = self.closed.saturating_add(off);
            return Ok(());
        }
        if let Some(Piece::Media { from, .. }) = self.plan.front() {
            // What is left out at the start is a number of samples, whatever
            // their times, so none is left out again.
            to = to.max(self.decoded.min(*from));
            let back = (self.decoded - to).min(self.at);
            self.jump(-i64::try_from(back).unwrap_or(i64::MAX), sink)?;
        }
        self.decoded = to;
        Ok(())
    }

    /// Moves the time of the next sample.
    fn jump(&mut self, samples: i64, sink: &mut dyn Sink) -> Result<(), Error> {
        let wanted = jump_in(self.at, samples, &self.wanted);
        self.at = self.at.saturating_add_signed(samples);
        if wanted != 0 {
            sink.jump(wanted)?;
        }
        Ok(())
    }

    /// Writes what the timeline keeps of `frames` samples per channel.
    /// Silence of the empty edits it reaches is written before or after. The
    /// last `over` samples run past the packet's time.
    fn emit(
        &mut self,
        frames: u64,
        over: u64,
        samples: Samples<'_>,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        let start = self.decoded;
        let end = start.saturating_add(frames);
        self.decoded = end;
        let mut next = start;
        while let Some(&piece) = self.plan.front() {
            match piece {
                Piece::Silence(samples) => {
                    self.silence(samples, sink)?;
                    self.plan.pop_front();
                }
                Piece::Media { from, to } => {
                    let to = to.saturating_add(over);
                    let (first, last) = (next.max(from), end.min(to));
                    if first < last {
                        next = last;
                        let count = last - first;
                        let bytes = match samples {
                            Samples::Decoded(bytes) => Some(Some(bytes)),
                            Samples::Silence => Some(None),
                            Samples::Missing => None,
                        };
                        if let Some(bytes) = bytes {
                            self.media_start.get_or_insert(self.written);
                            self.write(bytes, first - start, count, sink)?;
                        } else {
                            self.jump(i64::try_from(count).unwrap_or(i64::MAX), sink)?;
                        }
                    }
                    if end < to {
                        break;
                    }
                    self.plan.pop_front();
                }
            }
        }
        Ok(())
    }

    /// Writes `samples` of an empty edit's silence and records the span.
    fn silence(&mut self, samples: u64, sink: &mut dyn Sink) -> Result<(), Error> {
        if samples == 0 {
            return Ok(());
        }
        let at = self.written;
        self.write(None, 0, samples, sink)?;
        self.silence.push(SilenceSpan { at, samples });
        Ok(())
    }

    /// The end of the stream: the silence still planned is written (an
    /// empty edit after the last media edit), media past the decoded
    /// samples is not there to write.
    fn close(&mut self, sink: &mut dyn Sink) -> Result<(), Error> {
        while let Some(piece) = self.plan.pop_front() {
            if let Piece::Silence(samples) = piece {
                self.silence(samples, sink)?;
            }
        }
        Ok(())
    }

    /// Writes what the sink wants of `count` samples per channel from sample
    /// `offset` of `bytes`, or of `count` of silence: all of them checked
    /// against `max_output_samples` before anything is written, and silence
    /// in chunks of at most 4 KiB.
    fn write(
        &mut self,
        bytes: Option<&[u8]>,
        offset: u64,
        count: u64,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        // Past u64 is past any limit, `u64::MAX` included.
        let written = self.written.checked_add(count);
        let total = written.and_then(|w| w.checked_mul(u64::from(self.output.channels)));
        let (Some(written), Some(total)) = (written, total) else {
            return Err(Error::LimitExceeded(LimitKind::OutputSamples));
        };
        if total > self.limits.max_output_samples {
            return Err(Error::LimitExceeded(LimitKind::OutputSamples));
        }
        let (passed, wanted) = part(self.at, count, &self.wanted);
        let offset = offset.saturating_add(passed);
        self.written = written;
        self.at = self.at.saturating_add(count);
        self.sent = self.sent.saturating_add(wanted);
        let count = wanted;
        if count == 0 {
            return Ok(());
        }
        let frame = usize::from(self.output.channels).saturating_mul(self.output.format.bytes());
        let offset = usize::try_from(offset).unwrap_or(usize::MAX);
        let count_usize = usize::try_from(count).unwrap_or(usize::MAX);
        match bytes {
            Some(bytes) => {
                let first = offset.saturating_mul(frame);
                let last = first.saturating_add(count_usize.saturating_mul(frame));
                sink.write(bytes.get(first..last).unwrap_or_default())?;
            }
            None => {
                // Zero bytes are silence in every output format; each write
                // is whole frames, as `Sink` promises (4 KiB is not a
                // multiple of a 3-byte or 24-byte frame).
                let zeros = vec![0u8; (4096 / frame.max(1)).max(1) * frame];
                let frame = u64::try_from(frame).unwrap_or(u64::MAX);
                let mut left = u128::from(count) * u128::from(frame);
                while left > 0 && !zeros.is_empty() {
                    let n = usize::try_from(left).map_or(zeros.len(), |left| left.min(zeros.len()));
                    sink.write(zeros.get(..n).unwrap_or_default())?;
                    left -= u128::try_from(n).unwrap_or(left);
                }
            }
        }
        Ok(())
    }
}

/// The state of one decoding request.
pub(crate) struct Stream<'scope> {
    worker: Worker,
    pool: Option<Pool<'scope>>,
    bytes: Vec<u8>,
    /// MP3: frames cut from packets that are not one frame each.
    reframer: Option<mp3::frames::Reframer>,
    frame: Vec<u8>,
    /// Samples per channel handed to the decoder so far, from the frame
    /// headers; cut frames that start at or after `end` are dropped, as the
    /// container's packets are by their timestamps (`decode_mp4`), so where
    /// decoding stops never depends on the threads.
    position: u64,
    pub(crate) end: Option<u64>,
    /// Whether a packet was cut into frames.
    reframed: bool,
    /// The conversion to another rate or channel count, taken by the
    /// caller to wrap its sink.
    pub(crate) plan: Option<Plan>,
    /// Samples per channel the codec configuration says to drop from the
    /// start (Opus's pre-skip, RFC 7845 4.2), for a container that says
    /// nothing of its own.
    pub(crate) pre_skip: u64,
    pub(crate) out: Output,
}

/// What the container states about a stream, when it does.
#[derive(Clone, Copy, Default)]
pub(crate) struct Declared {
    pub(crate) sample_rate: Option<u32>,
    pub(crate) channels: Option<u32>,
}

impl<'scope> Stream<'scope> {
    /// A request for `codec` with its configuration `config`; the
    /// container's sample rate and channel count, when it states them, are
    /// cross-checked against the configuration's.
    pub(crate) fn new<'env>(
        codec: Codec,
        config: &[u8],
        first: Option<&[u8]>,
        container: Declared,
        options: &Options,
        limits: &Limits,
        scope: &'scope Scope<'scope, 'env>,
    ) -> Result<Self, Error> {
        let mut reframer = None;
        let mut mask = None;
        let mut pre_skip = 0;
        let (decoder, format) = match codec {
            Codec::Flac => {
                let info = StreamInfo::from_config(config)?;
                let format = StreamFormat {
                    codec,
                    sample_rate: info.sample_rate,
                    channels: u16::from(info.channels),
                    bits_per_sample: Some(u32::from(info.bits_per_sample)),
                };
                // Mono and stereo keep their default speakers, as `ffmpeg`
                // mixes one channel to two whatever its speaker.
                mask = crate::flac::channel_mask(config).filter(|mask| {
                    info.channels > 2 && mask.count_ones() == u32::from(info.channels)
                });
                (Decoder::Flac(FlacDecoder::new(info, limits)?), format)
            }
            Codec::Mp3 => {
                // MP3 has no configuration: the first frame gives the
                // format. Layers I and II share the codec IDs of some
                // containers and are refused by name.
                // A packet that does not start with a frame (samples of any
                // size, "Reframing" below): its first header.
                let header = match first.map(|data| {
                    mp3::Header::parse(data).or_else(|error| match error {
                        Error::Unsupported(_) => Err(error),
                        _ => (0..data.len())
                            .find_map(|at| {
                                data.get(at..)
                                    .and_then(|rest| mp3::Header::parse(rest).ok())
                            })
                            .ok_or(error),
                    })
                }) {
                    Some(Ok(header)) => header,
                    Some(Err(Error::Unsupported(_))) => {
                        // The layer bits of the header (ISO/IEC 11172-3
                        // 2.4.2.3): `11` is Layer I.
                        let layer_one = first
                            .and_then(|d| d.get(1))
                            .is_some_and(|b| (b >> 1) & 3 == 3);
                        let name = if layer_one { "mp1" } else { "mp2" };
                        return Err(Error::CodecNotDecoded(name.to_owned()));
                    }
                    Some(Err(error)) => return Err(error),
                    None => return Err(Error::Unsupported("an MP3 stream without frames")),
                };
                // The first frame is the stream's configuration: its
                // channel count holds for the stream (the mode may change
                // from frame to frame), and a container that states
                // another gets the mismatch warning below.
                let channels = header.channels() as u16;
                let format = StreamFormat {
                    codec,
                    sample_rate: header.sample_rate,
                    channels,
                    bits_per_sample: None,
                };
                let mut decoder = Mp3Decoder::new(Some(channels), limits)?;
                decoder.expect_sample_rate(header.sample_rate);
                reframer = Some(mp3::frames::Reframer::new(&header));
                (Decoder::Mp3(Box::new(decoder)), format)
            }
            Codec::Opus => {
                let head = Head::from_config(config)?;
                if u32::from(head.channels()) > limits.max_channels {
                    return Err(Error::LimitExceeded(LimitKind::Channels));
                }
                // Every Opus stream decodes to 48 kHz, the rate of its
                // timestamps (RFC 7845 4); the header's input rate is the
                // encoder's input's, informative only.
                let format = StreamFormat {
                    codec,
                    sample_rate: 48_000,
                    channels: u16::from(head.channels()),
                    bits_per_sample: None,
                };
                let layout = head.layout();
                mask = Some(layout.mask);
                pre_skip = u64::from(head.pre_skip());
                let opus = Opus {
                    decoder: MultistreamDecoder::new(&head)?,
                    in_order: (0..usize::from(head.channels()))
                        .all(|c| layout.opus_channel(c) == c),
                    layout,
                    planes: Vec::new(),
                };
                (Decoder::Opus(Box::new(opus)), format)
            }
            #[cfg(feature = "aac")]
            Codec::Aac => {
                // No configuration: the container's rate and channels
                // (Matroska's legacy codec IDs).
                let source = if config.is_empty() {
                    aac::Source::Declared {
                        sample_rate: container.sample_rate,
                        channels: container.channels,
                    }
                } else {
                    aac::Source::Config(config)
                };
                let decoder = AacDecoder::new(source, first, limits, options.strict)?;
                let format = StreamFormat {
                    codec,
                    sample_rate: decoder.config().sample_rate(),
                    channels: u16::try_from(decoder.config().channels())
                        .map_err(|_| Error::LimitExceeded(LimitKind::Channels))?,
                    bits_per_sample: None,
                };
                // AAC's channels are in WAV's order for its configuration,
                // whose mask may differ from the default for the count.
                mask = Some(decoder.config().channel_mask());
                (Decoder::Aac(Box::new(decoder)), format)
            }
        };
        let mut warnings = Vec::new();
        // The container's values are cross-checked; the codec
        // configuration wins.
        if let Some(rate) = container
            .sample_rate
            .filter(|&r| r != 0 && r != format.sample_rate)
        {
            // An MP4 sample entry holds rates of 2^16 Hz and above as 0 or
            // truncated; only a rate that fits is compared.
            if format.sample_rate < 65_536 {
                warnings.push(Warning::ContainerMismatch {
                    field: "sample_rate",
                    container: u64::from(rate),
                    codec: u64::from(format.sample_rate),
                });
            }
        }
        if let Some(channels) = container
            .channels
            .filter(|&c| c != u32::from(format.channels))
        {
            warnings.push(Warning::ContainerMismatch {
                field: "channels",
                container: u64::from(channels),
                codec: u64::from(format.channels),
            });
        }
        let output = OutputFormat {
            sample_rate: format.sample_rate,
            channels: format.channels,
            channel_mask: mask.unwrap_or_else(|| default_mask(format.channels)),
            format: options.format,
        };
        // Another rate or channel count: the stream is written in floating
        // point to the conversion, which rounds once to the asked format.
        let plan = Plan::new(
            &output,
            options.sample_rate,
            options.channels,
            options.format,
            options.unscaled_mix,
            limits,
        )?;
        let output = OutputFormat {
            format: if plan.is_some() {
                SampleFormat::F32
            } else {
                options.format
            },
            ..output
        };
        let threads = match (&decoder, options.threads) {
            (Decoder::Opus(_), _) => 1,
            (_, 0) => std::thread::available_parallelism().map_or(1, usize::from),
            (_, n) => n,
        }
        .clamp(1, MAX_THREADS);
        let worker = Worker {
            decoder,
            pcm: Pcm::new(),
            format: output.format,
        };
        let pool = (threads > 1).then(|| Pool::start(scope, threads, &worker));
        Ok(Self {
            worker,
            pool,
            bytes: Vec::new(),
            reframer,
            frame: Vec::new(),
            position: 0,
            end: None,
            reframed: false,
            plan,
            pre_skip,
            out: Output {
                format,
                output,
                limits: *limits,
                plan: VecDeque::from([Piece::Media {
                    from: 0,
                    to: u64::MAX,
                }]),
                media_start: None,
                silence: Vec::new(),
                decoded: 0,
                written: 0,
                at: 0,
                sent: 0,
                gaps: options.gaps,
                held: VecDeque::new(),
                held_frames: 0,
                cut: 0,
                late: false,
                unsettled: 0,
                filled: 0,
                left_out: 0,
                corrected: Corrected::default(),
                burst: false,
                closed: 0,
                wanted: 0..u64::MAX,
                packets: 0,
                last_frames: 0,
                concealed: 0,
                first_error: None,
                crc_failures: 0,
                trailing: 0,
                warnings,
            },
        })
    }

    /// Whether packets are cut into frames, whose times are their own.
    pub(crate) fn reframed(&self) -> bool {
        self.reframed
    }

    pub(crate) fn sink_started(&mut self, sink: &mut dyn Sink) -> Result<(), Error> {
        sink.start(&self.out.output)?;
        self.out.wanted = sink.wanted();
        Ok(())
    }

    /// The media sample the output's `sample` is, counted from the first
    /// packet, when the output is one span of the media.
    fn media_sample(&self, sample: u64) -> Option<u64> {
        match (self.out.plan.as_slices(), self.reframer.is_none()) {
            (([Piece::Media { from, .. }], []), true) => Some(from.saturating_add(sample)),
            _ => None,
        }
    }

    /// The packets before the one that holds the first sample the sink
    /// wants, when they need not be decoded: AAC's, which all decode to as
    /// many samples, and only on the caller's thread, whose decoder
    /// [`Stream::skip`] sets. A sink that wants the start gets every
    /// packet decoded, so that damage before an edit's start is reported.
    /// Also the samples per channel of each: one whose stated duration is
    /// another length must be decoded, since damage gives it that length.
    pub(crate) fn skippable(&self) -> Option<(u64, u64)> {
        if self.out.wanted.start == 0 {
            return None;
        }
        let frame = self
            .worker
            .packet_frames()
            .filter(|_| self.pool.is_none())?;
        let count = self.media_sample(self.out.wanted.start)?;
        Some((count.checked_div(frame)?, frame))
    }

    /// Accounts for `count` packets of [`Stream::skippable`] left out, the
    /// last of them `last`, which the next packet takes its overlap from.
    pub(crate) fn skip(
        &mut self,
        count: u64,
        last: Option<&[u8]>,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        if let Some(last) = last {
            self.worker.reset(count.saturating_sub(1));
            let _ = self.worker.decode(last, &mut Vec::new(), 0);
            self.worker.pass_over();
        }
        let frame = self.worker.packet_frames().unwrap_or(0);
        self.out.packets += count;
        self.out
            .emit(count.saturating_mul(frame), 0, Samples::Silence, sink)
    }

    /// Whether the last packet was left out because it needs a packet passed
    /// over: [`Stream::restore`] first, then the packet again.
    pub(crate) fn lacks_history(&self) -> bool {
        self.pool.is_none() && self.worker.lacks_history()
    }

    /// Sets the decoder as the packets before the next one leave it, which
    /// `read` gives from the first on, until it gives none.
    pub(crate) fn restore(
        &mut self,
        mut read: impl FnMut(&mut Vec<u8>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let (mut data, mut out) = (Vec::new(), Vec::new());
        self.worker.reset(0);
        for _ in 0..self.out.packets {
            if !read(&mut data)? {
                break;
            }
            let _ = self.worker.decode(&data, &mut out, 0);
        }
        Ok(())
    }

    /// Whether everything the sink wants has been written, when what is
    /// left of the stream is more of the same span.
    pub(crate) fn done(&self) -> bool {
        self.pool.is_none()
            && self
                .media_sample(self.out.wanted.end)
                .is_some_and(|end| end != u64::MAX && self.out.decoded >= end)
    }

    /// The demuxer failed after the stream started: before any packet it is
    /// the request's error; after one, the stream ends there with a
    /// `DemuxStopped` warning, keeping what was decoded (a truncated or
    /// damaged end of file). An I/O error and a limit always fail.
    pub(crate) fn demux_error(&mut self, error: Error) -> Result<(), Error> {
        // `Stream::skip` leaves packets out only without a pool.
        let packets = self
            .pool
            .as_ref()
            .map_or(self.out.packets, |pool| pool.handed);
        // A limit is the request's error wherever it is reached, as is I/O.
        if packets == 0 || crate::decode::is_io(&error) || matches!(error, Error::LimitExceeded(_))
        {
            return Err(error);
        }
        self.out.warnings.push(Warning::DemuxStopped {
            after_packets: packets,
            error: error.to_string(),
        });
        Ok(())
    }

    /// Takes one packet. `duration` is its length in samples per channel
    /// when the container states it, used to conceal a packet that fails;
    /// `trim` selects samples to drop from its beginning and end. With one
    /// thread the packet is decoded at once; with more, it goes to the pool, and is
    /// written in order once decoded.
    pub(crate) fn packet(
        &mut self,
        data: &[u8],
        duration: Option<u64>,
        trim: Trim,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        let Some(mut reframer) = self.reframer.take() else {
            return self.decode_packet(data, duration, trim, sink);
        };
        let passes = reframer.passes(data);
        if (trim.start != 0 || trim.end != 0) && !passes {
            return Err(Error::Unsupported("audio padding on reframed packets"));
        }
        let result = if passes {
            // Frames cut before it leave the packet's time unknown.
            let trim = Trim {
                time: trim.time.filter(|_| !self.reframed),
                ..trim
            };
            // After frames were cut, `decode_mp4` no longer stops by
            // timestamps: a whole packet past `end` is dropped here.
            if self.reframed && self.end.is_some_and(|end| self.position >= end) {
                Ok(())
            } else {
                self.position = self
                    .position
                    .saturating_add(self.worker.frames_hint(data).unwrap_or(0));
                self.decode_packet(data, duration, trim, sink)
            }
        } else {
            // The frames cut from the bytes: their lengths and times come
            // from their headers, not from the container.
            self.reframed = true;
            reframer.push(data);
            let rate = u64::from(self.out.format.sample_rate);
            // A sample whose time is not where its frames are states no end
            // for them.
            if let Some(declared) = trim
                .declared
                .filter(|declared| declared.starts_at(self.position, rate))
            {
                return self.last_frames(reframer, declared, sink);
            }
            let mut frame = core::mem::take(&mut self.frame);
            let mut result = Ok(());
            while result.is_ok() && reframer.next(&mut frame) {
                if self.end.is_some_and(|end| self.position >= end) {
                    continue;
                }
                self.position = self
                    .position
                    .saturating_add(self.worker.frames_hint(&frame).unwrap_or(0));
                result = self.decode_packet(&frame, None, Trim::default(), sink);
            }
            self.frame = frame;
            result
        };
        self.reframer = Some(reframer);
        result
    }

    /// Decodes the frames of a stream's last packet, which `reframer` holds,
    /// and ends the last one where the packet's duration `declared` does. All
    /// of them stay whole when it leaves out a whole frame, which it then does
    /// not describe, or when one is damaged.
    fn last_frames(
        &mut self,
        mut reframer: mp3::frames::Reframer,
        declared: Duration,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        let mut frames = Vec::new();
        let mut frame = Vec::new();
        while reframer.next(&mut frame) || reframer.rest(&mut frame) {
            frames.push(core::mem::take(&mut frame));
        }
        let samples: Option<u64> = frames.iter().map(|f| self.worker.frames_hint(f)).sum();
        let rate = u64::from(self.out.format.sample_rate);
        let cut = samples.map_or(0, |samples| {
            samples.saturating_sub(declared.keeps(self.position, samples, rate))
        });
        let mut frames = frames.iter().peekable();
        while let Some(frame) = frames.next() {
            if self.end.is_some_and(|end| self.position >= end) {
                break;
            }
            let count = self.worker.frames_hint(frame).unwrap_or(0);
            self.position = self.position.saturating_add(count);
            let mut trim = Trim::default();
            if frames.peek().is_none() && cut < count {
                trim.end = cut;
            }
            self.decode_packet(frame, None, trim, sink)?;
        }
        Ok(())
    }

    fn decode_packet(
        &mut self,
        data: &[u8],
        duration: Option<u64>,
        trim: Trim,
        sink: &mut dyn Sink,
    ) -> Result<(), Error> {
        let Some(pool) = self.pool.as_mut() else {
            // The buffer keeps its length from packet to packet: `commit`
            // takes the packet's samples from its start by their count.
            let mut bytes = core::mem::take(&mut self.bytes);
            let result = self.worker.decode(data, &mut bytes, 0);
            let written = if self.worker.lacks_history() {
                Ok(())
            } else {
                self.out.commit(result, &bytes, duration, trim, sink)
            };
            self.bytes = bytes;
            return written;
        };
        let frames = self
            .worker
            .frames_hint(data)
            .or(duration)
            .unwrap_or(self.out.last_frames);
        let samples = frames.saturating_mul(u64::from(self.out.format.channels));
        let packet_cost = cost(data.len(), samples);
        if !pool.stereo && matches!(self.worker.decoder, Decoder::Mp3(_)) {
            pool.stereo = mp3::Header::parse(data).is_ok_and(|h| h.channels() == 2);
        }
        let mut buffer = pool.spare.pop().unwrap_or_default();
        pool.spare_bytes = pool.spare_bytes.saturating_sub(buffer.capacity());
        buffer.clear();
        buffer.extend_from_slice(data);
        pool.job.push(Pending {
            data: buffer,
            duration,
            trim,
        });
        pool.handed += 1;
        pool.job_cost = pool.job_cost.saturating_add(packet_cost);
        if pool.job_cost >= JOB_BYTES || pool.job.len() >= JOB_PACKETS {
            submit(pool, &self.worker, &mut self.out, sink)?;
        }
        Ok(())
    }

    /// Writes what the pool still holds, then the summary.
    pub(crate) fn finish(
        mut self,
        stream_index: usize,
        sink: &mut dyn Sink,
    ) -> Result<Summary, Error> {
        // A last frame cut short in the reframer's buffer.
        if let Some(mut reframer) = self.reframer.take() {
            let mut frame = core::mem::take(&mut self.frame);
            if reframer.rest(&mut frame) && !self.end.is_some_and(|end| self.position >= end) {
                self.decode_packet(&frame, None, Trim::default(), sink)?;
            }
        }
        if let Some(mut pool) = self.pool.take() {
            if !pool.job.is_empty() {
                submit(&mut pool, &self.worker, &mut self.out, sink)?;
            }
            // No more jobs: the threads end once the queue is empty.
            pool.jobs = None;
            while pool.next_commit < pool.next_seq {
                receive(&mut pool, true)?;
                commit_ready(&mut pool, &mut self.out, sink)?;
            }
        }
        let mut out = self.out;
        out.settle(true, sink)?;
        out.close(sink)?;
        let silence = out.silence.iter().map(|span| span.samples);
        let silence = out.filled.saturating_add(silence.sum());
        let late = out.left_out.saturating_add(out.unsettled);
        let on_time = out
            .written
            .saturating_sub(silence)
            .saturating_sub(out.unsettled);
        if out.concealed > 0 {
            out.warnings.push(Warning::Concealed {
                packets: out.concealed,
                first: out.first_error.take().unwrap_or_default(),
            });
        }
        if out.crc_failures > 0 {
            out.warnings.push(Warning::FrameCrc {
                frames: out.crc_failures,
            });
        }
        if out.trailing > 0 {
            out.warnings.push(Warning::TrailingBytes {
                packets: out.trailing,
            });
        }
        Ok(Summary {
            stream_index,
            stream: out.format,
            output: out.output,
            packets: out.packets,
            samples: out.sent,
            uneven_times: out.burst || late > on_time,
            timeline: Timeline {
                start: out.media_start.unwrap_or(out.written),
                silence: out.silence,
            },
            warnings: out.warnings,
        })
    }
}

/// Hands the current job to the threads, writes what is ready, and waits
/// while the pool holds more than [`IN_FLIGHT_BYTES`].
fn submit(
    pool: &mut Pool<'_>,
    worker: &Worker,
    out: &mut Output,
    sink: &mut dyn Sink,
) -> Result<(), Error> {
    let prime = core::mem::take(&mut pool.prime);
    let packets = core::mem::take(&mut pool.job);
    // The next job's priming: copies of the last packets so far, this
    // job's priming included when the job is short.
    let tail: Vec<&[u8]> = prime
        .iter()
        .chain(packets.iter())
        .map(|p| p.data.as_slice())
        .collect();
    let count = worker.priming(&tail, pool.stereo);
    let mut prime_cost = 0u64;
    for pending in prime.iter().chain(packets.iter()).skip(tail.len() - count) {
        let mut buffer = pool.spare.pop().unwrap_or_default();
        pool.spare_bytes = pool.spare_bytes.saturating_sub(buffer.capacity());
        buffer.clear();
        buffer.extend_from_slice(&pending.data);
        prime_cost = prime_cost.saturating_add(cost(buffer.len(), 0));
        pool.prime.push(Pending {
            data: buffer,
            duration: pending.duration,
            trim: pending.trim,
        });
    }
    let position = pool
        .handed
        .saturating_sub((prime.len() + packets.len()) as u64);
    let job = Job {
        seq: pool.next_seq,
        position,
        // The priming packets are held until the job is written.
        cost: pool.job_cost.saturating_add(pool.prime_cost),
        prime,
        packets,
    };
    pool.prime_cost = prime_cost;
    pool.job_cost = 0;
    pool.next_seq += 1;
    pool.in_flight = pool.in_flight.saturating_add(job.cost);
    let sent = pool
        .jobs
        .as_ref()
        .is_some_and(|jobs| jobs.send(job).is_ok());
    if !sent {
        return Err(Error::Invalid("the decoding threads stopped"));
    }
    while receive(pool, false)? {}
    commit_ready(pool, out, sink)?;
    while pool.in_flight > IN_FLIGHT_BYTES {
        receive(pool, true)?;
        commit_ready(pool, out, sink)?;
    }
    Ok(())
}

/// Takes one decoded job, waiting for it when `wait`; whether one came.
fn receive(pool: &mut Pool<'_>, wait: bool) -> Result<bool, Error> {
    let done = if wait {
        pool.done
            .recv()
            .map_err(|_| Error::Invalid("the decoding threads stopped"))?
    } else {
        match pool.done.try_recv() {
            Ok(done) => done,
            Err(mpsc::TryRecvError::Empty) => return Ok(false),
            Err(mpsc::TryRecvError::Disconnected) => {
                return Err(Error::Invalid("the decoding threads stopped"));
            }
        }
    };
    match done {
        Message::Done(done) => {
            pool.waiting.insert(done.job.seq, *done);
            Ok(true)
        }
        Message::Stopped => Err(Error::Invalid("a decoding thread stopped")),
    }
}

/// Writes the decoded jobs that are next in stream order.
fn commit_ready(pool: &mut Pool<'_>, out: &mut Output, sink: &mut dyn Sink) -> Result<(), Error> {
    while let Some(mut done) = pool.waiting.remove(&pool.next_commit) {
        pool.next_commit += 1;
        pool.in_flight = pool.in_flight.saturating_sub(done.job.cost);
        if done.results.len() < done.job.packets.len() {
            let before = Some(&pool.history);
            done = pool.worker.run(done.job, before, &mut done.bytes)?;
        } else {
            done.after.take_over(&pool.history)?;
        }
        pool.history = done.after;
        let mut start = 0;
        for ((result, end), pending) in done.results.into_iter().zip(done.job.packets) {
            let bytes = done.bytes.get(start..end).unwrap_or_default();
            start = end;
            out.commit(result, bytes, pending.duration, pending.trim, sink)?;
            spare(pool, pending.data);
        }
        for pending in done.job.prime {
            spare(pool, pending.data);
        }
    }
    Ok(())
}

/// Keeps a written packet's buffer for reuse, within the bounds.
fn spare(pool: &mut Pool<'_>, buffer: Vec<u8>) {
    let capacity = buffer.capacity();
    if capacity <= SPARE_BUFFER_BYTES && pool.spare_bytes + capacity <= SPARE_TOTAL_BYTES {
        pool.spare_bytes += capacity;
        pool.spare.push(buffer);
    }
}
