//! Test adapters for the native executor; absent from ordinary builds.
use super::{Gpu, Image, stream};
use crate::frame::{
    Region,
    test_support::{CapturePresenter, CapturedFrame},
};
use crate::gpu::{Error, GpuBackend};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc::Receiver,
    time::Duration,
};

pub(super) struct Frames {
    receiver: Receiver<CapturedFrame>,
    frames: RefCell<Vec<CapturedFrame>>,
    next: Cell<usize>,
}
#[derive(Clone)]
pub struct Frame {
    source: Rc<Frames>,
    index: usize,
    serial: u64,
    damage: Region,
}
impl Frames {
    fn get(&self, index: usize) -> std::cell::Ref<'_, CapturedFrame> {
        let mut frames = self.frames.borrow_mut();
        while frames.len() <= index {
            frames.push(self.receiver.recv_timeout(Duration::from_secs(20)).unwrap());
        }
        drop(frames);
        std::cell::Ref::map(self.frames.borrow(), |frames| &frames[index])
    }
    fn reserve(&self) -> usize {
        let index = self.next.get();
        self.next.set(index + 1);
        index
    }
}
impl Frame {
    pub fn pixels(&self, _: &mut Gpu) -> Vec<u8> {
        let frame = self.source.get(self.index);
        assert_eq!(frame.pixels.frames, self.serial);
        assert_eq!(frame.damage, self.damage);
        frame.pixels.bgra.clone()
    }
}

/// Captures software publications, with their damage, into the front's
/// existing snapshot assertions.
pub struct SurfaceCapture {
    gpu: Gpu,
    published: u64,
}
impl SurfaceCapture {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            gpu: request(!cfg!(any(target_vendor = "apple", target_os = "android")))?,
            published: 0,
        })
    }
    pub fn update(&mut self, surfaces: &mut crate::surface::SurfaceStore) {
        let source = self.gpu.execution.capture.borrow();
        let source = source.as_ref().unwrap();
        while self.published < surfaces.stats.published_frames {
            let frame = source.get(source.reserve());
            let pixels = &frame.pixels;
            // The guest's own screen: its windows over the frame.
            let mut bgra = pixels.bgra.clone();
            for window in frame.windows.iter() {
                let crate::frame::WindowPixels::Software(window_pixels) = &window.pixels else {
                    continue;
                };
                for row in 0..window.height as i32 {
                    let y = window.at.1 + row;
                    if !(0..pixels.height as i32).contains(&y) {
                        continue;
                    }
                    for column in 0..window.width as i32 {
                        let x = window.at.0 + column;
                        if (0..pixels.width as i32).contains(&x) {
                            let from = (row * window.width as i32 + column) as usize * 4;
                            let to = (y * pixels.width as i32 + x) as usize * 4;
                            bgra[to..to + 4].copy_from_slice(&window_pixels[from..from + 4]);
                        }
                    }
                }
            }
            crate::surface::Presenter::present(
                &mut surfaces.presenter,
                crate::surface::FrameView {
                    width: pixels.width,
                    height: pixels.height,
                    pitch: pixels.width * 4,
                    bgra: &bgra,
                    serial: pixels.frames,
                },
            )
            .unwrap();
            surfaces.presenter.damage = frame.damage.clone();
            self.published += 1;
        }
    }
}

pub fn request(fallback: bool) -> Result<Gpu, Error> {
    if let Some(execution) = super::EXECUTION.with(|cached| cached.borrow().upgrade()) {
        assert!(
            execution.capture.borrow().is_some(),
            "capture must precede other facades"
        );
        return Gpu::facade(execution, None);
    }
    let (presenter, receiver) = CapturePresenter::new();
    let (device, queue) = adv_gpu::Device::open(&adv_gpu::queue::DeviceOptions {
        software: fallback,
        validation: !cfg!(target_os = "android"),
        // Damage counts must not depend on the tile size of the test device.
        render_area_granularity: Some((1, 1)),
        ..Default::default()
    })
    .map_err(super::record::gpu_error)?;
    let gpu = Gpu::request_with_presenter(device, queue, Box::new(presenter))?;
    *gpu.execution.capture.borrow_mut() = Some(Rc::new(Frames {
        receiver,
        frames: RefCell::new(Vec::new()),
        next: Cell::new(0),
    }));
    Ok(gpu)
}
pub fn request_backend(fallback: bool, _: GpuBackend) -> Result<Gpu, Error> {
    request(fallback)
}
pub fn present(
    gpu: &mut Gpu,
    image: &Image,
    damage: Option<Region>,
    serial: u64,
) -> Result<Frame, Error> {
    let damage = damage.unwrap_or_else(|| Region::whole((image.width(), image.height())));
    gpu.present(
        image,
        damage.clone(),
        serial,
        std::sync::Arc::from([]),
        std::sync::Arc::from([]),
    )?;
    let source = gpu.execution.capture.borrow().as_ref().unwrap().clone();
    let index = source.reserve();
    Ok(Frame {
        source,
        index,
        serial,
        damage,
    })
}
pub fn completed_frame(
    gpu: &mut Gpu,
    image: Image,
    damage: Option<Region>,
    serial: u64,
) -> Result<Frame, Error> {
    present(gpu, &image, damage, serial)
}
pub use stream::SubmissionPause;
pub fn pause_submissions(gpu: &Gpu) -> Result<SubmissionPause, Error> {
    gpu.stream.0.borrow().pause_submissions()
}
pub fn destroy(gpu: &Gpu) {
    gpu.execution
        .owner
        .failure
        .set("authored device loss".into())
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // spec: GFX-REC-1
    fn pause_and_device_loss_apply_to_every_facade_on_the_execution() {
        let mut gpu = request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let child = gpu.fork().unwrap();
        let target = gpu.target(2, 2, false).unwrap();
        gpu.clear(&target, Some([1., 0., 0., 1.]), None).unwrap();
        let pause = pause_submissions(&child).unwrap();
        assert!(matches!(pause_submissions(&gpu), Err(Error::Busy)));
        assert!(matches!(
            gpu.readback(&target.image, None),
            Err(Error::Busy)
        ));
        assert!(matches!(
            present(&mut gpu, &target.image, None, 1),
            Err(Error::Busy)
        ));
        drop(pause);
        let frame = present(&mut gpu, &target.image, None, 1).unwrap();
        assert_eq!(frame.pixels(&mut gpu), [0, 0, 255, 255].repeat(4));
        destroy(&child);
        assert!(matches!(gpu.check(), Err(Error::Device(_))));
        assert!(matches!(child.check(), Err(Error::Device(_))));
    }

    // spec: WINE-GFX-10
    #[test]
    fn window_planes_show_over_a_native_base_and_leave_it_again() {
        struct Flat(Vec<u8>);
        impl crate::surface::SurfaceMemory for Flat {
            fn read(&self, at: u32, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
                let at = at as usize;
                Ok(std::borrow::Cow::Borrowed(&self.0[at..at + len]))
            }
            fn write(&mut self, _: u32, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn writable(&self, _: u32, _: usize) -> Result<(), String> {
                Ok(())
            }
            fn copy(&mut self, _: u32, _: u32, _: usize) -> Result<(), String> {
                unreachable!()
            }
        }
        const BLUE: [u8; 4] = [255, 0, 0, 255];
        const RED: [u8; 4] = [0, 0, 255, 255];
        let mut gpu = request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let mut store =
            crate::surface::SurfaceStore::new(8, 4, 16, 65520, Default::default()).unwrap();
        let target = gpu.target(8, 4, false).unwrap();
        let whole = crate::surface::Rect {
            x: 0,
            y: 0,
            w: 8,
            h: 4,
        };
        gpu.upload(&target.image, whole, 32, &BLUE.repeat(32))
            .unwrap();
        let base = store.insert_native(target).unwrap();
        // A 2 × 2 window at (7, 1), its right column past the base's right
        // edge, shows as a layer of its own over the unchanged base.
        let memory = Flat(RED.repeat(4));
        let plane = crate::surface::Plane {
            id: 9,
            source: crate::surface::PlaneSource::Guest {
                pixels: 0,
                pitch: 8,
            },
            x: 7,
            y: 1,
            width: 2,
            height: 2,
            layered: false,
        };
        store.set_planes(vec![plane], &[], (8, 4), &memory).unwrap();
        store.present_native(base, None, &mut gpu).unwrap();
        let frames = gpu.execution.capture.borrow().clone().unwrap();
        let shown = frames.get(0);
        assert_eq!(shown.pixels.bgra, BLUE.repeat(32));
        let [window] = &shown.windows[..] else {
            panic!("one window layer")
        };
        assert_eq!(
            (window.id, window.at, window.width, window.height),
            (9, (7, 1), 2, 2)
        );
        assert_eq!(
            window.pixels,
            crate::frame::WindowPixels::Software(RED.repeat(4).into())
        );
        drop(shown);
        // Closing it while the guest presents nothing shows the base alone,
        // without redrawing it.
        store.set_planes(Vec::new(), &[], (8, 4), &memory).unwrap();
        store.present_planes(0, &memory).unwrap();
        let shown = frames.get(1);
        assert!(shown.windows.is_empty() && shown.damage.is_empty());
        assert_eq!(shown.pixels.bgra, BLUE.repeat(32));
    }

    // spec: WINE-GFX-10
    #[test]
    fn native_window_plane_snapshots_gpu_surface_over_base() {
        struct Flat(Vec<u8>);
        impl crate::surface::SurfaceMemory for Flat {
            fn read(&self, at: u32, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
                let at = at as usize;
                Ok(std::borrow::Cow::Borrowed(&self.0[at..at + len]))
            }
            fn write(&mut self, _: u32, _: &[u8]) -> Result<(), String> {
                unreachable!()
            }
            fn writable(&self, _: u32, _: usize) -> Result<(), String> {
                Ok(())
            }
            fn copy(&mut self, _: u32, _: u32, _: usize) -> Result<(), String> {
                unreachable!()
            }
        }
        const BLUE: [u8; 4] = [255, 0, 0, 255];
        const RED: [u8; 4] = [0, 0, 255, 255];
        let mut gpu = request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let mut store =
            crate::surface::SurfaceStore::new(8, 4, 16, 65520, Default::default()).unwrap();
        let base_target = gpu.presentation_target(8, 4, false).unwrap();
        gpu.clear(&base_target, Some([0., 0., 1., 1.]), None)
            .unwrap();
        let base = store.insert_native(base_target.clone()).unwrap();

        let dialog_target = gpu.presentation_target(4, 2, false).unwrap();
        gpu.clear(&dialog_target, Some([1., 0., 0., 1.]), None)
            .unwrap();
        let dialog = store.insert_native(dialog_target.clone()).unwrap();
        let memory = Flat(Vec::new());

        store.snapshot_plane(dialog).unwrap();
        let plane_v1 = crate::surface::Plane {
            id: 20,
            source: crate::surface::PlaneSource::Native {
                surface: dialog,
                generation: 1,
            },
            x: 2,
            y: 1,
            width: 4,
            height: 2,
            layered: false,
        };
        store
            .set_planes(vec![plane_v1], &[], (8, 4), &memory)
            .unwrap();
        store.present_native(base, None, &mut gpu).unwrap();
        let frames = gpu.execution.capture.borrow().clone().unwrap();
        let shown = frames.get(0);
        let [window] = &shown.windows[..] else {
            panic!("expected one native window layer")
        };
        assert_eq!(
            (window.id, window.at, window.width, window.height),
            (20, (2, 1), 4, 2)
        );
        let crate::frame::WindowPixels::Gpu(ref first_image) = window.pixels else {
            panic!("expected GPU window pixels")
        };
        let first_id = first_image.id();
        let first_version = window.version;
        drop(shown);

        // Same generation keeps the cached snapshot image without republishing.
        store
            .set_planes(vec![plane_v1], &[], (8, 4), &memory)
            .unwrap();
        let before = store.stats.presentations;
        store.present_planes(0, &memory).unwrap();
        assert_eq!(store.stats.presentations, before);

        // Drawing the next frame must not change either published window.
        gpu.clear(&dialog_target, Some([0., 1., 0., 1.]), None)
            .unwrap();
        gpu.clear(&base_target, Some([0., 1., 0., 1.]), None)
            .unwrap();
        let moved = crate::surface::Plane { x: 3, ..plane_v1 };
        store.set_planes(vec![moved], &[], (8, 4), &memory).unwrap();
        store.present_planes(0, &memory).unwrap();
        let shown = frames.get(1);
        assert_eq!(shown.pixels.bgra, BLUE.repeat(32));
        assert_eq!(shown.windows[0].at, (3, 1));
        assert_eq!(shown.windows[0].version, first_version);
        assert!(
            matches!(&shown.windows[0].pixels, crate::frame::WindowPixels::Gpu(i) if i.id() == first_id)
        );
        drop(shown);
        let resized = crate::surface::Plane { width: 2, ..moved };
        store
            .set_planes(vec![resized], &[], (8, 4), &memory)
            .unwrap();
        store.present_planes(0, &memory).unwrap();
        let shown = frames.get(2);
        let crate::frame::WindowPixels::Gpu(image) = &shown.windows[0].pixels else {
            panic!()
        };
        let mut read = gpu
            .readback(&Image::from_native(image.clone()), None)
            .unwrap();
        read.take_completion_job().unwrap()();
        assert_eq!(read.poll().unwrap().unwrap(), RED.repeat(4));
        drop(shown);

        // Bumping generation snapshots a fresh GPU image and republishes over the base.
        store.snapshot_plane(dialog).unwrap();
        let plane_v2 = crate::surface::Plane {
            source: crate::surface::PlaneSource::Native {
                surface: dialog,
                generation: 2,
            },
            ..plane_v1
        };
        store
            .set_planes(vec![plane_v2], &[], (8, 4), &memory)
            .unwrap();
        store.present_planes(0, &memory).unwrap();
        let shown = frames.get(3);
        let [window] = &shown.windows[..] else {
            panic!("expected updated native window layer")
        };
        let crate::frame::WindowPixels::Gpu(ref second_image) = window.pixels else {
            panic!("expected GPU window pixels")
        };
        assert_ne!(second_image.id(), first_id);
        assert!(window.version > first_version);
        drop(shown);

        // Removing the plane leaves the base intact with no window layers.
        store.set_planes(Vec::new(), &[], (8, 4), &memory).unwrap();
        store.present_planes(0, &memory).unwrap();
        let shown = frames.get(4);
        assert!(shown.windows.is_empty());
        assert_eq!(shown.pixels.bgra, BLUE.repeat(32));
        drop(shown);
        store.present_native_stored(dialog).unwrap();
        assert_eq!(frames.get(5).pixels.bgra, [0, 255, 0, 255].repeat(8));
        store
            .replace_native(dialog, gpu.presentation_target(4, 2, false).unwrap())
            .unwrap();
        assert!(store.present_native_stored(dialog).is_err());
        assert_eq!(store.base_source(), None);
    }

    // spec: MEDIA-VIDEO-4
    #[cfg(feature = "media")]
    #[test]
    fn video_layers_reach_the_native_display_without_a_game_present() {
        struct Flat(Vec<u8>);
        impl crate::surface::SurfaceMemory for Flat {
            fn read(&self, at: u32, len: usize) -> Result<std::borrow::Cow<'_, [u8]>, String> {
                let at = at as usize;
                Ok(std::borrow::Cow::Borrowed(&self.0[at..at + len]))
            }
            fn write(&mut self, at: u32, data: &[u8]) -> Result<(), String> {
                self.0[at as usize..at as usize + data.len()].copy_from_slice(data);
                Ok(())
            }
            fn writable(&self, _: u32, _: usize) -> Result<(), String> {
                Ok(())
            }
            fn copy(&mut self, src: u32, dst: u32, len: usize) -> Result<(), String> {
                self.0
                    .copy_within(src as usize..src as usize + len, dst as usize);
                Ok(())
            }
        }
        let _gpu = request(!cfg!(any(target_vendor = "apple", target_os = "android"))).unwrap();
        let mut decoder = crate::media::Decoder::open_memory(
            include_bytes!("../../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg")
                .to_vec(),
        )
        .unwrap();
        let mut samples = (0..1_000_000)
            .step_by(40_000)
            .filter_map(|time| decoder.frame_at(time).unwrap().video);
        let video = samples.next().unwrap();
        let next = samples.next().unwrap();
        let source = crate::surface::Rect {
            x: 0,
            y: 0,
            w: video.width,
            h: video.height,
        };
        let mut memory = Flat(vec![0; 1 << 16]);
        let mut store =
            crate::surface::SurfaceStore::new(8, 8, 16, 65520, Default::default()).unwrap();
        let canvas = crate::surface::Rect {
            x: 0,
            y: 0,
            w: 8,
            h: 8,
        };
        let layer = crate::surface::VideoLayer {
            frame: video.into_surface(),
            source,
            destination: crate::surface::BlitRect {
                x: 0,
                y: 0,
                w: 8,
                h: 8,
            },
            background: None,
            clip: canvas,
            canvas: (8, 8),
            visible: true,
            hide_cursor: false,
        };
        store
            .set_video_layer(7, Some(layer.clone()), &memory)
            .unwrap();
        let execution = super::super::EXECUTION
            .with(|cached| cached.borrow().upgrade())
            .unwrap();
        let frames = execution.capture.borrow().clone().unwrap();
        assert_eq!(frames.get(0).video, [7]);
        store.set_video_layer(7, None, &memory).unwrap();
        assert!(frames.get(1).video.is_empty());

        let base = store
            .create(
                8,
                8,
                false,
                crate::surface::PixelFormat::Bgra32,
                &mut memory,
            )
            .unwrap();
        store.present(base, &memory, store[base].rect()).unwrap();
        assert!(frames.get(2).video.is_empty());
        store
            .set_video_layer(
                7,
                Some(crate::surface::VideoLayer {
                    frame: next.into_surface(),
                    ..layer
                }),
                &memory,
            )
            .unwrap();
        assert_eq!(frames.get(3).video, [7]);
        store.delete(base);
        store.set_video_layer(7, None, &memory).unwrap();
        assert!(frames.get(4).video.is_empty());
    }
}
