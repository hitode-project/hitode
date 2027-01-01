//! Recognizes linked libraries while the program starts (CODEC-PROOF-1).
//!
//! A proof takes longer than a program should wait, so workers run it on the
//! image as it was mapped. The owner binds what they found between slices.
//! Until then guest code runs, which costs speed and nothing else, except for
//! a decoder: the one that creates it also decodes its whole stream. A function
//! that creates one therefore waits for its proof if the guest calls it before
//! that ends. Mapping a DLL with a decoder waits until that function is known.
use super::{Mode, inflate, mdct, original, retranslate, theora, theora_proof};
use adv_cpu::backend::Backend;
use adv_machine::{Conv, Env, Ext, HostFn, Machine, Outcome};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};

const MODULE: &str = "adv-codec";

/// An image as it was mapped.
pub(super) struct Image {
    pub range: Range<u32>,
    pub bytes: adv_pe::Image,
    pub code: Vec<Range<u32>>,
    pub exports: Vec<u32>,
    /// A DLL, which the program may call as soon as it is mapped.
    pub library: bool,
    /// Set once nobody wants the results.
    pub cancelled: AtomicBool,
}

impl Image {
    pub(super) fn read(&self, address: u32, out: &mut [u8]) -> bool {
        let at = address.wrapping_sub(self.range.start) as usize;
        let bytes = self.bytes.get(at..at.saturating_add(out.len()));
        bytes.is_some_and(|bytes| {
            out.copy_from_slice(bytes);
            true
        })
    }
}

/// A function's address and code.
pub(super) type Body = (u32, Vec<u8>);

/// What a worker reports about one image. It drops its sender when done.
enum Found {
    /// A function that creates a Theora decoder, before its proof.
    Creator(Body),
    Theora(Result<Option<Box<theora::Recognized>>, String>),
    Inflate(Vec<inflate::Recognized>),
}

type Job = (Arc<Image>, Sender<Found>);

/// The workers' results for one image.
struct Pending {
    image: Arc<Image>,
    theora: Option<Receiver<Found>>,
    inflate: Option<Receiver<Found>>,
    /// Functions that wait for the Theora proof.
    waiting: Vec<u32>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        // Its workers must not keep later images waiting.
        self.image.cancelled.store(true, Ordering::Relaxed);
    }
}

/// Each library has its own worker, so that neither waits for the other.
struct Workers {
    theora: Sender<Job>,
    inflate: Sender<Job>,
}

#[derive(Default)]
struct Recognition {
    workers: Option<Workers>,
    /// By image base.
    pending: BTreeMap<u32, Pending>,
}

/// Runs jobs until the process drops the sender. Without a thread every job
/// is dropped, and the libraries stay guest code.
fn worker(name: &str, run: fn(&Image, &Sender<Found>)) -> Sender<Job> {
    let (sender, jobs) = mpsc::channel::<Job>();
    let thread = std::thread::Builder::new().name(name.into());
    let _ = thread.spawn(move || {
        for (image, found) in jobs {
            if !image.cancelled.load(Ordering::Relaxed) {
                run(&image, &found);
            }
        }
    });
    sender
}

pub(super) fn start(e: &mut Env<'_>, mode: Mode, image: Image) {
    // A program runs long after its start before it plays anything, but may
    // load a library only to open a stream at once.
    let prompt = image.library && theora_proof::likely(&image);
    let recognition = e.ext.get_or_default::<Recognition>();
    let workers = recognition.workers.get_or_insert_with(|| Workers {
        theora: worker("codec-theora", |image, found| {
            let result = theora::recognize(image, &mut |creator| {
                // The owner may have unmapped the image.
                let _ = found.send(Found::Creator(creator));
            });
            let _ = found.send(Found::Theora(result.map(|found| found.map(Box::new))));
        }),
        inflate: worker("codec-zlib", |image, found| {
            let _ = found.send(Found::Inflate(inflate::recognize(image)));
        }),
    });
    let base = image.range.start;
    let image = Arc::new(image);
    let submit = |worker: &Sender<Job>| {
        let (sender, results) = mpsc::channel();
        worker.send((image.clone(), sender)).ok().map(|()| results)
    };
    let pending = Pending {
        theora: submit(&workers.theora),
        inflate: (mode == Mode::Native)
            .then(|| submit(&workers.inflate))
            .flatten(),
        waiting: Vec::new(),
        image,
    };
    let first = prompt
        .then(|| pending.theora.as_ref()?.recv().ok())
        .flatten();
    recognition.pending.insert(base, pending);
    if first.is_some() {
        apply(e, base, first);
    }
}

/// Drops what is still to come for an unmapped image.
pub(super) fn forget(ext: &mut Ext, base: u32) {
    if let Some(recognition) = ext.try_get_mut::<Recognition>() {
        recognition.pending.remove(&base);
    }
}

/// The next result, and `None` in its place once there is no more.
fn poll(results: &mut Option<Receiver<Found>>) -> Option<Option<Found>> {
    match results.as_ref()?.try_recv() {
        Ok(found) => Some(Some(found)),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => {
            *results = None;
            Some(None)
        }
    }
}

/// Binds what the workers have found. Called before each slice, so that guest
/// code never runs past a result that has arrived.
pub fn pump<B: Backend>(machine: &mut Machine<B>) -> Result<(), String> {
    let Some(recognition) = machine.ext.try_get_mut::<Recognition>() else {
        return Ok(());
    };
    let mut arrived = Vec::new();
    for (&base, pending) in &mut recognition.pending {
        while let Some(found) = poll(&mut pending.theora) {
            arrived.push((base, found));
        }
        while let Some(Some(found)) = poll(&mut pending.inflate) {
            arrived.push((base, Some(found)));
        }
    }
    if !arrived.is_empty() {
        machine.visit_context(None, |e| {
            for (base, found) in arrived {
                apply(e, base, found);
            }
        })?;
    }
    let pending = &mut machine.ext.get_mut::<Recognition>().pending;
    pending.retain(|_, pending| pending.theora.is_some() || pending.inflate.is_some());
    Ok(())
}

/// `None` is the end of the Theora worker's results.
fn apply(e: &mut Env<'_>, base: u32, found: Option<Found>) {
    let result = match found {
        Some(Found::Creator(creator)) => hold(e, base, &creator),
        Some(Found::Theora(result)) => {
            release(e, base);
            result.and_then(|found| found.map_or(Ok(()), |found| theora::bind(e, *found)))
        }
        Some(Found::Inflate(found)) => inflate::bind(e, found),
        None => {
            release(e, base);
            Ok(())
        }
    };
    if let Err(error) = result {
        mdct::rejected(e.ext, error);
    }
}

/// Whether the guest still has the code a worker saw.
pub(super) fn unchanged(e: &Env<'_>, (entry, bytes): &Body) -> bool {
    let mut current = vec![0; bytes.len()];
    e.cpu.read(*entry, &mut current).is_ok() && current == *bytes
}

/// Makes calls of `creator` wait for the proof.
fn hold(e: &mut Env<'_>, base: u32, creator: &Body) -> Result<(), String> {
    let (entry, bytes) = creator;
    if e.sys.redirects.contains_key(entry) || !unchanged(e, creator) {
        return Ok(());
    }
    let name = format!("wait_{entry:08x}");
    let thunk = e.sys.thunks.publish(e.cpu, MODULE, &name);
    let thunk = thunk.map_err(|error| error.to_string())?;
    let recognition = e.ext.get_mut::<Recognition>();
    if let Some(pending) = recognition.pending.get_mut(&base) {
        pending.waiting.push(*entry);
        let redirect = (thunk, bytes.as_slice().into());
        e.sys.redirects.insert(*entry, redirect);
        retranslate(e.cpu, *entry)?;
    }
    Ok(())
}

fn release(e: &mut Env<'_>, base: u32) {
    let pending = e.ext.get_mut::<Recognition>().pending.get_mut(&base);
    for entry in pending.map_or_else(Vec::new, |pending| std::mem::take(&mut pending.waiting)) {
        e.sys.redirects.remove(&entry);
        // Unreadable code has no translation to drop.
        let _ = retranslate(e.cpu, entry);
    }
}

/// Waits for the proof of the image holding the called function, then calls
/// it again: now it is bound, or guest code.
fn wait(e: &mut Env<'_>) -> Outcome {
    let entry = e.sys.thunks.get(e.thunk).f.data as u32;
    let pending = &mut e.ext.get_mut::<Recognition>().pending;
    let held = pending
        .iter_mut()
        .find(|(_, pending)| pending.waiting.contains(&entry));
    // The proof may have ended after the thread got here and before it ran on.
    if let Some((&base, pending)) = held {
        let results = pending.theora.take();
        for found in results.into_iter().flatten() {
            apply(e, base, Some(found));
        }
        release(e, base);
    }
    original(e, entry)
}

pub(super) fn host_fn(module: &str, name: &str) -> Option<HostFn> {
    if module != MODULE {
        return None;
    }
    Some(HostFn {
        conv: Conv::Cdecl { argc: 0 },
        handler: wait,
        data: u32::from_str_radix(name.strip_prefix("wait_")?, 16)
            .ok()?
            .into(),
        leaf: None,
        trace: false,
        guest: None,
    })
}

/// Takes only the function that creates a decoder from the worker.
#[cfg(test)]
pub(super) fn hold_creator(e: &mut Env<'_>, base: u32) {
    let pending = &e.ext.get::<Recognition>().pending[&base];
    let found = pending.theora.as_ref().unwrap().recv().unwrap();
    assert!(matches!(found, Found::Creator(_)));
    apply(e, base, Some(found));
}

/// Binds everything the workers find, however long they take.
#[cfg(test)]
pub(super) fn settle(e: &mut Env<'_>) {
    let Some(recognition) = e.ext.try_get_mut::<Recognition>() else {
        return;
    };
    for base in recognition.pending.keys().copied().collect::<Vec<_>>() {
        let recognition = e.ext.get_mut::<Recognition>();
        let pending = recognition.pending.get_mut(&base).unwrap();
        let results = [pending.theora.take(), pending.inflate.take()];
        for found in results.into_iter().flatten().flatten() {
            apply(e, base, Some(found));
        }
        release(e, base);
        e.ext.get_mut::<Recognition>().pending.remove(&base);
    }
}

#[cfg(test)]
#[path = "../../tests/codec/recognition.rs"]
mod tests;
