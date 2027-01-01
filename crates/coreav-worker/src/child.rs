//! The worker process: reads the parent's messages, hosts one decoder
//! backend, and writes its frames into shared memory slots (or inline),
//! one descriptor per frame (`docs/design/decode.md`, "The sandboxed
//! worker").

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant;

#[cfg(target_os = "linux")]
use coreav_decode::{BufferLease, SharedFrame};
use coreav_decode::{
    Decoder, DecoderInfo, Error, ErrorKind, Packet, PictureAllocator, SharedDecodeErrors,
};
use coreav_frame::{ColorInfo, Picture, PixelFormat};

#[cfg(target_os = "linux")]
use crate::protocol::Transfer;
use crate::protocol::{
    FrameDescriptor, INLINE, Incoming, Open, ParentMessage, PlaneDescriptor, ProtocolError,
    WorkerBackend, WorkerMessage, format_code, read_message,
};
use crate::sandbox;

/// Largest `Open` message.
const MAX_OPEN: usize = 2 << 20;

/// How long the worker waits for a message before it hands on the frames
/// its backend has ready (`docs/design/decode.md`, "Threads and
/// backpressure").
const IDLE_DRAIN: Duration = Duration::from_millis(2);

/// Runs the worker on standard input and output until the parent closes
/// the session. Call it from a program's `main` when the parent started it
/// as a worker (the `coreav` binary does with a hidden argument; the
/// `coreav-worker` binary always does). `allow` says whether this program
/// hosts a backend: an `Open` of one it refuses gets an error with its
/// message, before the worker does anything else.
pub fn worker_main(allow: impl Fn(WorkerBackend) -> Result<(), String>) -> ExitCode {
    let mut out = io::BufWriter::new(io::stdout());
    match run(&mut out, &allow) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let told = WorkerMessage::Error(e.kind, e.message).write(&mut out);
            // The parent is gone, which this thread can see before the one
            // that reads the input does.
            if told.is_err() {
                crate::exec::end_own_group();
            }
            ExitCode::from(1)
        }
    }
}

enum Command {
    Packet {
        pts: Option<i64>,
        dts: Option<i64>,
        keyframe: bool,
        discard: bool,
        data: Vec<u8>,
    },
    Eof,
    Close,
    /// The packets waiting to be decoded passed the limit.
    Overflow,
    /// A message from the parent did not fit the memory limit.
    OutOfMemory,
}

fn run(
    out: &mut impl Write,
    allow: &impl Fn(WorkerBackend) -> Result<(), String>,
) -> Result<(), Error> {
    let mut stdin = io::stdin();
    let mut open = match read_message(&mut stdin, |_| MAX_OPEN) {
        Ok(Incoming::Message(kind, payload)) => match ParentMessage::decode(kind, &payload) {
            Ok(ParentMessage::Open(open)) => open,
            _ => return Err(Error::new(ErrorKind::Backend, "expected Open")),
        },
        _ => return Err(Error::new(ErrorKind::Backend, "expected Open")),
    };
    allow(open.backend).map_err(|message| Error::new(ErrorKind::Unsupported, message))?;
    sandbox::apply(&open.sandbox)
        .map_err(|e| Error::new(ErrorKind::Backend, format!("cannot limit the worker: {e}")))?;
    // The backend fits itself to the address-space limit in force, which an
    // inherited lower limit can make smaller than the budget asked for.
    if let Some(space) = sandbox::address_space() {
        open.limits.max_memory_bytes = open.limits.max_memory_bytes.min(space);
    }
    let mut output = Output::new(&open)?;
    let (mut decoder, end_backend) = make_decoder(&open, output.allocator())?;
    WorkerMessage::Ready(decoder.info().decoder.clone())
        .write(out)
        .map_err(io_error)?;
    let waiting = Arc::new(AtomicU64::new(0));
    let out_of_memory = Arc::new(AtomicBool::new(false));
    let gone = Arc::new(AtomicBool::new(false));
    let parent_gone = {
        let gone = Arc::clone(&gone);
        move || {
            crate::exec::end_own_group();
            gone.store(true, Ordering::SeqCst);
            end_backend();
            // A process that the backend started can still hold its pipes open,
            // and the worker's main thread would wait for them.
            std::process::exit(0)
        }
    };
    let (commands, acks) = spawn_reader(
        stdin,
        &open.limits,
        Arc::clone(&waiting),
        Arc::clone(&out_of_memory),
        parent_gone,
    )?;
    output.acks = Some(acks);
    output.reader_out_of_memory = out_of_memory;
    match serve(&mut decoder, &mut output, &commands, &waiting, out) {
        // The backend was ended, and nobody is left to read why.
        Err(_) if gone.load(Ordering::SeqCst) => Ok(()),
        result => result,
    }
}

/// Decodes what the parent sends until it closes the session.
fn serve(
    decoder: &mut Hosted,
    output: &mut Output,
    commands: &Receiver<Command>,
    waiting: &AtomicU64,
    out: &mut impl Write,
) -> Result<(), Error> {
    let mut ended = false;
    loop {
        // A backend that decodes on threads of its own (FFmpeg) has frames
        // ready while no packet comes: a parent that waits for frames
        // before it sends more (the transcode's pacing) gets them. After
        // the end of input every frame has gone, so the worker just waits.
        let received = if ended {
            commands.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            commands.recv_timeout(IDLE_DRAIN)
        };
        let command = match received {
            Ok(command) => command,
            Err(RecvTimeoutError::Timeout) => {
                decoder.drain(output, out)?;
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Command::Packet {
                pts,
                dts,
                keyframe,
                discard,
                data,
            } => {
                let packet = Packet {
                    data: &data,
                    pts,
                    dts,
                    keyframe,
                    discard,
                };
                decoder.send_packet(&packet, output, out)?;
                waiting.fetch_sub(
                    u64::try_from(data.len()).unwrap_or(u64::MAX),
                    Ordering::Relaxed,
                );
                decoder.drain(output, out)?;
            }
            Command::Eof => {
                decoder.send_eof()?;
                decoder.drain(output, out)?;
                WorkerMessage::Done.write(out).map_err(io_error)?;
                ended = true;
            }
            Command::Close => break,
            Command::Overflow => {
                return Err(Error::new(
                    ErrorKind::Limit,
                    "packets waiting to be decoded exceed the limit",
                ));
            }
            Command::OutOfMemory => {
                return Err(Error::new(
                    ErrorKind::Limit,
                    "a packet does not fit the memory limit",
                ));
            }
        }
    }
    Ok(())
}

fn io_error(e: io::Error) -> Error {
    Error::new(ErrorKind::Io, format!("writing to the parent: {e}"))
}

/// Reads the parent's messages on a thread of its own, so that waiting for
/// a free slot never stops the worker from seeing acknowledgements. The
/// packets it has read and the decoder has not yet taken (`waiting`, in
/// bytes) stay within `Limits::max_pending_bytes`: past it, the reader
/// queues `Overflow`, which fails the worker with `Limit`, and drops every
/// later packet while it keeps passing acknowledgements on, so that the
/// worker reaches the `Overflow`. An input that ends without a `Close`
/// means that the parent is gone: `parent_gone` then ends the worker and its
/// backend, whatever they are waiting for.
fn spawn_reader(
    mut stdin: io::Stdin,
    limits: &coreav_decode::Limits,
    waiting: Arc<AtomicU64>,
    out_of_memory: Arc<AtomicBool>,
    parent_gone: impl FnOnce() + Send + 'static,
) -> Result<(Receiver<Command>, Receiver<u32>), Error> {
    let (command_tx, command_rx) = mpsc::channel();
    let (ack_tx, ack_rx) = mpsc::channel();
    let max = usize::try_from(limits.max_packet_bytes)
        .unwrap_or(usize::MAX)
        .saturating_add(64);
    let max_waiting = limits.max_pending_bytes;
    let read = move || {
        let mut overflowed = false;
        loop {
            let (kind, payload) = match read_message(&mut stdin, |_| max) {
                Ok(Incoming::Message(kind, payload)) => (kind, payload),
                Err(ProtocolError(what)) if what.contains("out of memory") => {
                    // Flagged before the acknowledgement channel closes,
                    // so a wait for a slot ends with this, not with "parent
                    // gone".
                    out_of_memory.store(true, Ordering::SeqCst);
                    let _ = command_tx.send(Command::OutOfMemory);
                    return;
                }
                _ => break,
            };
            let message = ParentMessage::decode(kind, &payload);
            let command = match message {
                Ok(ParentMessage::Ack(slot)) => {
                    let _ = ack_tx.send(slot);
                    continue;
                }
                Ok(ParentMessage::Packet {
                    pts,
                    dts,
                    keyframe,
                    discard,
                    data,
                }) => {
                    if overflowed {
                        continue;
                    }
                    let bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
                    let total = waiting
                        .fetch_add(bytes, Ordering::Relaxed)
                        .saturating_add(bytes);
                    if total > max_waiting {
                        overflowed = true;
                        Command::Overflow
                    } else {
                        Command::Packet {
                            pts,
                            dts,
                            keyframe,
                            discard,
                            data,
                        }
                    }
                }
                Ok(ParentMessage::Eof) if overflowed => continue,
                Ok(ParentMessage::Eof) => Command::Eof,
                Ok(ParentMessage::Close) => {
                    let _ = command_tx.send(Command::Close);
                    return;
                }
                _ => break,
            };
            if command_tx.send(command).is_err() {
                return;
            }
        }
        parent_gone();
    };
    std::thread::Builder::new()
        .name("coreav-worker-input".into())
        .spawn(read)
        .map_err(|e| Error::new(ErrorKind::Backend, format!("cannot start a thread: {e}")))?;
    Ok((command_rx, ack_rx))
}

/// The backend the worker hosts. dav1d and libvpx lend displayed pictures
/// already in shared slots when their allocator supports them.
enum Hosted {
    #[cfg(feature = "dav1d")]
    Dav1d(Box<coreav_backend_dav1d::Dav1dDecoder>),
    #[cfg(feature = "libvpx")]
    Libvpx(Box<coreav_backend_libvpx::LibvpxDecoder>),
    /// A decoder and the errors it reports while it goes on.
    Frames(Box<dyn Decoder>, SharedDecodeErrors),
}

impl Hosted {
    fn info(&self) -> &DecoderInfo {
        match self {
            #[cfg(feature = "dav1d")]
            Self::Dav1d(decoder) => decoder.info(),
            #[cfg(feature = "libvpx")]
            Self::Libvpx(decoder) => decoder.info(),
            Self::Frames(decoder, _) => decoder.info(),
        }
    }

    #[cfg_attr(not(feature = "libvpx"), allow(unused_variables))]
    fn send_packet(
        &mut self,
        packet: &Packet<'_>,
        output: &mut Output,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        match self {
            #[cfg(feature = "dav1d")]
            Self::Dav1d(decoder) => decoder.send_packet(packet),
            #[cfg(feature = "libvpx")]
            Self::Libvpx(decoder) => decoder.send_packet_lending(packet, &mut |frame| {
                output.emit(frame, Some(frame.pts), frame.color, out)
            }),
            Self::Frames(decoder, _) => decoder.send_packet(packet),
        }
    }

    fn send_eof(&mut self) -> Result<(), Error> {
        match self {
            #[cfg(feature = "dav1d")]
            Self::Dav1d(decoder) => decoder.send_eof(),
            #[cfg(feature = "libvpx")]
            Self::Libvpx(decoder) => decoder.send_eof(),
            Self::Frames(decoder, _) => decoder.send_eof(),
        }
    }

    /// Sends on the frames the backend has ready and the errors it reported.
    fn drain(&mut self, output: &mut Output, out: &mut impl Write) -> Result<(), Error> {
        #[cfg(feature = "dav1d")]
        if let Self::Dav1d(decoder) = self {
            while decoder.receive_frame_lending(&mut |frame| {
                output.emit(frame, frame.pts, frame.color, out)
            })? {}
            return Ok(());
        }
        let (decoder, errors): (&mut dyn Decoder, Option<&SharedDecodeErrors>) = match self {
            #[cfg(feature = "dav1d")]
            Self::Dav1d(decoder) => (decoder.as_mut(), None),
            #[cfg(feature = "libvpx")]
            Self::Libvpx(decoder) => (decoder.as_mut(), None),
            Self::Frames(decoder, errors) => (decoder.as_mut(), Some(errors)),
        };
        // The errors before a frame go before it: the parent may want no
        // frame after it.
        while let Some(frame) = decoder.receive_frame()? {
            send_errors(errors, out)?;
            let picture = frame.to_cpu()?;
            output.emit(picture.as_ref(), frame.pts, frame.color, out)?;
        }
        send_errors(errors, out)
    }
}

/// Sends on the errors the decoder reported since the last call.
fn send_errors(errors: Option<&SharedDecodeErrors>, out: &mut impl Write) -> Result<(), Error> {
    let errors = errors
        .and_then(|errors| errors.lock().ok())
        .map(|mut errors| std::mem::take(&mut *errors))
        .unwrap_or_default();
    if errors.is_empty() {
        return Ok(());
    }
    WorkerMessage::DecodeErrors(errors)
        .write(out)
        .map_err(io_error)
}

/// A frame the worker sends, which it writes with its planes packed.
trait Outgoing {
    fn size(&self) -> (u32, u32);
    fn format(&self) -> PixelFormat;
    /// Writes the planes in order with their rows packed into `target`,
    /// exactly as long.
    fn write_packed(&self, target: &mut [u8]) -> Result<(), Error>;
    #[cfg(target_os = "linux")]
    fn shared(&self) -> Option<(SharedFrame, BufferLease)> {
        None
    }
}

impl Outgoing for Picture {
    fn size(&self) -> (u32, u32) {
        (self.width(), self.height())
    }

    fn format(&self) -> PixelFormat {
        Picture::format(self)
    }

    fn write_packed(&self, target: &mut [u8]) -> Result<(), Error> {
        let short = || Error::new(ErrorKind::Backend, "frame buffer of the wrong size");
        let mut rest = target;
        for plane in 0..self.planes().len() {
            for row in self.rows(plane) {
                let (dst, after) = rest.split_at_mut_checked(row.len()).ok_or_else(short)?;
                dst.copy_from_slice(row);
                rest = after;
            }
        }
        if rest.is_empty() {
            Ok(())
        } else {
            Err(short())
        }
    }
}

#[cfg(feature = "libvpx")]
impl Outgoing for coreav_backend_libvpx::LentFrame<'_> {
    #[cfg(target_os = "linux")]
    fn shared(&self) -> Option<(SharedFrame, BufferLease)> {
        Some((self.shared_frame()?, self.shared_backing()?))
    }
    fn size(&self) -> (u32, u32) {
        (self.width(), self.height())
    }

    fn format(&self) -> PixelFormat {
        coreav_backend_libvpx::LentFrame::format(self)
    }

    fn write_packed(&self, target: &mut [u8]) -> Result<(), Error> {
        coreav_backend_libvpx::LentFrame::write_packed(self, target)
    }
}

#[cfg(feature = "dav1d")]
impl Outgoing for coreav_backend_dav1d::LentFrame<'_> {
    fn size(&self) -> (u32, u32) {
        (self.width(), self.height())
    }
    fn format(&self) -> PixelFormat {
        self.format()
    }
    fn write_packed(&self, target: &mut [u8]) -> Result<(), Error> {
        self.write_packed(target)
    }
    #[cfg(target_os = "linux")]
    fn shared(&self) -> Option<(SharedFrame, BufferLease)> {
        Some((self.shared_frame()?, self.shared_backing()?))
    }
}

/// Where frames go: slots of the shared memory, or inline.
struct Output {
    #[cfg(target_os = "linux")]
    pool: Option<crate::shm::Pool>,
    #[cfg(target_os = "linux")]
    pending: HashMap<u32, (u32, BufferLease)>,
    #[cfg(target_os = "linux")]
    memory: Option<crate::shm::WorkerMemory>,
    #[cfg(target_os = "linux")]
    slots: u32,
    #[cfg(target_os = "linux")]
    slot_size: u64,
    #[cfg(target_os = "linux")]
    free: VecDeque<u32>,
    acks: Option<Receiver<u32>>,
    /// The input reader stopped because a message did not fit the memory
    /// limit.
    reader_out_of_memory: Arc<AtomicBool>,
    seq: u64,
    #[cfg(target_os = "linux")]
    deadline: Instant,
}

impl Output {
    #[cfg(target_os = "linux")]
    fn new(open: &Open) -> Result<Self, Error> {
        let (slots, buffers, slot_size) = match &open.transfer {
            Transfer::Shared {
                slots,
                buffers,
                slot_size,
                ..
            } => (*slots, *buffers, *slot_size),
            Transfer::Pipe => (0, 0, 0),
        };
        let memory = match &open.transfer {
            Transfer::Shared { path, .. } => {
                let len = u64::from(
                    slots
                        .checked_add(buffers)
                        .ok_or_else(|| Error::new(ErrorKind::Backend, "slot count overflows"))?,
                )
                .checked_mul(slot_size)
                .ok_or_else(|| Error::new(ErrorKind::Backend, "memory size overflows"))?;
                // Where the memory cannot be mapped (a sandbox without
                // `/proc`), every frame goes inline instead.
                crate::shm::WorkerMemory::open_prefix(path, len, u64::from(slots) * slot_size).ok()
            }
            Transfer::Pipe => None,
        };
        let pool = match &open.transfer {
            Transfer::Shared { path, .. } if buffers > 0 && memory.is_some() => {
                crate::shm::Pool::open(
                    path,
                    slots,
                    buffers,
                    slot_size,
                    open.limits
                        .max_memory_bytes
                        .saturating_sub(u64::from(slots) * slot_size),
                )
                .ok()
            }
            _ => None,
        };
        Ok(Self {
            pool,
            pending: HashMap::new(),
            memory,
            slots,
            slot_size,
            free: (0..slots).collect(),
            acks: None,
            reader_out_of_memory: Arc::new(AtomicBool::new(false)),
            seq: 0,
            deadline: open.limits.deadline(),
        })
    }

    fn allocator(&self) -> Option<PictureAllocator> {
        #[cfg(target_os = "linux")]
        return self
            .pool
            .as_ref()
            .map(|pool| Arc::new(pool.clone()) as PictureAllocator);
        #[cfg(not(target_os = "linux"))]
        None
    }

    #[cfg(target_os = "linux")]
    fn acknowledge(&mut self, slot: u32) {
        if let Some((credit, lease)) = self.pending.remove(&slot) {
            self.free.push_back(credit);
            drop(lease);
        } else if slot < self.slots && !self.free.contains(&slot) {
            self.free.push_back(slot);
        }
    }

    /// Outside Linux there is no shared memory: every frame goes inline.
    #[cfg(not(target_os = "linux"))]
    fn new(_: &Open) -> Result<Self, Error> {
        Ok(Self {
            acks: None,
            reader_out_of_memory: Arc::new(AtomicBool::new(false)),
            seq: 0,
        })
    }

    /// A free slot, waiting for the parent's acknowledgement if none is.
    #[cfg(target_os = "linux")]
    fn take_slot(&mut self) -> Result<u32, Error> {
        loop {
            while let Some(slot) = self.acks.as_ref().and_then(|acks| acks.try_recv().ok()) {
                self.acknowledge(slot);
            }
            if let Some(slot) = self.free.pop_front() {
                return Ok(slot);
            }
            let acks = self
                .acks
                .as_ref()
                .ok_or_else(|| Error::new(ErrorKind::Backend, "no acknowledgements"))?;
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            match acks.recv_timeout(remaining) {
                Ok(slot) => self.acknowledge(slot),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(Error::new(ErrorKind::Timeout, "no free frame slot"));
                }
                Err(RecvTimeoutError::Disconnected)
                    if self.reader_out_of_memory.load(Ordering::SeqCst) =>
                {
                    return Err(Error::new(
                        ErrorKind::Limit,
                        "a packet does not fit the memory limit",
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::new(ErrorKind::Backend, "parent gone"));
                }
            }
        }
    }

    /// Sends one frame: written into a free slot, or inline when there is
    /// no shared memory or the frame does not fit a slot.
    fn emit(
        &mut self,
        picture: &(impl Outgoing + ?Sized),
        pts: Option<i64>,
        color: ColorInfo,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        let format = picture.format();
        let (width, height) = picture.size();
        let mut planes = Vec::new();
        let mut offset = 0u64;
        for plane in 0..format.plane_count() {
            let rows = format
                .plane_size(plane, width, height)
                .map(|(_, rows)| u64::from(rows));
            let row_bytes = format
                .row_bytes(plane, width, height)
                .and_then(|r| u64::try_from(r).ok());
            let (Some(rows), Some(row_bytes)) = (rows, row_bytes) else {
                return Err(Error::new(ErrorKind::Backend, "frame without a plane"));
            };
            let len = rows.saturating_mul(row_bytes);
            planes.push(PlaneDescriptor {
                offset,
                stride: row_bytes,
                len,
            });
            offset = offset.saturating_add(len);
        }
        let descriptor = FrameDescriptor {
            seq: self.seq,
            slot: INLINE,
            pts,
            width,
            height,
            format: format_code(format),
            color,
            planes,
        };
        self.seq += 1;
        #[cfg(target_os = "linux")]
        if let Some((shared, lease)) = picture.shared() {
            while self.pending.contains_key(&shared.slot) {
                let remaining = self.deadline.saturating_duration_since(Instant::now());
                let ack = self
                    .acks
                    .as_ref()
                    .ok_or_else(|| Error::new(ErrorKind::Backend, "no acknowledgements"))?
                    .recv_timeout(remaining)
                    .map_err(|e| match e {
                        RecvTimeoutError::Timeout => {
                            Error::new(ErrorKind::Timeout, "no free frame slot")
                        }
                        RecvTimeoutError::Disconnected => {
                            Error::new(ErrorKind::Backend, "parent gone")
                        }
                    })?;
                self.acknowledge(ack);
            }
            let credit = self.take_slot()?;
            let slot = shared.slot;
            self.pending.insert(slot, (credit, lease));
            let planes = shared
                .planes
                .into_iter()
                .map(|p| PlaneDescriptor {
                    offset: p.offset,
                    stride: p.stride,
                    len: p.len,
                })
                .collect();
            return WorkerMessage::Frame(
                FrameDescriptor {
                    slot,
                    planes,
                    ..descriptor
                },
                Vec::new(),
            )
            .write(out)
            .map_err(io_error);
        }
        #[cfg(target_os = "linux")]
        if self.memory.is_some() && offset <= self.slot_size {
            let slot = self.take_slot()?;
            let base = u64::from(slot) * self.slot_size;
            let start =
                usize::try_from(base).map_err(|_| Error::new(ErrorKind::Backend, "slot offset"))?;
            let len = usize::try_from(offset)
                .map_err(|_| Error::new(ErrorKind::Backend, "frame size"))?;
            let memory = self
                .memory
                .as_mut()
                .ok_or_else(|| Error::new(ErrorKind::Backend, "no memory"))?;
            let target = start
                .checked_add(len)
                .and_then(|end| memory.bytes_mut().get_mut(start..end))
                .ok_or_else(|| Error::new(ErrorKind::Backend, "slot outside the memory"))?;
            picture.write_packed(target)?;
            return WorkerMessage::Frame(FrameDescriptor { slot, ..descriptor }, Vec::new())
                .write(out)
                .map_err(io_error);
        }
        let len = usize::try_from(offset)
            .map_err(|_| Error::new(ErrorKind::Limit, "out of memory for a frame"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(len)
            .map_err(|_| Error::new(ErrorKind::Limit, "out of memory for a frame"))?;
        data.resize(len, 0);
        picture.write_packed(&mut data)?;
        WorkerMessage::Frame(descriptor, data)
            .write(out)
            .map_err(io_error)
    }
}

/// Ends a backend that is a process of its own.
type EndBackend = Box<dyn FnOnce() + Send>;

/// The FFmpeg decoder, its errors and its end.
type FfmpegBackend = (Box<dyn Decoder>, SharedDecodeErrors, EndBackend);

fn make_decoder(
    open: &Open,
    allocator: Option<PictureAllocator>,
) -> Result<(Hosted, EndBackend), Error> {
    let hosted = match open.backend {
        WorkerBackend::Ffmpeg => {
            let (decoder, errors, end) = ffmpeg_decoder(open)?;
            return Ok((Hosted::Frames(decoder, errors), end));
        }
        WorkerBackend::Dav1d => dav1d_decoder(open, allocator),
        WorkerBackend::Libvpx => libvpx_decoder(open, allocator),
    }?;
    Ok((hosted, Box::new(|| ())))
}

#[cfg(feature = "ffmpeg")]
fn ffmpeg_decoder(open: &Open) -> Result<FfmpegBackend, Error> {
    use coreav_backend_ffmpeg::{FfmpegDecoder, FfmpegOptions};
    let program = open
        .ffmpeg
        .clone()
        .ok_or_else(|| Error::new(ErrorKind::Unsupported, "no ffmpeg binary given"))?;
    let options = FfmpegOptions {
        program: program.into(),
        threads: (open.threads > 0).then_some(open.threads),
        as_coded: open.as_coded,
    };
    let decoder = FfmpegDecoder::open(&options, &open.stream, &open.limits)?;
    let (errors, process) = (decoder.errors(), decoder.process());
    Ok((Box::new(decoder), errors, Box::new(move || process.end())))
}

#[cfg(not(feature = "ffmpeg"))]
fn ffmpeg_decoder(_: &Open) -> Result<FfmpegBackend, Error> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "this worker was built without the FFmpeg fallback",
    ))
}

#[cfg(feature = "dav1d")]
fn dav1d_decoder(open: &Open, allocator: Option<PictureAllocator>) -> Result<Hosted, Error> {
    use coreav_backend_dav1d::{Dav1dDecoder, Dav1dOptions};
    let options = Dav1dOptions {
        threads: open.threads,
    };
    let decoder = match allocator {
        Some(allocator) => {
            Dav1dDecoder::open_with_allocator(&options, &open.stream, &open.limits, allocator)
        }
        None => Dav1dDecoder::open(&options, &open.stream, &open.limits),
    }?;
    Ok(Hosted::Dav1d(Box::new(decoder)))
}

#[cfg(not(feature = "dav1d"))]
fn dav1d_decoder(_: &Open, _: Option<PictureAllocator>) -> Result<Hosted, Error> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "this worker was built without dav1d",
    ))
}

#[cfg(feature = "libvpx")]
fn libvpx_decoder(open: &Open, allocator: Option<PictureAllocator>) -> Result<Hosted, Error> {
    use coreav_backend_libvpx::{LibvpxDecoder, LibvpxOptions};
    let options = LibvpxOptions {
        threads: open.threads,
    };
    let decoder = match allocator {
        Some(allocator) => {
            LibvpxDecoder::open_with_allocator(&options, &open.stream, &open.limits, allocator)
        }
        None => LibvpxDecoder::open(&options, &open.stream, &open.limits),
    }?;
    Ok(Hosted::Libvpx(Box::new(decoder)))
}

#[cfg(not(feature = "libvpx"))]
fn libvpx_decoder(_: &Open, _: Option<PictureAllocator>) -> Result<Hosted, Error> {
    Err(Error::new(
        ErrorKind::Unsupported,
        "this worker was built without libvpx",
    ))
}
