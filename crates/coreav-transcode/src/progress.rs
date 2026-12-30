//! When an output's work ends: at a fixed time, or once none of its steps has
//! finished anything for a while (`docs/design/transcode.md`, "Limits").

use std::io::Write;
use std::time::{Duration, Instant};

pub use coreav_decode::Progress;
use coreav_decode::{Decoder, DecoderInfo, Error, ErrorKind, Frame, Isolation, Limits, Packet};

/// When the work on one output ends. Clones share the clock.
#[derive(Clone, Debug)]
pub enum TimeLimit {
    /// At this time.
    Deadline(Instant),
    /// Once no step has finished anything for a while.
    Progress(Progress),
}

impl TimeLimit {
    /// The clock, where the work has one.
    pub fn clock(&self) -> Option<&Progress> {
        match self {
            Self::Deadline(_) => None,
            Self::Progress(progress) => Some(progress),
        }
    }

    /// The time left if nothing finishes from now on.
    pub fn left(&self) -> Duration {
        match self {
            Self::Deadline(at) => at.saturating_duration_since(Instant::now()),
            Self::Progress(progress) => progress.left(),
        }
    }

    /// Whether the work has to end.
    pub fn reached(&self) -> bool {
        self.left().is_zero()
    }

    /// Ends after `patience` without progress, from now on.
    pub fn progress(patience: Duration) -> std::io::Result<Self> {
        Progress::new(patience).map(Self::Progress)
    }

    /// Whether work that takes about `time` can still end in time.
    pub fn allows(&self, time: Duration) -> bool {
        match self {
            Self::Deadline(_) => time < self.left(),
            Self::Progress(_) => !self.reached(),
        }
    }

    /// Ends a step: `false` if the work has to end, else its time starts again.
    pub fn step(&self) -> bool {
        let goes_on = !self.reached();
        if goes_on {
            self.moved();
        }
        goes_on
    }

    /// The error of work that has to end, if it does. Otherwise its time starts
    /// again where it `finished` something.
    pub fn go_on(&self, finished: bool) -> Result<(), Error> {
        if self.reached() {
            return Err(self.error());
        }
        if finished {
            self.moved();
        }
        Ok(())
    }

    /// Records that a step finished something. A fixed time stays.
    pub fn moved(&self) {
        if let Self::Progress(progress) = self {
            progress.moved();
        }
    }
}

impl TimeLimit {
    /// The error of work that this ended.
    pub fn error(&self) -> Error {
        match self {
            Self::Deadline(_) => Error::new(
                ErrorKind::Timeout,
                "the transcode took longer than its timeout",
            ),
            Self::Progress(progress) => progress.error(),
        }
    }

    /// Runs `work`, which writes a whole output to `out`. Each write is a step:
    /// one that starts too late fails, and so does `work`, with what `late`
    /// makes of the error. An output whose last write was slow is complete.
    pub fn while_writing<W: Write, T, E>(
        &self,
        out: W,
        work: impl FnOnce(&mut Steps<W>) -> Result<T, E>,
        late: impl FnOnce(Error) -> E,
    ) -> Result<T, E> {
        let mut out = Steps {
            out,
            limit: self.clone(),
            late: false,
        };
        let done = work(&mut out);
        if out.late && done.is_err() {
            return Err(late(self.error()));
        }
        done
    }
}

/// The writer of [`TimeLimit::while_writing`].
pub struct Steps<W> {
    out: W,
    limit: TimeLimit,
    late: bool,
}

impl<W: Write> Write for Steps<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if !self.limit.step() {
            self.late = true;
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let written = self.out.write(bytes)?;
        self.limit.step();
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// A pipe whose reader may pause for as long as it likes: a write that ended
/// is progress, however long it took.
pub struct Piped<W> {
    /// The pipe.
    pub out: W,
    /// When the work on this output ends.
    pub limit: TimeLimit,
}

impl<W: Write> Write for Piped<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.out.write(bytes)?;
        self.limit.moved();
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()?;
        self.limit.moved();
        Ok(())
    }
}

impl From<&TimeLimit> for TimeLimit {
    fn from(limit: &TimeLimit) -> Self {
        limit.clone()
    }
}

impl PartialEq for TimeLimit {
    /// The same time, or the same clock.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Deadline(at), Self::Deadline(other)) => at == other,
            (Self::Progress(clock), Self::Progress(other)) => clock == other,
            _ => false,
        }
    }
}

impl From<Instant> for TimeLimit {
    fn from(deadline: Instant) -> Self {
        Self::Deadline(deadline)
    }
}

/// The frames that a decoder may return for each packet it got: as many as a
/// VP9 superframe holds (Annex B). A video has one a packet as a rule.
const FRAMES_A_PACKET: u64 = 8;

/// `decoder` with a deadline that moves with `limit`, which starts again with
/// each frame and with each packet whose frame nobody wants. More than
/// [`FRAMES_A_PACKET`] are an error. The decoder was opened with the time
/// `limit` had left, and one in a worker process with the same clock.
pub fn followed(decoder: Box<dyn Decoder>, limit: &TimeLimit) -> Box<dyn Decoder> {
    let TimeLimit::Progress(progress) = limit else {
        return decoder;
    };
    Box::new(Followed {
        decoder,
        progress: progress.clone(),
        end: end(progress),
        due: 0,
    })
}

/// When `progress` ends the work if nothing finishes from now on.
fn end(progress: &Progress) -> Instant {
    Limits {
        timeout: progress.left(),
        ..Limits::default()
    }
    .deadline()
}

struct Followed {
    decoder: Box<dyn Decoder>,
    progress: Progress,
    /// The deadline of a decoder in this process.
    end: Instant,
    /// The frames that may still come for the packets sent.
    due: u64,
}

impl Followed {
    /// The decoder, with the time that is left now. A deadline that has come
    /// stays where it is.
    fn ready(&mut self) -> &mut dyn Decoder {
        let in_process = self.decoder.info().isolation == Isolation::InProcess;
        if in_process && !self.progress.left().is_zero() {
            let end = end(&self.progress);
            let later = end.saturating_duration_since(self.end);
            self.decoder.hold(&mut || later);
            self.end += later;
        }
        self.decoder.as_mut()
    }
}

impl Decoder for Followed {
    fn send_packet(&mut self, packet: &Packet<'_>) -> Result<(), Error> {
        self.ready().send_packet(packet)?;
        self.due = self.due.saturating_add(FRAMES_A_PACKET);
        if packet.discard {
            self.progress.moved();
        }
        Ok(())
    }

    fn send_eof(&mut self) -> Result<(), Error> {
        self.ready().send_eof()
    }

    fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
        let frame = self.ready().receive_frame()?;
        if frame.is_some() {
            self.due = self.due.checked_sub(1).ok_or_else(|| {
                let message = "the decoder returned more frames than its packets hold";
                Error::new(ErrorKind::Limit, message)
            })?;
            self.progress.moved();
        }
        Ok(frame)
    }

    fn settle(&mut self) -> Result<(), Error> {
        self.ready().settle()
    }

    fn info(&self) -> &DecoderInfo {
        self.decoder.info()
    }

    fn hold(&mut self, work: &mut dyn FnMut() -> Duration) {
        let mut waited = Duration::ZERO;
        self.decoder.hold(&mut || {
            waited += work();
            waited
        });
        self.end = self.end.checked_add(waited).unwrap_or(self.end);
        self.progress.moved();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_starts_the_time_again_for_every_clone() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        let limit = TimeLimit::Progress(progress.clone());
        std::thread::sleep(Duration::from_secs(2));
        assert!(progress.left() < Duration::from_secs(4));
        limit.clone().moved();
        assert!(progress.left() > Duration::from_secs(4));
    }

    #[test]
    fn only_finished_work_starts_the_time_again() {
        let progress = Progress::new(Duration::from_secs(5)).unwrap();
        let limit = TimeLimit::Progress(progress.clone());
        std::thread::sleep(Duration::from_secs(2));
        assert!(limit.go_on(false).is_ok());
        assert!(progress.left() < Duration::from_secs(4));
        assert!(limit.go_on(true).is_ok());
        assert!(progress.left() > Duration::from_secs(4));
        let late = TimeLimit::from(Instant::now()).go_on(true).unwrap_err();
        assert_eq!(late.kind, ErrorKind::Timeout);
    }

    #[test]
    fn time_without_progress_counts_by_itself_and_a_deadline_stays() {
        let limit = TimeLimit::Progress(Progress::new(Duration::from_millis(300)).unwrap());
        let started = Instant::now();
        while !limit.reached() {
            assert!(started.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.elapsed() >= Duration::from_millis(300));
        let deadline = TimeLimit::from(Instant::now());
        deadline.moved();
        assert!(deadline.reached());
    }

    #[cfg(unix)]
    fn one_packet() -> Packet<'static> {
        Packet {
            data: &[0],
            pts: Some(7),
            dts: Some(7),
            keyframe: true,
            discard: false,
        }
    }

    /// What a sandboxed decoder sends for a black 4x2 frame: its number, no
    /// slot, a time, its size, 8-bit 4:2:0 without colour description, and
    /// three planes in 12 bytes.
    #[cfg(unix)]
    fn frame(number: u64) -> Vec<u8> {
        let mut sent = vec![0x82];
        sent.extend(number.to_le_bytes());
        sent.extend(u32::MAX.to_le_bytes());
        sent.extend(7_i64.to_le_bytes());
        sent.extend([4_u32, 2].map(u32::to_le_bytes).concat());
        sent.extend([0, 1, 8, 0xff, 0xff, 0xff, 0, 0xff, 3]);
        for plane in [[0_u64, 4, 8], [8, 2, 2], [10, 2, 2]] {
            sent.extend(plane.map(u64::to_le_bytes).concat());
        }
        sent.extend([0; 12]);
        sent
    }

    /// Work and writes that are each shorter than the limit, and both together
    /// longer; then a write that is longer.
    #[test]
    fn a_write_within_the_limit_is_progress_once_it_has_ended() {
        struct Slow(Duration);
        impl Write for Slow {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(self.0);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let limit = TimeLimit::progress(Duration::from_secs(2)).unwrap();
        let written = |each, pause| {
            limit.moved();
            let work = |out: &mut Steps<_>| {
                for _ in 0..2 {
                    out.write_all(b"a packet")?;
                    std::thread::sleep(pause);
                }
                Ok(())
            };
            limit.while_writing(Slow(each), work, std::io::Error::other)
        };
        let short = Duration::from_millis(1200);
        written(short, short).unwrap();
        assert!(written(Duration::from_millis(2500), Duration::ZERO).is_err());
    }

    #[test]
    fn a_limit_too_long_to_represent_is_no_end() {
        let limit = TimeLimit::progress(Duration::MAX).unwrap();
        let info = DecoderInfo {
            backend: coreav_decode::BackendKind::Native,
            isolation: Isolation::InProcess,
            decoder: "a stand-in".into(),
        };
        let mut decoder = followed(Box::new(Timed(info, Instant::now())), &limit);
        decoder.hold(&mut || Duration::MAX);
        assert!(decoder.receive_frame().unwrap().is_none());
    }

    /// A reader that pauses for longer than the limit between two parts, and
    /// work that takes as long between two writes.
    #[test]
    fn only_the_time_of_a_write_to_a_pipe_does_not_count() {
        struct Pausing(Duration);
        impl Write for Pausing {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(self.0);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let limit = TimeLimit::progress(Duration::from_secs(1)).unwrap();
        let mut out = Piped {
            out: Pausing(Duration::from_millis(1500)),
            limit: limit.clone(),
        };
        for _ in 0..2 {
            out.write_all(b"a packet").unwrap();
            assert!(!limit.reached());
        }
        std::thread::sleep(Duration::from_millis(1500));
        assert!(limit.reached());
    }

    /// Takes packets until its deadline and gives nothing, as a decoder in this
    /// process does with packets that hold no picture.
    struct Timed(DecoderInfo, Instant);

    impl Decoder for Timed {
        fn send_packet(&mut self, _: &Packet<'_>) -> Result<(), Error> {
            if Instant::now() >= self.1 {
                return Err(Error::new(ErrorKind::Timeout, "the deadline passed"));
            }
            Ok(())
        }
        fn send_eof(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
            Ok(None)
        }
        fn info(&self) -> &DecoderInfo {
            &self.0
        }
        fn hold(&mut self, work: &mut dyn FnMut() -> Duration) {
            self.1 = self.1.checked_add(work()).unwrap_or(self.1);
        }
    }

    #[test]
    fn the_deadline_of_a_decoder_in_this_process_follows_the_clock() {
        let patience = Duration::from_secs(2);
        let limit = TimeLimit::progress(patience).unwrap();
        let info = DecoderInfo {
            backend: coreav_decode::BackendKind::Native,
            isolation: Isolation::InProcess,
            decoder: "a stand-in".into(),
        };
        let mut decoder = followed(Box::new(Timed(info, Instant::now() + patience)), &limit);
        let packet = Packet {
            data: &[0],
            pts: Some(7),
            dts: Some(7),
            keyframe: true,
            discard: false,
        };
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            limit.moved();
            decoder.send_packet(&packet).unwrap();
        }
        std::thread::sleep(patience + Duration::from_secs(1));
        let ended = decoder.send_packet(&packet).unwrap_err();
        assert_eq!(ended.kind, ErrorKind::Timeout);
    }

    /// Gives a frame each time it is asked, as a broken decoder may.
    struct Endless(DecoderInfo);

    impl Decoder for Endless {
        fn send_packet(&mut self, _: &Packet<'_>) -> Result<(), Error> {
            Ok(())
        }
        fn send_eof(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn receive_frame(&mut self) -> Result<Option<Frame>, Error> {
            let planes = [(4, 2), (2, 1), (2, 1)]
                .map(|(stride, rows)| coreav_frame::Plane::new(vec![0; stride * rows], stride));
            let format = coreav_frame::PixelFormat::YUV420P;
            let picture = coreav_frame::Picture::new(4, 2, format, planes.into()).unwrap();
            Ok(Some(Frame {
                pts: Some(7),
                pixels: coreav_frame::Pixels::Cpu(picture),
                color: coreav_frame::ColorInfo::default(),
            }))
        }
        fn info(&self) -> &DecoderInfo {
            &self.0
        }
        fn hold(&mut self, work: &mut dyn FnMut() -> Duration) {
            work();
        }
    }

    #[test]
    fn a_decoder_gives_no_more_frames_than_its_packets_hold() {
        let limit = TimeLimit::progress(Duration::from_secs(60)).unwrap();
        let mut decoder = followed(
            Box::new(Endless(DecoderInfo {
                backend: coreav_decode::BackendKind::Fallback,
                isolation: Isolation::Sandboxed,
                decoder: "a stand-in".into(),
            })),
            &limit,
        );
        assert_eq!(decoder.receive_frame().unwrap_err().kind, ErrorKind::Limit);
        let packet = |discard| Packet {
            data: &[0],
            pts: Some(7),
            dts: Some(7),
            keyframe: true,
            discard,
        };
        decoder.send_packet(&packet(false)).unwrap();
        decoder.send_packet(&packet(true)).unwrap();
        for _ in 0..2 * FRAMES_A_PACKET {
            assert!(decoder.receive_frame().unwrap().is_some());
        }
        assert_eq!(decoder.receive_frame().unwrap_err().kind, ErrorKind::Limit);
    }

    #[test]
    fn a_packet_whose_frame_nobody_wants_is_progress() {
        let limit = TimeLimit::progress(Duration::from_secs(5)).unwrap();
        let info = DecoderInfo {
            backend: coreav_decode::BackendKind::Native,
            isolation: Isolation::InProcess,
            decoder: "a stand-in".into(),
        };
        let mut decoder = followed(Box::new(Endless(info)), &limit);
        for (discard, fresh) in [(false, false), (true, true)] {
            std::thread::sleep(Duration::from_millis(1500));
            decoder
                .send_packet(&Packet {
                    data: &[0],
                    pts: Some(7),
                    dts: Some(7),
                    keyframe: true,
                    discard,
                })
                .unwrap();
            assert_eq!(limit.left() > Duration::from_secs(4), fresh);
        }
    }

    /// Runs itself in a process of its own, which is stopped for longer than
    /// the limit while it waits for the worker.
    #[cfg(unix)]
    #[test]
    fn a_wait_for_a_worker_does_not_count_time_in_which_this_process_is_stopped() {
        use coreav_decode::{Codec, Limits, StreamConfig};
        use coreav_worker::{SandboxedDecoder, WorkerBackend, WorkerCommand, WorkerOptions};
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        const CHILD: &str = "COREAV_TEST_STOPPED_WAIT";
        const NAME: &str = "progress::tests::a_wait_for_a_worker_does_not_count_time_in_which_this_process_is_stopped";
        if std::env::var_os(CHILD).is_some() {
            let written = |message: &[u8]| {
                let length = u32::try_from(message.len()).unwrap().to_le_bytes();
                let bytes = length.iter().chain(message);
                let escaped: String = bytes.map(|byte| format!("\\{byte:03o}")).collect();
                format!("printf '{escaped}'; ")
            };
            let script = format!(
                "{}sleep 5; {}exec sleep 10",
                written(b"\x81\x04\0\0\0fake"),
                written(&frame(0))
            );
            let patience = Duration::from_secs(3);
            let limit = TimeLimit::progress(patience).unwrap();
            let options = WorkerOptions {
                clock: limit.clock().cloned(),
                ffmpeg: None,
                ..WorkerOptions::new(WorkerCommand {
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                })
            };
            let limits = Limits {
                timeout: patience,
                ..Limits::default()
            };
            let stream = StreamConfig::new(Codec::H264);
            let backend = WorkerBackend::Ffmpeg;
            let decoder = SandboxedDecoder::open(&options, backend, &stream, &limits).unwrap();
            let mut decoder = followed(Box::new(decoder), &limit);
            decoder.send_packet(&one_packet()).unwrap();
            decoder.send_eof().unwrap();
            println!("waits");
            assert!(decoder.receive_frame().unwrap().is_some());
            return;
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(CHILD, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().ends_with("waits")));
        let signal = |name: &str| {
            let id = child.id().to_string();
            let sent = Command::new("/bin/kill").args([name, &id]).status();
            assert!(sent.unwrap().success());
        };
        std::thread::sleep(Duration::from_millis(300));
        signal("-STOP");
        std::thread::sleep(Duration::from_secs(4));
        signal("-CONT");
        assert!(child.wait().unwrap().success());
    }

    /// The deadline follows a sandboxed decoder that is slower as a whole than
    /// the limit, stands still while other steps finish, and ends one that
    /// gives nothing more.
    #[cfg(unix)]
    #[test]
    fn a_sandboxed_decoder_ends_only_without_progress() {
        use coreav_decode::{Codec, Limits, StreamConfig};
        use coreav_worker::{SandboxedDecoder, WorkerBackend, WorkerCommand, WorkerOptions};

        let written = |message: &[u8]| {
            let length = u32::try_from(message.len()).unwrap().to_le_bytes();
            let bytes = length.iter().chain(message);
            let escaped: String = bytes.map(|byte| format!("\\{byte:03o}")).collect();
            format!("printf '{escaped}'; sleep 0.5; ")
        };
        let mut script = "cat >/dev/null & ".to_owned();
        script += &written(b"\x81\x04\0\0\0fake");
        script.extend((0..8).map(|number| written(&frame(number))));
        script += "exec sleep 60";
        let patience = Duration::from_secs(2);
        let limit = TimeLimit::progress(patience).unwrap();
        let options = WorkerOptions {
            clock: limit.clock().cloned(),
            ffmpeg: None,
            ..WorkerOptions::new(WorkerCommand {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            })
        };
        let limits = Limits {
            timeout: patience,
            ..Limits::default()
        };
        let stream = StreamConfig::new(Codec::H264);
        let backend = WorkerBackend::Ffmpeg;
        let decoder = SandboxedDecoder::open(&options, backend, &stream, &limits).unwrap();
        let mut decoder = followed(Box::new(decoder), &limit);
        decoder.send_packet(&one_packet()).unwrap();
        decoder.send_eof().unwrap();
        let started = Instant::now();
        for _ in 0..7 {
            assert!(decoder.receive_frame().unwrap().is_some());
        }
        assert!(started.elapsed() > patience);
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(100));
            limit.moved();
        }
        assert!(decoder.receive_frame().unwrap().is_some());
        let started = Instant::now();
        assert_eq!(
            decoder.receive_frame().unwrap_err().kind,
            ErrorKind::Timeout
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
