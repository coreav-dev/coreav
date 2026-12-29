//! Makes the pictures of a video on several threads and gives them back in
//! their order (`docs/design/transcode.md`, "Raw RGB input").

use std::collections::VecDeque;
use std::io;
use std::num::NonZeroUsize;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Mutex, PoisonError};
use std::thread;

use coreav_frame::Picture;

/// Most threads that make pictures.
const MOST_WORKERS: usize = 16;

/// Most bytes in the pictures being made and those not yet asked for. One
/// picture can take more, but is then the only one.
const MOST_BYTES: u64 = 512 << 20;

/// Runs whenever nothing has come yet. Its error ends the wait.
pub type Idle<'a> = dyn FnMut() -> io::Result<()> + 'a;

/// The pictures of a video that no container holds, in the order they are
/// shown.
pub trait Frames {
    /// What a picture is made from.
    type Job: Send;
    /// What became of it.
    type Made: Send;
    /// What the next picture is made from and the bytes that it takes until
    /// it is given, or nothing after the last.
    fn take(&mut self, idle: &mut Idle<'_>) -> io::Result<Option<(Self::Job, u64)>>;

    /// Makes a picture, on any thread.
    fn make(job: Self::Job) -> Self::Made;

    /// The picture as [`coreav_frame::PixelFormat::YUV420P`]. It is called in
    /// the order of [`Frames::take`], and nothing ends the video.
    fn give(&mut self, made: Self::Made) -> io::Result<Option<Picture>>;

    /// The bytes that a picture usually takes until it is given. Nothing for a
    /// source that is still being written: [`Frames::take`] can wait for it,
    /// and pictures taken ahead would hold back finished ones.
    fn usual_bytes(&self) -> Option<u64>;

    /// The next picture, made on this thread.
    fn next(&mut self, idle: &mut Idle<'_>) -> io::Result<Option<Picture>> {
        match self.take(idle)? {
            Some((job, _)) => self.give(Self::make(job)),
            None => Ok(None),
        }
    }
}

/// The threads this process may run on.
pub fn workers() -> usize {
    let threads = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    threads.min(MOST_WORKERS)
}

/// Calls `run` with a function that returns the next picture of `frames`. The
/// pictures are made by `workers` threads, but no more than have room for a
/// picture each, or by this one if that leaves one or the source is still
/// being written. No thread keeps memory between pictures.
pub fn run<F: Frames, R>(
    frames: &mut F,
    workers: usize,
    run: impl FnOnce(&mut dyn FnMut(&mut Idle<'_>) -> io::Result<Option<Picture>>) -> R,
) -> R {
    let room = frames
        .usual_bytes()
        .map_or(1, |bytes| MOST_BYTES / bytes.max(1));
    let workers = workers.min(usize::try_from(room).unwrap_or(usize::MAX));
    let (jobs, taken) = channel();
    let taken = Mutex::new(taken);
    thread::scope(|scope| {
        let start = |_: &usize| {
            let worker = thread::Builder::new().name("frames".into());
            worker.spawn_scoped(scope, || work::<F>(&taken)).is_ok()
        };
        let started = (0..workers)
            .filter(|_| workers > 1)
            .take_while(start)
            .count();
        if started == 0 {
            return run(&mut |idle| frames.next(idle));
        }
        let mut ordered = Ordered {
            frames,
            jobs,
            most: started + 1,
            next: None,
            ended: false,
            given: VecDeque::new(),
            bytes: 0,
        };
        run(&mut |idle| ordered.next(idle))
    })
}

type Order<F> = (<F as Frames>::Job, SyncSender<<F as Frames>::Made>);

fn work<F: Frames>(jobs: &Mutex<Receiver<Order<F>>>) {
    loop {
        let next = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
        let Ok((job, made)) = next else { return };
        // Nobody waits for it once the video has ended.
        let _ = made.send(F::make(job));
    }
}

struct Ordered<'a, F: Frames> {
    frames: &'a mut F,
    jobs: Sender<Order<F>>,
    /// Most pictures being made or waiting.
    most: usize,
    /// A picture that there was no room for.
    next: Option<(F::Job, u64)>,
    ended: bool,
    /// The pictures handed out, in order, with their bytes.
    given: VecDeque<(Receiver<F::Made>, u64)>,
    bytes: u64,
}

impl<F: Frames> Ordered<'_, F> {
    fn next(&mut self, idle: &mut Idle<'_>) -> io::Result<Option<Picture>> {
        while !self.ended && self.given.len() < self.most {
            let next = match self.next.take() {
                Some(next) => Some(next),
                None => self.frames.take(idle)?,
            };
            let Some((job, bytes)) = next else {
                self.ended = true;
                break;
            };
            if !self.given.is_empty() && self.bytes.saturating_add(bytes) > MOST_BYTES {
                self.next = Some((job, bytes));
                break;
            }
            let (made, picture) = sync_channel(1);
            self.jobs
                .send((job, made))
                .map_err(|_| io::Error::other("no thread makes pictures"))?;
            self.given.push_back((picture, bytes));
            self.bytes = self.bytes.saturating_add(bytes);
        }
        let Some((picture, bytes)) = self.given.pop_front() else {
            return Ok(None);
        };
        let made = picture.recv().map_err(io::Error::other)?;
        self.bytes = self.bytes.saturating_sub(bytes);
        self.frames.give(made)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use coreav_frame::PixelFormat;

    use super::*;

    static MAKING: AtomicUsize = AtomicUsize::new(0);

    /// Pictures as wide as twice their number. The early ones take longest.
    struct Numbered {
        next: u32,
        last: u32,
        usual: Option<u64>,
        bytes: u64,
        /// Most made at once in the second half of the video.
        most: usize,
    }

    impl Frames for Numbered {
        type Job = u32;
        type Made = (u32, usize);

        fn take(&mut self, _: &mut Idle<'_>) -> io::Result<Option<(u32, u64)>> {
            self.next += 1;
            Ok((self.next <= self.last).then_some((self.next, self.bytes)))
        }

        fn usual_bytes(&self) -> Option<u64> {
            self.usual
        }

        fn make(number: u32) -> (u32, usize) {
            let making = MAKING.fetch_add(1, Ordering::SeqCst) + 1;
            thread::sleep(Duration::from_millis(u64::from(9 - number % 9)));
            MAKING.fetch_sub(1, Ordering::SeqCst);
            (number, making)
        }

        fn give(&mut self, (number, making): (u32, usize)) -> io::Result<Option<Picture>> {
            if number > self.last / 2 {
                self.most = self.most.max(making);
            }
            if number == 77 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Picture::zeroed(2 * number, 2, PixelFormat::YUV420P).ok())
        }
    }

    fn widths(
        last: u32,
        workers: usize,
        usual: Option<u64>,
        bytes: u64,
    ) -> (Vec<u32>, usize, bool) {
        let mut frames = Numbered {
            next: 0,
            last,
            usual,
            bytes,
            most: 0,
        };
        let mut failed = false;
        let widths = run(&mut frames, workers, |next| {
            let pictures = std::iter::from_fn(|| match next(&mut || Ok(())) {
                Ok(picture) => picture,
                Err(_) => {
                    failed = true;
                    None
                }
            });
            pictures.map(|picture| picture.width() / 2).collect()
        });
        (widths, frames.most, failed)
    }

    /// In one test, because it counts the threads of all videos.
    #[test]
    fn pictures_keep_their_order_and_their_share_of_memory() {
        for workers in [1, 2, 5] {
            for last in [0, 1, 4, 40] {
                let (found, making, failed) = widths(last, workers, Some(1), 1);
                assert_eq!(found, (1..=last).collect::<Vec<_>>());
                assert!(!failed && making <= workers);
                assert!(last < 40 || workers == 1 || making > 1);
            }
            let (found, _, failed) = widths(90, workers, Some(1), 1);
            assert_eq!(found, (1..77).collect::<Vec<_>>());
            assert!(failed);
        }
        for (usual, bytes, most) in [
            (Some(1), MOST_BYTES, 1),
            (Some(1), MOST_BYTES / 2, 2),
            (Some(MOST_BYTES / 2), 1, 2),
            (Some(MOST_BYTES * 2), 1, 1),
            (None, 1, 1),
        ] {
            let (found, making, _) = widths(20, 5, usual, bytes);
            assert_eq!((found.len(), making), (20, most), "{usual:?} {bytes}");
        }
    }
}
