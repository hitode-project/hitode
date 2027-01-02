//! Core Animation compositor (macOS, iOS, HOST-VIEW-11). Presentable
//! IOSurfaces become layer contents in a commit that runs on the main thread
//! the moment the GPU finishes their writes: the queue's main notifier calls
//! it, so no thread polls or waits. A replaced surface is released once the
//! replacing commit ran and Core Animation no longer uses it.

use super::*;
use crate::Rect;
use crate::plan::{HostLayer, Layer};
use adv_gpu::present::Export;
use adv_gpu::queue::MainNotifier;
use dispatch2::{DispatchQueue, DispatchTime, MainThreadBound};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGColor;
use objc2_io_surface::IOSurfaceRef;
use objc2_quartz_core::{
    CALayer, CATransaction, kCAFilterLinear, kCAFilterNearest, kCAGravityResize,
};
use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct LayerCompositor {
    caps: CompositorCaps,
    notifier: MainNotifier,
    /// Moved into the last main-thread closure on drop, so the tree is
    /// never dropped off the main thread (which would sync to it).
    tree: ManuallyDrop<Arc<MainThreadBound<RefCell<Tree>>>>,
    shared: Arc<Mutex<Shared>>,
    /// Each layer's image: the serial that brought it, its size, and its surface.
    showing: Vec<(u64, LayerId, (u32, u32), Surface)>,
    /// Replaced images: their serial, the serial whose commit replaced them,
    /// their layer, and their surface (held until the system compositor drops
    /// its IOSurface use count).
    retired: Vec<(u64, u64, LayerId, Surface)>,
    /// The newest acquire token: every commit waits for it, so commits run in
    /// serial order even when a present brings no image.
    last: Token,
    /// Latest committed serial seen by `drain`, to reset recheck backoff on progress.
    last_committed: u64,
    /// Adaptive `is_in_use()` recheck step (`1 ms -> 2 ms -> 4 ms`, capped at 4 ms).
    recheck_step: u8,
}

#[derive(Default)]
struct Shared {
    committed: u64,
    presented: Vec<Presented>,
    wake: Option<Wake>,
    recheck_deadline: Option<Instant>,
    recheck_generation: u64,
    scale: f64,
}

impl Shared {
    /// Schedules or tightens a recheck deadline. Returns `Some(generation)`
    /// when a new timer should be armed (either none is pending or `target`
    /// is earlier than the currently armed deadline).
    fn arm_recheck(&mut self, target: Instant) -> Option<u64> {
        self.wake.as_ref()?;
        if self
            .recheck_deadline
            .is_some_and(|existing| existing <= target)
        {
            return None;
        }
        self.recheck_generation = self.recheck_generation.wrapping_add(1);
        self.recheck_deadline = Some(target);
        Some(self.recheck_generation)
    }

    /// Fires a scheduled timer callback if `generation` is still current.
    fn fire_recheck(&mut self, generation: u64) -> Option<Wake> {
        if self.recheck_generation != generation {
            return None;
        }
        self.recheck_deadline = None;
        self.wake.clone()
    }
}

/// Layer state, touched only on the main thread.
struct Tree {
    root: Retained<CALayer>,
    placements: Vec<Placement>,
    background: Option<[f32; 3]>,
    scale: f64,
    layers: Vec<(LayerId, Retained<CALayer>)>,
}

#[derive(PartialEq)]
struct Placement {
    id: LayerId,
    /// Normalized source rectangle.
    crop: CGRect,
    /// Destination in pixels, top left origin.
    dst: Rect,
    nearest: bool,
    color: Option<[f32; 4]>,
    z: f64,
}

struct Commit {
    background: [f32; 3],
    placements: Vec<Placement>,
    contents: Vec<(LayerId, Surface)>,
}

#[derive(Clone)]
struct Surface(CFRetained<IOSurfaceRef>);
// SAFETY: IOSurfaces are thread-safe; the reference only travels to the main
// thread, which hands it to Core Animation.
unsafe impl Send for Surface {}

impl LayerCompositor {
    /// `root` becomes the letterbox: its background is `Layers::background`,
    /// and game layers are its sublayers. `scale` converts pixels to points.
    pub fn new(
        root: Retained<CALayer>,
        scale: f64,
        notifier: MainNotifier,
        mut caps: CompositorCaps,
        mtm: MainThreadMarker,
    ) -> Self {
        root.setOpaque(true);
        caps.yuv_layers = true;
        caps.warm_buffers = caps.warm_buffers.max(3);
        Self {
            caps,
            notifier,
            tree: ManuallyDrop::new(Arc::new(MainThreadBound::new(
                RefCell::new(Tree {
                    root,
                    placements: vec![],
                    background: None,
                    scale,
                    layers: vec![],
                }),
                mtm,
            ))),
            shared: Arc::new(Mutex::new(Shared {
                scale,
                ..Default::default()
            })),
            showing: vec![],
            retired: vec![],
            last: Token(0),
            last_committed: 0,
            recheck_step: 0,
        }
    }
}

impl Compositor for LayerCompositor {
    fn set_waker(&mut self, wake: Wake) {
        self.shared.lock().unwrap().wake = Some(wake);
    }
    fn set_scale(&mut self, scale: f64) {
        self.shared.lock().unwrap().scale = scale;
        let (tree, shared) = (Arc::clone(&self.tree), self.shared.clone());
        self.notifier.on_complete(
            self.last,
            Box::new(move || {
                let mtm = MainThreadMarker::new().unwrap();
                let scale = shared.lock().unwrap().scale;
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                let mut tree = tree.get(mtm).borrow_mut();
                if tree.scale != scale {
                    tree.place(scale);
                }
                CATransaction::commit();
            }),
        );
    }
    fn detach(&mut self) -> Option<Fence> {
        let (send, done) = std::sync::mpsc::sync_channel(1);
        let tree = Arc::clone(&self.tree);
        self.notifier.on_complete(
            self.last,
            Box::new(move || {
                let mtm = MainThreadMarker::new().expect("detach runs through the main notifier");
                tree.get(mtm).borrow_mut().clear(Box::new(move || {
                    send.send(()).unwrap();
                }));
            }),
        );
        done.recv().unwrap();
        self.retired.clear();
        self.showing.clear();
        self.last_committed = 0;
        self.recheck_step = 0;
        None
    }

    fn caps(&self) -> CompositorCaps {
        self.caps.clone()
    }

    fn present(
        &mut self,
        layers: &Layers,
        _damage: &Tiles,
        images: &mut [AcquiredImage],
        serial: u64,
        _at: Instant,
    ) -> Result<(), Error> {
        let mut contents = Vec::with_capacity(images.len());
        for image in images.iter() {
            let Export::IoSurface(surface, _) = image.image.export() else {
                unreachable!("Apple presentable buffers are IOSurfaces")
            };
            // SAFETY: the export is a live IOSurfaceRef borrowed from the image.
            let surface = Surface(unsafe { CFRetained::retain(surface.cast::<IOSurfaceRef>()) });
            contents.push((image.layer, surface.clone()));
            self.last = self.last.max(image.acquire);
            let size = image.image.image().desc().size;
            let shown = (serial, image.layer, (size.width, size.height), surface);
            match self
                .showing
                .iter_mut()
                .find(|(_, l, _, _)| *l == image.layer)
            {
                Some(old) => {
                    let (since, layer, _, surface) = std::mem::replace(old, shown);
                    self.retired.push((since, serial, layer, surface));
                }
                None => self.showing.push(shown),
            }
        }
        // A video or window that left the frame retires with its layer.
        let gone = self.showing.extract_if(.., |(_, layer, _, _)| {
            matches!(layer, LayerId::Video(v) if !layers.video.iter().any(|(id, _)| id == v))
                || matches!(layer, LayerId::Window(w) if !layers.windows.iter().any(|(id, _)| id == w))
                || matches!(layer, LayerId::Host(HostLayer::Damage) if !layers.host.contains(&HostLayer::Damage))
        });
        self.retired
            .extend(gone.map(|(since, layer, _, surface)| (since, serial, layer, surface)));
        let size = |id: LayerId| {
            self.showing
                .iter()
                .find(|(_, layer, _, _)| *layer == id)
                .map(|(_, _, size, _)| *size)
        };
        let mut placements = Vec::new();
        let mut place = |id: LayerId, layer: &Layer, z: f64| {
            if let Some((w, h)) = size(id) {
                let (w, h) = (f64::from(w), f64::from(h));
                let c = layer.crop;
                placements.push(Placement {
                    id,
                    crop: if let Some([x, y, w, h]) = layer.source_uv {
                        rect(x as f64, y as f64, w as f64, h as f64)
                    } else {
                        rect(
                            c.x as f64 / w,
                            c.y as f64 / h,
                            c.w as f64 / w,
                            c.h as f64 / h,
                        )
                    },
                    dst: layer.dst,
                    nearest: layer.nearest,
                    color: None,
                    z,
                });
            }
        };
        place(LayerId::Base, &layers.base, 0.);
        for (i, (id, layer)) in layers.video.iter().enumerate() {
            place(LayerId::Video(*id), layer, (i * 2 + 2) as f64);
        }
        let windows = layers.video.len() * 2 + 3;
        for (i, (id, layer)) in layers.windows.iter().enumerate() {
            place(LayerId::Window(*id), layer, (windows + i) as f64);
        }
        if layers.host.contains(&HostLayer::Damage)
            && let Some(size) = size(LayerId::Host(HostLayer::Damage))
        {
            place(
                LayerId::Host(HostLayer::Damage),
                &crate::damage::layer(size),
                (windows + layers.windows.len()) as f64,
            );
        }
        for (id, dst, color) in &layers.solids {
            let z = layers.video.iter().position(|(v, _)| v == id).unwrap() * 2 + 1;
            placements.push(Placement {
                id: LayerId::VideoBackground(*id),
                crop: rect(0., 0., 1., 1.),
                dst: *dst,
                nearest: false,
                color: Some(*color),
                z: z as f64,
            });
        }
        let commit = Commit {
            background: layers.background,
            placements,
            contents,
        };
        let (tree, shared) = (Arc::clone(&self.tree), self.shared.clone());
        self.notifier.on_complete(
            self.last,
            Box::new(move || {
                let mtm = MainThreadMarker::new().expect("main notifier off the main thread");
                let scale = shared.lock().unwrap().scale;
                tree.get(mtm).borrow_mut().apply(
                    commit,
                    scale,
                    mtm,
                    Box::new(move || {
                        let mut shared = shared.lock().unwrap();
                        shared.committed = serial;
                        shared.presented.push(Presented {
                            serial,
                            latched: Some(Instant::now()),
                            shown: None,
                        });
                        let wake = shared.wake.clone();
                        drop(shared);
                        if let Some(wake) = wake {
                            wake();
                        }
                    }),
                );
            }),
        );
        Ok(())
    }

    fn drain(&mut self, presented: &mut Vec<Presented>, released: &mut Vec<Released>) {
        let committed = {
            let mut shared = self.shared.lock().unwrap();
            presented.append(&mut shared.presented);
            shared.committed
        };
        let committed_advanced = committed > self.last_committed;
        self.last_committed = committed;
        // A CATransaction completion block fires when the client commits the
        // transaction, before WindowServer finishes scanning out the previous
        // IOSurface. Hold retired surfaces until their system use count drops
        // to zero so pooled reuse cannot overwrite a buffer still on screen.
        let before_released = released.len();
        let done = self.retired.extract_if(.., |(_, by, _, surface)| {
            *by <= committed && !surface.0.is_in_use()
        });
        released.extend(done.map(|(serial, _, layer, _)| Released {
            serial,
            layer,
            fence: None,
        }));
        let released_any = released.len() > before_released;
        // WindowServer provides no push notification when an IOSurface leaves
        // scanout. During steady 60 fps triple buffering, `Display::present()`
        // already drains released surfaces on the next frame, so use a coarse
        // 100 ms idle-reclaim timer unless retired depth exceeds the warm pool
        // or a blocked caller explicitly invokes `request_fast_recheck()`.
        let committed_in_use = self
            .retired
            .iter()
            .filter(|(_, by, _, _)| *by <= committed)
            .count();
        if committed_in_use > 0 {
            if committed_advanced || released_any {
                self.recheck_step = 0;
            }
            self.schedule_recheck(committed_in_use >= usize::from(self.caps.warm_buffers));
        } else {
            self.recheck_step = 0;
        }
    }

    fn request_fast_recheck(&mut self) {
        let committed = self.shared.lock().unwrap().committed;
        if self.retired.iter().any(|(_, by, _, _)| *by <= committed) {
            self.schedule_recheck(true);
        }
    }
}

fn recheck_delay_ns(step: u8) -> i64 {
    match step {
        0 => 1_000_000,
        1 => 2_000_000,
        _ => 4_000_000,
    }
}

impl LayerCompositor {
    fn schedule_recheck(&mut self, pressurized: bool) {
        let delay_ns = if pressurized {
            let delay = recheck_delay_ns(self.recheck_step);
            self.recheck_step = self.recheck_step.saturating_add(1).min(2);
            delay
        } else {
            100_000_000
        };
        let target = Instant::now() + Duration::from_nanos(delay_ns as u64);
        let generation = {
            let mut shared = self.shared.lock().unwrap();
            let Some(generation) = shared.arm_recheck(target) else {
                return;
            };
            generation
        };
        let shared = Arc::downgrade(&self.shared);
        // Adaptive 1 ms -> 2 ms -> 4 ms recheck catches scanout release quickly
        // during 60 fps bursts without spinning, and can supersede a coarse
        // 100 ms idle-reclaim timer if pool pressure arrives before it fires.
        let when = DispatchTime::NOW.time(delay_ns);
        let _ = DispatchQueue::main().after(when, move || {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let wake = shared.lock().unwrap().fire_recheck(generation);
            if let Some(wake) = wake {
                wake();
            }
        });
    }
}

impl Drop for LayerCompositor {
    /// Empties the layers on the main thread after the last commit. Nothing
    /// here waits, so a main thread that tears the window down while this
    /// thread drops cannot deadlock. Core Animation retains the surfaces it
    /// still shows.
    fn drop(&mut self) {
        // SAFETY: `tree` is not used after this.
        let tree = unsafe { ManuallyDrop::take(&mut self.tree) };
        self.notifier.on_complete(
            self.last,
            Box::new(move || {
                let mtm = MainThreadMarker::new().expect("main notifier off the main thread");
                tree.get(mtm).borrow_mut().clear(Box::new(|| {}));
            }),
        );
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

impl Tree {
    fn apply(
        &mut self,
        commit: Commit,
        scale: f64,
        mtm: MainThreadMarker,
        done: Box<dyn FnOnce() + Send>,
    ) {
        if commit.contents.is_empty()
            && self.background == Some(commit.background)
            && self.placements == commit.placements
            && self.scale == scale
        {
            done();
            return;
        }
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        if self.background != Some(commit.background) {
            let [r, g, b] = commit.background.map(f64::from);
            self.root
                .setBackgroundColor(Some(&CGColor::new_srgb(r, g, b, 1.)));
            self.background = Some(commit.background);
        }
        if self.placements != commit.placements {
            // Videos that left the frame go; an absent base hides.
            self.layers.retain(|(id, layer)| {
                let placed = commit.placements.iter().any(|p| p.id == *id);
                layer.setHidden(!placed);
                if !placed
                    && matches!(
                        id,
                        LayerId::Video(_)
                            | LayerId::VideoBackground(_)
                            | LayerId::Window(_)
                            | LayerId::Host(HostLayer::Damage)
                    )
                {
                    layer.removeFromSuperlayer();
                    return false;
                }
                true
            });
            for placement in &commit.placements {
                let layer = self.layer(placement.id, mtm);
                layer.setContentsRect(placement.crop);
                layer.setZPosition(placement.z);
                if let Some([r, g, b, a]) = placement.color {
                    layer.setBackgroundColor(Some(&CGColor::new_srgb(
                        r as f64, g as f64, b as f64, a as f64,
                    )));
                }

                unsafe {
                    layer.setMagnificationFilter(if placement.nearest {
                        kCAFilterNearest
                    } else {
                        kCAFilterLinear
                    });
                }
            }
            self.placements = commit.placements;
            self.place(scale);
        } else if self.scale != scale {
            self.place(scale);
        }
        for (id, surface) in commit.contents {
            let layer = self.layer(id, mtm);
            // SAFETY: IOSurfaceRef is a supported layer contents object.
            unsafe {
                layer.setContents(Some(
                    &*(CFRetained::as_ptr(&surface.0).as_ptr() as *const AnyObject),
                ))
            };
        }
        completion(done);
        CATransaction::commit();
    }
    fn place(&mut self, scale: f64) {
        self.scale = scale;
        let height = self.root.bounds().size.height;
        for p in &self.placements {
            let layer = &self.layers.iter().find(|(id, _)| *id == p.id).unwrap().1;
            let d = p.dst;
            let (w, h) = (f64::from(d.w) / scale, f64::from(d.h) / scale);
            let (x, y) = (f64::from(d.x) / scale, f64::from(d.y) / scale);
            let y = if cfg!(target_os = "macos") {
                height - y - h
            } else {
                y
            };
            layer.setFrame(rect(x, y, w, h));
        }
    }

    /// The layer for `id`, created on first use above lower layer kinds.
    fn layer(&mut self, id: LayerId, _mtm: MainThreadMarker) -> &Retained<CALayer> {
        let index = match self.layers.iter().position(|(i, _)| *i == id) {
            Some(index) => index,
            None => {
                let layer = CALayer::new();
                unsafe { layer.setContentsGravity(kCAGravityResize) };
                let opaque = !matches!(id, LayerId::Host(HostLayer::Damage) | LayerId::Window(_));
                layer.setOpaque(opaque);
                // Core Animation's contentsOpaque (HOST-VIEW-11) ignores the
                // IOSurface's alpha channel.
                if layer.respondsToSelector(sel!(setContentsOpaque:)) {
                    let _: () = unsafe { msg_send![&layer, setContentsOpaque: opaque] };
                }
                layer.setZPosition(match id {
                    LayerId::Base => 0.0,
                    LayerId::Video(_) | LayerId::VideoBackground(_) => 1.0,
                    LayerId::Window(_) => 2.0,
                    LayerId::Host(_) => 3.0,
                });
                self.root.addSublayer(&layer);
                self.layers.push((id, layer));
                self.layers.len() - 1
            }
        };
        &self.layers[index].1
    }

    fn clear(&mut self, done: Box<dyn FnOnce() + Send>) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        for (_, layer) in self.layers.drain(..) {
            layer.removeFromSuperlayer();
        }
        self.placements.clear();
        completion(done);
        CATransaction::commit();
    }
}

// CATransaction copies the block; the images remain leased until that commit completes.
fn completion(done: Box<dyn FnOnce() + Send>) {
    let done = Mutex::new(Some(done));
    let block = block2::RcBlock::new(move || {
        if let Some(done) = done.lock().unwrap().take() {
            done();
        }
    });
    unsafe {
        CATransaction::setCompletionBlock(Some(&block));
    }
}

#[cfg(test)]
mod tests {
    use super::{Shared, recheck_delay_ns};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    // spec: HOST-VIEW-11
    #[test]
    fn recheck_delay_backs_off_from_one_to_four_ms() {
        assert_eq!(recheck_delay_ns(0), 1_000_000);
        assert_eq!(recheck_delay_ns(1), 2_000_000);
        assert_eq!(recheck_delay_ns(2), 4_000_000);
        assert_eq!(recheck_delay_ns(3), 4_000_000);
    }

    // spec: HOST-VIEW-11
    #[test]
    fn pressurized_recheck_supersedes_coarse_idle_timer() {
        let mut shared = Shared {
            wake: Some(Arc::new(|| {})),
            ..Shared::default()
        };
        let now = Instant::now();
        let idle_gen = shared
            .arm_recheck(now + Duration::from_millis(100))
            .expect("initial 100 ms idle timer should arm");
        // Another equally late or later idle timer must coalesce.
        assert_eq!(shared.arm_recheck(now + Duration::from_millis(120)), None);
        // Pool pressure needs a 1 ms recheck and must supersede the 100 ms timer.
        let fast_gen = shared
            .arm_recheck(now + Duration::from_millis(1))
            .expect("1 ms pressure timer must supersede 100 ms idle timer");
        assert_ne!(fast_gen, idle_gen);
        // Stale 100 ms timer callback is ignored without clearing the active deadline.
        assert!(shared.fire_recheck(idle_gen).is_none());
        assert!(shared.recheck_deadline.is_some());
        // Current 1 ms timer fires and clears the deadline.
        assert!(shared.fire_recheck(fast_gen).is_some());
        assert!(shared.recheck_deadline.is_none());
    }
}
