//! Give the decoder a seekable view of an IMFByteStream. Only the guest
//! reader thread enters COM. The decoder worker waits for one read at a time.
use super::*;
use std::sync::mpsc::{Sender, channel};

pub(super) const THREAD: &str = "<MFByteStreamRead>";
struct Request {
    offset: u64,
    size: u32,
    reply: Sender<io::Result<Vec<u8>>>,
}

struct Reader {
    send: Option<Sender<Request>>,
    length: u64,
    offset: u64,
    ready: Arc<AtomicBool>,
    wake: Option<adv_sync::WakeEvent>,
}

impl Reader {
    fn signal(&self) {
        self.ready.store(true, Ordering::SeqCst);
        if let Some(wake) = &self.wake {
            wake.signal();
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.send.take();
        self.signal();
    }
}

impl Seek for Reader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.offset = match from {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(p) => self.offset.checked_add_signed(p),
            SeekFrom::End(p) => self.length.checked_add_signed(p),
        }
        .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.offset)
    }
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let size = self
            .length
            .saturating_sub(self.offset)
            .min(out.len() as u64)
            .min(u64::from(CHUNK)) as u32;
        if size == 0 {
            return Ok(0);
        }
        let (reply, recv) = channel();
        self.send
            .as_ref()
            .unwrap()
            .send(Request {
                offset: self.offset,
                size,
                reply,
            })
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.signal();
        let data = recv.recv().map_err(|_| io::ErrorKind::BrokenPipe)??;
        out[..data.len()].copy_from_slice(&data);
        self.offset += data.len() as u64;
        Ok(data.len())
    }
}

pub(super) struct Stream {
    object: u32,
    buffer: u32,
    wake: u32,
    requests: Receiver<Request>,
    ready: Arc<AtomicBool>,
}

pub(super) fn open(env: &mut Env<'_>, object: u32, then: adv_dx::dshow::Opened) -> Outcome {
    let Some(buffer) = (super::super::allocator().allocate)(env, CHUNK + 8) else {
        return then(env, Err(E_FAIL));
    };
    adv_dx::dshow::guest_call(env, object, 4, vec![buffer], move |env, hr| {
        let mut bytes = [0; 8];
        if hr != 0 || env.cpu.read(buffer, &mut bytes).is_err() {
            (super::super::allocator().free)(env, buffer);
            return then(env, Err(E_FAIL));
        }
        let length = u64::from_le_bytes(bytes);
        let (send, requests) = channel();
        let ready = Arc::new(AtomicBool::new(false));
        let wake = env.sys.objects.insert(adv_machine::Object::Event {
            manual_reset: false,
            signaled: false,
        });
        let reader = Reader {
            send: Some(send),
            length,
            offset: 0,
            ready: ready.clone(),
            wake: env.sys.poll_wake.clone(),
        };
        let reads = env.ext.get_or_default::<GuestReads>();
        reads.worker_waits.insert(wake, ready.clone());
        reads.streams.insert(
            wake,
            Stream {
                object,
                buffer,
                wake,
                requests,
                ready,
            },
        );
        adv_dx::dshow::guest_call(env, object, 1, vec![], move |env, _| {
            guest_thread(env, THREAD, wake, move |env, hr| {
                if hr != 0 {
                    let stream = env
                        .ext
                        .get_mut::<GuestReads>()
                        .streams
                        .remove(&wake)
                        .unwrap();
                    return close_stream(env, stream, move |env| then(env, Err(hr)));
                }
                let device = adv_device::media::VideoDevice::current();
                let wake = env.sys.poll_wake.clone();
                on_worker(
                    env,
                    Box::new(reader),
                    None,
                    move |file| Ok(Decoder::open_reader_with_wake(file, device, wake).ok()),
                    then,
                )
            })
        })
    })
}
pub(super) fn thread(env: &mut Env<'_>) -> Outcome {
    let wake = env.arg(0);
    let stream = env
        .ext
        .get_mut::<GuestReads>()
        .streams
        .remove(&wake)
        .unwrap();
    receive(env, stream)
}
fn close_stream(
    env: &mut Env<'_>,
    s: Stream,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    env.ext.get_mut::<GuestReads>().worker_waits.remove(&s.wake);
    env.sys.objects.close(s.wake);
    (super::super::allocator().free)(env, s.buffer);
    adv_dx::dshow::guest_call(env, s.object, 2, vec![], move |env, _| then(env))
}
fn receive(env: &mut Env<'_>, s: Stream) -> Outcome {
    // Clear before inspecting the channel. A wake published between the
    // two operations must remain visible to the service pump.
    s.ready.store(false, Ordering::SeqCst);
    let req = match s.requests.try_recv() {
        Ok(req) => req,
        Err(TryRecvError::Empty) => {
            return Outcome::block(
                Wait::Object {
                    handle: s.wake,
                    deadline: env
                        .sys
                        .poll_wake
                        .is_none()
                        .then(|| env.sys.clock.now_us() + 1000),
                },
                move |env, _| receive(env, s),
            );
        }
        Err(TryRecvError::Disconnected) => return close_stream(env, s, |_| Outcome::Return(0)),
    };
    let pos = req.offset;
    adv_dx::dshow::guest_call(
        env,
        s.object,
        7,
        vec![pos as u32, (pos >> 32) as u32],
        move |env, hr| {
            if hr != 0 {
                let _ = req
                    .reply
                    .send(Err(io::Error::other("IMFByteStream::SetCurrentPosition")));
                return receive(env, s);
            }
            adv_dx::dshow::guest_call(
                env,
                s.object,
                9,
                vec![s.buffer, req.size, s.buffer + CHUNK],
                move |env, hr| {
                    let n = env.cpu.read_u32(s.buffer + CHUNK).unwrap_or(u32::MAX);
                    let result = if hr == 0 && n <= req.size {
                        let mut data = vec![0; n as usize];
                        env.cpu
                            .read(s.buffer, &mut data)
                            .map(|_| data)
                            .map_err(|_| io::ErrorKind::InvalidData.into())
                    } else {
                        Err(io::Error::other("IMFByteStream::Read"))
                    };
                    let _ = req.reply.send(result);
                    receive(env, s)
                },
            )
        },
    )
}

// spec: MEDIA-MF-1
#[test]
fn idle_reader_uses_a_deadline_only_without_a_worker_wake() {
    let cpu = adv_cpu::Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap();
    let mut m = Machine::new(cpu, Registry::default(), adv_machine::Clock::virtual_time()).unwrap();
    for wake in [None, Some(adv_sync::WakeEvent::new().unwrap())] {
        m.sys.poll_wake = wake;
        m.visit_context(None, |env| {
            let (_send, requests) = channel();
            let ready = Arc::new(AtomicBool::new(true));
            let stream = Stream {
                object: 0,
                buffer: 0,
                wake: 1,
                requests,
                ready: ready.clone(),
            };
            let expected = env
                .sys
                .poll_wake
                .is_none()
                .then(|| env.sys.clock.now_us() + 1000);
            let Outcome::Block {
                wait: Wait::Object { deadline, .. },
                ..
            } = receive(env, stream)
            else {
                panic!("missing read wait")
            };
            assert_eq!(deadline, expected);
            assert!(!ready.load(Ordering::SeqCst));
        })
        .unwrap();
    }
}
