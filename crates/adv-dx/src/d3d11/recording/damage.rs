//! Limits a changed frame to the pixels that differ from the previous one.
//!
//! A target whose frame starts with a whole overwrite depends on nothing but
//! the commands after it. Where two frames run the same commands over the
//! same inputs, they leave the same pixels. So the target can differ only
//! inside the bounds of the commands that one frame has and the other lacks,
//! and only those pixels have to be drawn again (GFX-REC-15).

use super::{
    Command, Draw,
    observer::{Allocation, Entry, Observer, Part, Version},
};
use crate::record::damage::sampling::Mapping;
use crate::shader::{
    ir::interpreter::ConstantBuffers,
    placement::{Program, Sample},
    wgsl::pulled::{VERTEX_STREAM_BASE, VertexFetch},
};
use adv_device::{
    gpu::{BufferWindow, Error, Gpu, ModernTransfer, SlotBindings, StorageBinding},
    surface::{Rect, Region},
};
use adv_gpu::{ImageView, encode::Load, resource::Usage};
use smallvec::SmallVec;
use std::{ops::Range, sync::Arc};

/// Rectangles one command runs in at most.
const CLIPS: usize = 4;
/// Targets one frame compares at most.
const GROUPS: usize = 16;

/// What the vertices of a draw can be computed from. The bytes stay in the
/// windows the draw binds, and are read only if its bounds matter.
pub struct Placement {
    pub program: Arc<Program>,
    pub vertices: Range<u32>,
    pub instance: u32,
    pub fetches: SmallVec<[VertexFetch; 4]>,
    /// The binding of each constant buffer slot.
    pub constants: SmallVec<[(u32, u32); 4]>,
    /// The targets it samples where the inputs say, and nowhere else.
    pub sampled: SmallVec<[Sampled; 1]>,
    /// Computes those inputs.
    pub varyings: Option<Arc<Program>>,
}

#[derive(Clone, Copy)]
pub struct Sampled {
    pub allocation: Allocation,
    pub size: [u32; 2],
    pub at: Sample,
}

struct Constants<'a> {
    bindings: &'a SlotBindings,
    slots: &'a [(u32, u32)],
}

impl Constants<'_> {
    fn window(&self, binding: u32) -> Option<&[u8]> {
        self.bindings.uniforms.get(binding as usize)?.bytes()
    }
}

impl ConstantBuffers for Constants<'_> {
    fn row(&self, slot: u32, row: u32) -> [u32; 4] {
        (self.slots.iter().find(|(n, _)| *n == slot))
            .and_then(|&(_, binding)| self.window(binding)?.get(row as usize * 16..)?.get(..16))
            .map_or([0; 4], bytemuck::pod_read_unaligned)
    }
}

impl Placement {
    pub const VERTICES: usize = 512;
}

impl Draw {
    /// Pass the place of each vertex on the target to `emit`, with its `w` and
    /// the outputs of `program`. `None` if only the GPU can tell, or if a
    /// vertex has no place.
    fn vertices(
        &self,
        program: &Program,
        mut emit: impl FnMut([f32; 2], f32, &[[f32; 4]]) -> Option<()>,
    ) -> Option<()> {
        let placement = self.placement.as_ref()?;
        let constants = Constants {
            bindings: &self.vertex,
            slots: &placement.constants,
        };
        for &(_, binding) in &placement.constants {
            constants.window(binding)?;
        }
        let [x, y, w, h, ..] = self.draw.viewport;
        program.place(
            placement.vertices.clone(),
            placement.instance,
            &placement.fetches,
            |stream| match self
                .vertex
                .storage
                .get((VERTEX_STREAM_BASE + stream) as usize)?
            {
                StorageBinding::Window(window) => BufferWindow::bytes(window),
                _ => None,
            },
            &constants,
            |outputs| {
                let [px, py, _, pw] = outputs[0];
                // A vertex behind the viewer has no place on the screen.
                let at = [x + (px / pw + 1.) * w * 0.5, y + (1. - py / pw) * h * 0.5];
                if !(pw > 0. && at.iter().all(|v| v.is_finite())) {
                    return None;
                }
                emit(at, pw, outputs)
            },
        )
    }

    /// The pixels its triangles can reach.
    fn bounds(&self) -> Option<Rect> {
        let (mut lo, mut hi) = ([f32::INFINITY; 2], [f32::NEG_INFINITY; 2]);
        self.vertices(&self.placement.as_ref()?.program, |at, _, _| {
            for n in 0..2 {
                lo[n] = lo[n].min(at[n]);
                hi[n] = hi[n].max(at[n]);
            }
            Some(())
        })?;
        // Lines and points reach past their vertices, and the GPU rounds.
        let (lo, hi) = (lo.map(|v| (v - 1.).floor()), hi.map(|v| (v + 1.).ceil()));
        let start = lo.map(|v| v as u32);
        let end = hi.map(|v| v as u32);
        Some(Rect {
            x: start[0],
            y: start[1],
            w: end[0].saturating_sub(start[0]),
            h: end[1].saturating_sub(start[1]),
        })
    }
}

impl Draw {
    /// Where it shows `region` of a target it samples. `None` if it may read
    /// that target anywhere.
    fn shows(
        &self,
        source: Allocation,
        bounds: Rect,
        region: &Region,
        mut emit: impl FnMut(Rect),
    ) -> Option<()> {
        let placement = self.placement.as_ref()?;
        let program = placement.varyings.as_ref()?;
        let mut reads = placement
            .sampled
            .iter()
            .filter(|read| read.allocation == source);
        let first = reads.next()?;
        let size = first.size;
        for read in std::iter::once(first).chain(reads) {
            let output = program.output(read.at.register)?;
            // Each axis of the source must follow one axis of the target.
            let mut points = SmallVec::<[([f64; 2], [f64; 2]); 8]>::new();
            let mut depth = None;
            self.vertices(program, |at, w, outputs| {
                let texel: [f64; 2] = std::array::from_fn(|n| {
                    f64::from(outputs[output][usize::from(read.at.lanes[n])]) * f64::from(size[n])
                });
                let inside = (texel.iter().zip(size))
                    .all(|(&v, size)| v > -1. / 64. && v < f64::from(size) + 1. / 64.);
                points.push((at.map(f64::from), texel));
                (inside && *depth.get_or_insert(w) == w).then_some(())
            })?;
            let (mut scale, mut offset) = ([0.; 2], [0.; 2]);
            for n in 0..2 {
                let order = |a: &&([f64; 2], [f64; 2]), b: &&([f64; 2], [f64; 2])| {
                    a.0[n].total_cmp(&b.0[n])
                };
                let (low, high) = (points.iter().min_by(order)?, points.iter().max_by(order)?);
                scale[n] = (high.1[n] - low.1[n]) / (high.0[n] - low.0[n]);
                offset[n] = low.1[n] - low.0[n] * scale[n];
                let follows = |(at, texel): &([f64; 2], [f64; 2])| {
                    (at[n] * scale[n] + offset[n] - texel[n]).abs() < 1. / 64.
                };
                points.iter().all(follows).then_some(())?;
                offset[n] += f64::from(read.at.offset[n]);
            }
            let source = Rect {
                x: 0,
                y: 0,
                w: size[0],
                h: size[1],
            };
            // Texels a filter reads beside the coordinate, and rounding.
            // Anisotropy reaches half a pixel of the target.
            let radius = 1.5 + scale[0].abs().max(scale[1].abs()) * 0.5;
            let clamped = Mapping::new(scale, offset, radius, source)?;
            // A filter at an edge can read the other one.
            let wrapped = Mapping {
                repeat: [true; 2],
                ..clamped
            };
            region.for_each_rect(|rect| {
                let rect = folded(rect.into(), source, read.at.offset, radius);
                for mapping in [clamped, wrapped] {
                    let rect = mapping.map(rect, bounds);
                    if !rect.empty() {
                        // Derivatives reach the neighbors of a pixel.
                        let (x, y) = (rect.x.saturating_sub(1), rect.y.saturating_sub(1));
                        let (w, h) = (rect.x + rect.w + 1 - x, rect.y + rect.h + 1 - y);
                        emit(Rect { x, y, w, h }.clipped(bounds));
                    }
                }
            });
        }
        Some(())
    }
}

/// `damage` up to the edge of `source` that an offset crosses, if a mirrored
/// coordinate beyond that edge can read it.
pub(super) fn folded(damage: Rect, source: Rect, offset: [i32; 2], radius: f64) -> Rect {
    let size = [source.w, source.h];
    let mut start = [damage.x, damage.y];
    let mut end = [damage.x + damage.w, damage.y + damage.h];
    for n in 0..2 {
        let reach = offset[n].unsigned_abs() + radius.ceil() as u32;
        if offset[n] < 0 && start[n] < reach {
            start[n] = 0;
        }
        if offset[n] > 0 && end[n] + reach > size[n] {
            end[n] = size[n];
        }
    }
    Rect {
        x: start[0],
        y: start[1],
        w: end[0] - start[0],
        h: end[1] - start[1],
    }
}

fn clipped(rect: adv_gpu::Rect, clip: Rect) -> adv_gpu::Rect {
    Rect::from(rect).clipped(clip).into()
}

/// The size of the image `view` covers, if it holds nothing else.
fn whole(view: &ImageView) -> Option<(u32, u32)> {
    let desc = view.image().desc();
    (desc.mips == 1 && desc.size.depth_or_layers == 1)
        .then_some((desc.size.width, desc.size.height))
}

impl Command {
    /// The size of every image it writes, when each has one subresource.
    fn target(&self) -> Option<(u32, u32)> {
        match self {
            Self::Draw(draw) => {
                let draw = &draw.draw;
                let mut views = (draw.colors.iter().map(|color| &color.view))
                    .chain(draw.depth.iter().map(|depth| &depth.view));
                let size = whole(views.next()?)?;
                views.all(|view| whole(view) == Some(size)).then_some(size)
            }
            Self::Resolve { destination, .. } => whole(destination),
            Self::Transfer(
                ModernTransfer::ClearColor { view, .. } | ModernTransfer::ClearDepth { view, .. },
            ) => whole(view),
            Self::Transfer(
                ModernTransfer::CopyImage { destination, .. }
                | ModernTransfer::Upload { destination, .. }
                | ModernTransfer::UploadStaged { destination, .. },
            ) => whole(destination.image.view()),
            _ => None,
        }
    }

    /// Whether it can run for part of its target.
    fn divisible(&self) -> bool {
        match self {
            Self::Draw(draw) => {
                draw.statistics.is_none()
                    && draw.draw.repeatable()
                    && (draw.draw.colors.iter()).all(|color| matches!(color.load, Load::Load))
            }
            Self::Transfer(ModernTransfer::CopyImage { destination, .. }) => {
                let desc = destination.image.desc();
                desc.usage.contains(Usage::COLOR) && desc.samples == 1
            }
            Self::Transfer(
                ModernTransfer::ClearColor { .. } | ModernTransfer::ClearDepth { .. },
            ) => true,
            _ => false,
        }
    }

    /// Run a divisible command inside `clip` alone.
    pub(super) fn encode_within(&self, gpu: &mut Gpu, clip: Rect) -> Result<(), Error> {
        match self {
            Self::Draw(command) => {
                let mut draw = command.draw.clone();
                draw.scissor = clipped(draw.scissor, clip);
                if draw.scissor.w == 0 || draw.scissor.h == 0 {
                    return Ok(());
                }
                gpu.draw_modern(draw, &command.vertex, &command.fragment)
            }
            Self::Transfer(transfer) => {
                let mut transfer = transfer.clone();
                match &mut transfer {
                    ModernTransfer::ClearColor { area, .. }
                    | ModernTransfer::ClearDepth { area, .. } => {
                        *area = Some(area.map_or(clip.into(), |area| clipped(area, clip)));
                        if area.is_some_and(|area| area.w == 0 || area.h == 0) {
                            return Ok(());
                        }
                    }
                    ModernTransfer::CopyImage {
                        source,
                        destination,
                    } => {
                        let (x, y, _) = destination.origin;
                        let part = Rect {
                            x,
                            y,
                            w: destination.extent.width,
                            h: destination.extent.height,
                        }
                        .clipped(clip);
                        if part.empty() {
                            return Ok(());
                        }
                        for region in [source, destination] {
                            region.origin.0 += part.x - x;
                            region.origin.1 += part.y - y;
                            region.extent.width = part.w;
                            region.extent.height = part.h;
                        }
                    }
                    _ => unreachable!(),
                }
                gpu.transfer(transfer)
            }
            _ => unreachable!(),
        }
    }

    /// Where its result changes when `source` changed inside `region`. False
    /// if that cannot be told.
    fn forward(
        &self,
        source: Part,
        bounds: Rect,
        region: &Region,
        mut emit: impl FnMut(Rect),
    ) -> bool {
        match self {
            Self::Draw(draw) => {
                return !source.1 && draw.shows(source.0, bounds, region, emit).is_some();
            }
            Self::Resolve { .. } => region.for_each_rect(|rect| emit(rect.into())),
            Self::Transfer(ModernTransfer::CopyImage {
                source,
                destination,
            }) => {
                let from = Rect {
                    x: source.origin.0,
                    y: source.origin.1,
                    w: source.extent.width,
                    h: source.extent.height,
                };
                region.for_each_rect(|rect| {
                    let part = Rect::from(rect).clipped(from);
                    if !part.empty() {
                        emit(Rect {
                            x: part.x - from.x + destination.origin.0,
                            y: part.y - from.y + destination.origin.1,
                            ..part
                        });
                    }
                });
            }
            _ => return false,
        }
        true
    }
}

impl Entry {
    /// The pixels it can write, computed when first needed.
    fn place(&mut self) -> Rect {
        if !std::mem::replace(&mut self.placed, true)
            && let Some(Command::Draw(draw)) = &self.command
            && let Some(bounds) = draw.bounds()
        {
            self.bounds = bounds.clipped(self.bounds);
        }
        self.bounds
    }

    /// Whether both do the same to their targets if their inputs hold the
    /// same contents.
    fn same(&self, old: &Self) -> bool {
        self.repeatable
            && (self.reads.iter().map(|read| read.0)).eq(old.reads.iter().map(|read| read.0))
            && (self.writes.iter().map(|write| write.part))
                .eq(old.writes.iter().map(|write| write.part))
            && (!self.results.is_empty() && self.results == old.results
                || (self.command.as_ref().zip(old.command.as_ref()))
                    .is_some_and(|(new, old)| new.repeats(old)))
    }
}

/// Targets that the same commands write, as a color target and its depth.
struct Group {
    parts: SmallVec<[Part; 2]>,
    old: Vec<usize>,
    /// Each new command, and the old command it repeats.
    new: Vec<(usize, Option<usize>)>,
    /// What can differ from the contents the GPU holds.
    region: Region,
    /// Whether the region is known. Otherwise, every pixel can differ.
    known: bool,
    /// Where its commands run, unless they run whole.
    clips: Option<Vec<Rect>>,
}

/// Put together the targets that share a command.
fn group(pending: &[Entry]) -> Option<Vec<Group>> {
    let mut groups: Vec<Group> = Vec::new();
    for entry in pending.iter().filter(|entry| entry.needed) {
        let mut home: Option<usize> = None;
        for write in &entry.writes {
            let holds = |group: &Group| group.parts.contains(&write.part);
            home = match (home, groups.iter().position(holds)) {
                (None, Some(found)) => Some(found),
                (None, None) => {
                    groups.push(Group {
                        parts: SmallVec::new(),
                        old: Vec::new(),
                        new: Vec::new(),
                        region: Region::default(),
                        known: true,
                        clips: None,
                    });
                    groups.last_mut().unwrap().parts.push(write.part);
                    Some(groups.len() - 1)
                }
                (Some(home), None) => {
                    groups[home].parts.push(write.part);
                    Some(home)
                }
                (Some(home), Some(found)) if home != found => {
                    let (keep, drop) = (home.min(found), home.max(found));
                    let merged = groups.remove(drop).parts;
                    groups[keep].parts.extend(merged);
                    Some(keep)
                }
                (home, _) => home,
            };
        }
        if groups.len() > GROUPS {
            return None;
        }
    }
    Some(groups)
}

/// Pair the commands both frames have, in an order both keep.
fn align(group: &mut Group, previous: &[Entry], pending: &[Entry]) -> Vec<bool> {
    let (old, new) = (&group.old, &mut group.new);
    let mut paired = vec![false; old.len()];
    let same = |n: usize, o: usize| pending[n].same(&previous[o]);
    let limit = old.len().min(new.len());
    let mut first = 0;
    while first < limit && same(new[first].0, old[first]) {
        new[first].1 = Some(old[first]);
        paired[first] = true;
        first += 1;
    }
    let mut last = 0;
    while last < limit - first && same(new[new.len() - 1 - last].0, old[old.len() - 1 - last]) {
        let (n, o) = (new.len() - 1 - last, old.len() - 1 - last);
        new[n].1 = Some(old[o]);
        paired[o] = true;
        last += 1;
    }
    // Commands that changed in place keep the ones between them paired.
    if old.len() == new.len() {
        for n in first..old.len() - last {
            if same(new[n].0, old[n]) {
                new[n].1 = Some(old[n]);
                paired[n] = true;
            }
        }
    }
    paired
}

impl Observer {
    fn holds(&self, part: Part, version: Version) -> bool {
        (self.versions.get(&part)).is_some_and(|contents| contents.submitted == version)
    }

    /// Whether the previous frame's commands made what the GPU holds, and
    /// this frame overwrites it before anything depends on it.
    fn comparable(&self, group: &Group, pending: &[Entry]) -> Option<(u32, u32)> {
        let size = pending[group.new[0].0].command.as_ref()?.target()?;
        let sized = |entry: &Entry| entry.command.as_ref().and_then(Command::target) == Some(size);
        for &part in &group.parts {
            let first = (group.new.iter().flat_map(|&(n, _)| &pending[n].writes))
                .find(|write| write.part == part)?;
            let (entry, n) = group.old.iter().rev().find_map(|&o| {
                let entry = &self.previous[o];
                let n = (entry.writes.iter()).position(|write| write.part == part)?;
                Some((entry, n))
            })?;
            if first.over.is_some() || !self.holds(part, entry.results[n]) {
                return None;
            }
        }
        (group.new.iter().all(|&(n, _)| sized(&pending[n]))).then_some(size)
    }

    /// Limit the commands that `decide` selected to the pixels that changed.
    /// Returns where the target of `shown` can differ from what the GPU holds.
    pub(super) fn limit(
        &mut self,
        pending: &mut [Entry],
        shown: Option<(Allocation, (u32, u32))>,
        granularity: (u32, u32),
    ) -> Option<Region> {
        let mut groups = if self.previous.is_empty() {
            Vec::new()
        } else {
            group(pending).unwrap_or_default()
        };
        let home = |groups: &[Group], part: Part| {
            (groups.iter()).position(|group| group.parts.contains(&part))
        };
        let mut homes = vec![None; pending.len()];
        if !groups.is_empty() {
            for (n, entry) in pending.iter().enumerate().filter(|(_, entry)| entry.needed) {
                let at = (entry.writes.first()).and_then(|w| home(&groups, w.part));
                if let Some(at) = at {
                    groups[at].new.push((n, None));
                }
            }
            for (o, entry) in self.previous.iter().enumerate() {
                for write in &entry.writes {
                    if let Some(at) = home(&groups, write.part)
                        && groups[at].old.last() != Some(&o)
                    {
                        groups[at].old.push(o);
                    }
                }
            }
        }
        for (at, group) in groups.iter_mut().enumerate() {
            let Some(size) = self.comparable(group, pending) else {
                group.known = false;
                continue;
            };
            group.region = Region::empty(size);
            let paired = align(group, &self.previous, pending);
            for (&o, paired) in group.old.iter().zip(paired) {
                if !paired && !group.region.is_whole() {
                    group.region.add(self.previous[o].place().into());
                }
            }
            for &(n, old) in &group.new {
                homes[n] = Some((at, old));
                if let Some(old) = old {
                    let old = &self.previous[old];
                    (pending[n].bounds, pending[n].placed) = (old.bounds, old.placed);
                }
            }
        }
        // Commands run in order, so a source's region is complete before a
        // command reads its final contents.
        for n in 0..pending.len() {
            let Some((at, old)) = homes[n] else { continue };
            if groups[at].region.is_whole() {
                continue;
            }
            let mut changed = SmallVec::<[Rect; 8]>::new();
            let mut followed = old.is_some();
            if let Some(old) = old {
                let bounds = match pending[n].reads == self.previous[old].reads {
                    true => Rect::default(),
                    false => pending[n].place(),
                };
                let (new, old) = (&pending[n], &self.previous[old]);
                for (&(source, version), &(_, before)) in new.reads.iter().zip(&old.reads) {
                    if version == before {
                        continue;
                    }
                    followed &= home(&groups, source).is_some_and(|at| {
                        groups[at].known
                            && self.recorded(source) == Some(version)
                            && self.holds(source, before)
                            && (new.command.as_ref().unwrap()).forward(
                                source,
                                bounds,
                                &groups[at].region,
                                |rect| changed.push(rect),
                            )
                    });
                }
            }
            if !followed {
                changed = smallvec::smallvec![pending[n].place()];
            }
            for rect in changed {
                groups[at].region.add(rect.into());
            }
        }
        let damage = shown.map(|(allocation, size)| {
            let mut damage = Region::empty(size);
            let part = (allocation, false);
            match home(&groups, part) {
                Some(at) if groups[at].known => damage.union(&groups[at].region),
                _ => {
                    for entry in pending.iter().filter(|entry| entry.needed) {
                        if entry.writes.iter().any(|w| w.part == part) {
                            damage.add(entry.bounds.into());
                        }
                    }
                }
            }
            damage
        });
        if !self.verify {
            self.clip(pending, &mut groups, &homes, granularity);
        }
        damage
    }

    fn clip(
        &mut self,
        pending: &mut [Entry],
        groups: &mut [Group],
        homes: &[Option<(usize, Option<usize>)>],
        granularity: (u32, u32),
    ) {
        for group in groups.iter_mut() {
            let divisible = group.known
                && !group.region.is_whole()
                && (group.new.iter())
                    .all(|&(n, _)| pending[n].command.as_ref().unwrap().divisible());
            if divisible {
                let mut clips = Vec::new();
                (group.region).aligned_parts_into_as::<Rect>(CLIPS, granularity, &mut clips);
                group.clips = Some(clips);
            }
        }
        // Outside its clips, a target always holds its final contents. A
        // command that reads earlier ones needs every pixel of them.
        let runs = |entry: &mut Entry, clips: &[Rect]| {
            let bounds = entry.place();
            clips.iter().any(|&clip| !bounds.clipped(clip).empty())
        };
        loop {
            let mut shrank = false;
            for n in 0..pending.len() {
                let clips = homes[n].and_then(|(at, _)| groups[at].clips.as_deref());
                if !pending[n].needed || clips.is_some_and(|clips| !runs(&mut pending[n], clips)) {
                    continue;
                }
                for &(source, version) in &pending[n].reads {
                    if self.recorded(source) != Some(version)
                        && !self.holds(source, version)
                        && let Some(group) =
                            (groups.iter_mut()).find(|group| group.parts.contains(&source))
                    {
                        shrank |= group.clips.take().is_some();
                    }
                }
            }
            if !shrank {
                break;
            }
        }
        for group in groups.iter() {
            let Some(clips) = &group.clips else { continue };
            let (width, height) = group.region.size();
            let small = group.region.area() * 2 <= u64::from(width) * u64::from(height);
            for &(n, _) in &group.new {
                let entry = &mut pending[n];
                let bounds = entry.place();
                entry.clips = (clips.iter().copied())
                    .filter(|&clip| !bounds.clipped(clip).empty())
                    .collect();
                entry.needed = !entry.clips.is_empty();
                self.saved += usize::from(!entry.needed || small);
            }
        }
    }
}
