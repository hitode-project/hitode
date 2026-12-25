//! A decoder thread per source. Each request still gets the answer the decoder
//! would give on the caller's thread; between requests the thread decodes and
//! converts the frames the next request is likely to need, so the caller (the
//! guest's single execution thread) waits only for work it could not foresee.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use adv_sync::WakeEvent;

use super::native::Native;
use super::{Error, ReadSeek, RgbLayout, Stats, StreamInfo, Update};

enum Request {
    At { media_us: u64, preroll: bool },
    Seek(u64),
    CpuOnly(bool, Option<RgbLayout>),
}

type Reply = (Result<Option<Update>, Error>, Stats);

pub(super) struct Worker {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    wake: Arc<Mutex<Option<WakeEvent>>>,
    reply_count: Arc<AtomicU64>,
    received_count: u64,
    pending: bool,
    seeks: usize,
    pub info: StreamInfo,
    pub stats: Stats,
}

// SAFETY: FFmpeg contexts have no thread affinity; `Native` moves to its
// thread once and is used only there.
struct Owned(Native);
unsafe impl Send for Owned {}

impl Worker {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn open(reader: Box<dyn ReadSeek>, device: super::VideoDevice) -> Result<Self, Error> {
        Self::open_with_wake(reader, device, None)
    }

    pub fn open_with_wake(
        reader: Box<dyn ReadSeek>,
        device: super::VideoDevice,
        wake: Option<WakeEvent>,
    ) -> Result<Self, Error> {
        let native = Native::open(reader, device)?;
        let (info, stats) = (native.info.clone(), native.stats);
        let (requests, inbox) = channel();
        let (outbox, replies) = channel();
        let wake = Arc::new(Mutex::new(wake));
        let worker_wake = wake.clone();
        let reply_count = Arc::new(AtomicU64::new(0));
        let worker_replies = reply_count.clone();
        let owned = Owned(native);
        std::thread::Builder::new()
            .name("media-decode".into())
            .spawn(move || serve(owned, &inbox, &outbox, &worker_wake, &worker_replies))?;
        Ok(Self {
            requests,
            replies,
            wake,
            reply_count,
            received_count: 0,
            pending: false,
            seeks: 0,
            info,
            stats,
        })
    }

    pub fn set_wake(&mut self, wake: Option<WakeEvent>) {
        *self
            .wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = wake;
    }

    pub fn has_reply(&self) -> bool {
        self.reply_count.load(Ordering::Acquire) > self.received_count
    }

    fn call(&mut self, request: Request) -> Result<Option<Update>, Error> {
        let lost = || Error::Decode("decoder thread ended".into());
        self.requests.send(request).map_err(|_| lost())?;
        let (result, stats) = self.replies.recv().map_err(|_| lost())?;
        self.received_count += 1;
        self.stats = stats;
        result
    }

    pub fn poll_frame(&mut self, media_us: u64) -> Result<Option<Update>, Error> {
        self.poll_inner(media_us, false)
    }

    pub fn poll_preroll(&mut self, media_us: u64) -> Result<Option<Update>, Error> {
        self.poll_inner(media_us, true)
    }

    fn poll_inner(&mut self, media_us: u64, preroll: bool) -> Result<Option<Update>, Error> {
        let lost = || Error::Decode("decoder thread ended".into());
        while self.seeks != 0 {
            match self.replies.try_recv() {
                Ok((result, stats)) => {
                    self.received_count += 1;
                    self.stats = stats;
                    if result?.is_some() {
                        self.pending = false;
                    } else {
                        self.seeks -= 1;
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(None),
                Err(_) => return Err(lost()),
            }
        }
        if !self.pending {
            self.requests
                .send(Request::At { media_us, preroll })
                .map_err(|_| lost())?;
            self.pending = true;
        }
        match self.replies.try_recv() {
            Ok((result, stats)) => {
                self.received_count += 1;
                self.pending = false;
                self.stats = stats;
                result
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(_) => Err(lost()),
        }
    }

    pub fn request_seek(&mut self, media_us: u64) -> Result<(), Error> {
        // Discard an outstanding frame before the ordered seek response.
        self.requests
            .send(Request::Seek(media_us))
            .map_err(|_| Error::Decode("decoder thread ended".into()))?;
        self.seeks += 1;
        Ok(())
    }

    pub fn frame_at(&mut self, media_us: u64) -> Result<Update, Error> {
        Ok(self
            .call(Request::At {
                media_us,
                preroll: false,
            })?
            .unwrap_or_default())
    }

    pub fn preroll_at(&mut self, media_us: u64) -> Result<Update, Error> {
        Ok(self
            .call(Request::At {
                media_us,
                preroll: true,
            })?
            .unwrap_or_default())
    }

    pub fn seek(&mut self, media_us: u64) -> Result<(), Error> {
        self.call(Request::Seek(media_us)).map(drop)
    }

    pub fn set_cpu_only(&mut self, cpu_only: bool, rgb: Option<RgbLayout>) -> Result<(), Error> {
        self.call(Request::CpuOnly(cpu_only, rgb)).map(drop)
    }
}

fn serve(
    owned: Owned,
    inbox: &Receiver<Request>,
    outbox: &Sender<Reply>,
    wake: &Mutex<Option<WakeEvent>>,
    reply_count: &AtomicU64,
) {
    let Owned(mut native) = owned;
    let mut want_prefetch = false;
    // Ends when the `Worker` is dropped.
    loop {
        let request = if want_prefetch {
            match inbox.try_recv() {
                Ok(request) => request,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    want_prefetch = native.prefetch_step();
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        } else {
            match inbox.recv() {
                Ok(request) => request,
                Err(_) => return,
            }
        };
        let should_prefetch = !matches!(request, Request::CpuOnly(..));
        let result = match request {
            Request::At { media_us, preroll } => if preroll {
                native.preroll_at(media_us)
            } else {
                native.frame_at(media_us)
            }
            .map(Some),
            Request::Seek(media_us) => native.seek(media_us).map(|()| None),
            Request::CpuOnly(cpu_only, rgb) => {
                native.set_cpu_only(cpu_only, rgb);
                Ok(None)
            }
        };
        let failed = result.is_err();
        if outbox.send((result, native.stats)).is_err() {
            return;
        }
        // Publish reply visibility before signaling the WakeEvent so a caller
        // checking `has_reply()` / `try_recv()` can never miss a wakeup.
        reply_count.fetch_add(1, Ordering::Release);
        if let Some(wake) = wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
        {
            wake.signal();
        }
        want_prefetch = !failed && should_prefetch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a caller can observe of one answer.
    fn answer(update: Result<Update, Error>) -> String {
        match update {
            Ok(u) => format!(
                "{:?} {:?} {}",
                u.video.map(|v| (
                    v.pts_us,
                    v.bgra().len(),
                    v.bgra().iter().map(|&b| u64::from(b)).sum::<u64>()
                )),
                u.audio
                    .iter()
                    .map(|a| (a.pts_us, a.samples.len()))
                    .collect::<Vec<_>>(),
                u.ended
            ),
            Err(error) => error.to_string(),
        }
    }

    // spec: MEDIA-STREAM-4
    #[test]
    #[cfg_attr(
        all(
            feature = "gpu",
            not(any(target_vendor = "apple", target_os = "android"))
        ),
        ignore = "decoded video needs presentable YUV pools, which exist only on Apple and Android"
    )]
    fn prefetching_between_requests_changes_no_answer() {
        let movie =
            include_bytes!("../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg");
        // Forward steps, a repeat, a skipped frame, a step back, a jump and a
        // rewind, then past the end.
        let requests = [
            0, 10_000, 40_000, 40_000, 125_000, 90_000, 1_300_000, 0, 80_000, 400_000,
        ];
        let run = |prefetch: bool| -> Vec<String> {
            let reader = Box::new(std::io::Cursor::new(movie.to_vec()));
            let mut native = Native::open(reader, super::super::VideoDevice::current()).unwrap();
            requests
                .iter()
                .map(|&t| {
                    let answer = answer(native.frame_at(t));
                    if prefetch {
                        native.prefetch();
                    }
                    answer
                })
                .collect()
        };
        assert_eq!(run(true), run(false));
        let mut worker = Worker::open(
            Box::new(std::io::Cursor::new(movie.to_vec())),
            super::super::VideoDevice::current(),
        )
        .unwrap();
        let threaded: Vec<String> = requests
            .iter()
            .map(|&t| answer(worker.frame_at(t)))
            .collect();
        assert_eq!(threaded, run(false));
    }

    // spec: MEDIA-STREAM-4, WINE-MEDIA-2
    #[test]
    #[cfg_attr(
        all(
            feature = "gpu",
            not(any(target_vendor = "apple", target_os = "android"))
        ),
        ignore = "decoded video needs presentable YUV pools, which exist only on Apple and Android"
    )]
    fn worker_signals_wake_event_and_reports_next_video_deadline() {
        let movie =
            include_bytes!("../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg");
        let wake = WakeEvent::new().unwrap();
        let mut worker = Worker::open_with_wake(
            Box::new(std::io::Cursor::new(movie.to_vec())),
            super::super::VideoDevice::current(),
            Some(wake.clone()),
        )
        .unwrap();
        assert!(!worker.has_reply());
        let first = match worker.poll_frame(0).unwrap() {
            Some(update) => update,
            None => {
                assert!(
                    wake.wait(Some(std::time::Duration::from_secs(5))).unwrap(),
                    "worker must signal WakeEvent when reply is ready"
                );
                assert!(
                    worker.has_reply(),
                    "has_reply must be visible before WakeEvent fires"
                );
                worker.poll_frame(0).unwrap().expect("reply must be ready")
            }
        };
        assert!(!worker.has_reply());
        assert!(
            first.next_video_us.is_some(),
            "video stream must report exact next frame PTS deadline"
        );
    }

    // spec: MEDIA-STREAM-4, WINE-MEDIA-3
    #[test]
    #[cfg_attr(
        all(
            feature = "gpu",
            not(any(target_vendor = "apple", target_os = "android"))
        ),
        ignore = "decoded video needs presentable YUV pools, which exist only on Apple and Android"
    )]
    fn video_prefetch_ring_buffers_four_converted_frames_and_clears_on_seek() {
        let movie =
            include_bytes!("../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg");
        let mut native = Native::open(
            Box::new(std::io::Cursor::new(movie.to_vec())),
            super::super::VideoDevice::current(),
        )
        .unwrap();
        let first = native.preroll_at(0).unwrap();
        assert!(first.video.is_some());
        drop(first);

        native.prefetch();
        assert_eq!(
            native.prefetched_converted_len(),
            4,
            "prefetch ring should convert up to 4 frames ahead when pool buffers are free"
        );
        assert_eq!(native.prefetched_decoded_len(), 0);

        // Consuming one frame from the ring leaves 3 already converted.
        let next_pts = native.preroll_at(0).unwrap().next_video_us;
        assert_eq!(native.prefetched_converted_len(), 3);
        let _ = next_pts;

        // Seeking clears the entire prefetch ring cleanly.
        native.seek(0).unwrap();
        assert_eq!(native.prefetched_converted_len(), 0);
        assert_eq!(native.prefetched_decoded_len(), 0);

        // CPU-only mode also buffers 4 converted frames and clears on seek.
        native.set_cpu_only(true, None);
        let first_cpu = native.preroll_at(0).unwrap();
        assert!(first_cpu.video.is_some());
        native.prefetch();
        assert_eq!(native.prefetched_converted_len(), 4);
        native.seek(0).unwrap();
        assert_eq!(native.prefetched_converted_len(), 0);
    }
}
