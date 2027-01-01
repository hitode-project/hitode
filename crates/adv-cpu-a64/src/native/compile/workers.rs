//! A worker publishes an immutable build. The execution owner only looks at
//! the channel when at least one worker has begun publishing a result.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc::{self, Receiver, Sender},
};

pub(crate) fn worker_count(limit: usize) -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).clamp(1, limit))
}

pub(crate) struct Publish<T> {
    send: Sender<T>,
    count: Arc<AtomicUsize>,
}

pub(crate) struct Results<T> {
    receive: Receiver<T>,
    count: Arc<AtomicUsize>,
}

pub(crate) fn channel<T>() -> (Arc<Publish<T>>, Results<T>) {
    let (send, receive) = mpsc::channel();
    let count = Arc::new(AtomicUsize::new(0));
    (
        Arc::new(Publish {
            send,
            count: count.clone(),
        }),
        Results { receive, count },
    )
}

impl<T> Publish<T> {
    pub fn send(&self, build: T) -> Result<(), mpsc::SendError<T>> {
        // Count before sending so a receiver can never consume an uncounted
        // result. A racing nonblocking poll may find the channel still empty.
        self.count.fetch_add(1, Ordering::Release);
        self.send.send(build)
    }
}

impl<T> Results<T> {
    pub fn ready(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    pub fn next(&self, wait: bool) -> Option<T> {
        let build = if wait {
            self.receive.recv().ok()?
        } else {
            if self.ready() == 0 {
                return None;
            }
            self.receive.try_recv().ok()?
        };
        self.count.fetch_sub(1, Ordering::Relaxed);
        Some(build)
    }
}
