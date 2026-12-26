use super::*;
fn sequence(slot: u128, key: u128, r: Rect) -> Sequence {
    Sequence {
        entries: vec![
            (
                0,
                Rect {
                    x: 0,
                    y: 0,
                    w: 100,
                    h: 100,
                },
            ),
            (key, r),
        ],
        full: Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        view: Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        },
        shape: 1,
        slot,
        independent: true,
        ..Default::default()
    }
}
fn feed(h: &mut History, mut next: Sequence) {
    let entries = std::mem::take(&mut next.entries);
    let (key, bounds) = entries[0];
    h.start(key, bounds, false, None);
    *h.next.last_mut().unwrap() = next;
    for (key, bounds) in entries {
        h.record(key, bounds, Samples::default(), Inputs::Empty, false);
    }
}
/// One generation's change, settled as the final version.
fn advance(h: &mut History, force: bool) -> (Region, Region) {
    let last = h.next.len() - 1;
    let mut progress = forward::Progress::new(
        h,
        last,
        force,
        !force && h.previous.len() == 1 && h.previous[0].shape == h.next[last].shape,
    );
    for _ in 0..h.next[last].entries.len() {
        progress.advance(None);
    }
    progress.finish();
    h.settle(force, progress.region)
}
/// The cells of the test target the rectangles touch.
fn cells(rects: &[Rect]) -> Region {
    let mut region = Region::empty((100, 100));
    for &r in rects {
        region.add(r.into());
    }
    region
}
fn step(h: &mut History, slot: u128, key: u128, r: Rect) -> (Region, Region) {
    feed(h, sequence(slot, key, r));
    advance(h, false)
}
// spec: GFX-REC-4 GFX-REC-5
#[test]
fn ordered_differences_include_old_new_and_removed_bounds_and_buffer_ages() {
    let a = Rect {
        x: 2,
        y: 3,
        w: 4,
        h: 5,
    };
    let b = Rect { x: 12, ..a };
    let c = Rect { y: 13, ..a };
    let mut h = History::default();
    assert!(step(&mut h, 1, 1, a).1.is_whole());
    assert!(step(&mut h, 2, 2, b).1.is_whole());
    let (changed, redraw) = step(&mut h, 1, 3, c);
    assert_eq!(changed, cells(&[b, c]), "old and new bounds stay apart");
    assert_eq!(
        redraw,
        cells(&[a, b, c]),
        "age two includes both intervening damages"
    );
    step(&mut h, 3, 4, a);
    assert_eq!(
        step(&mut h, 2, 5, b).1,
        cells(&[a, b, c]),
        "age three includes three damages"
    );
    let mut removed = sequence(2, 5, b);
    removed.entries.pop();
    feed(&mut h, removed);
    assert_eq!(
        advance(&mut h, false).0,
        cells(&[b]),
        "removed commands retain their old bounds"
    );
}
// spec: GFX-REC-4 GFX-REC-5
#[test]
fn missing_slots_and_shape_changes_need_full_but_long_absences_keep_their_damage() {
    let r = Rect {
        x: 2,
        y: 3,
        w: 4,
        h: 5,
    };
    let mut h = History::default();
    step(&mut h, 1, 1, r);
    for n in 2..=10 {
        step(&mut h, 2, n, r);
    }
    assert_eq!(
        step(&mut h, 1, 11, r).1,
        cells(&[r]),
        "a slot absent for many frames redraws only what changed meanwhile"
    );
    assert!(
        step(&mut h, 3, 12, r).1.is_whole(),
        "a slot that never held the content redraws whole"
    );
    feed(&mut h, sequence(1, 11, r));
    h.next.last_mut().unwrap().shape = 2;
    assert!(advance(&mut h, false).1.is_whole());
    step(&mut h, 1, 11, r);
    let large = Rect { w: 80, h: 80, ..r };
    assert_eq!(step(&mut h, 1, 12, large).1, cells(&[large]));
}

// spec: GFX-REC-4, GFX-REC-11
#[test]
fn d3d9_differential_insertions_removals_and_reordering_damage_only_unmatched_bounds() {
    let a = Rect {
        x: 2,
        y: 2,
        w: 3,
        h: 3,
    };
    let b = Rect { x: 12, ..a };
    let c = Rect { x: 22, ..a };
    let inserted = Rect { x: 32, ..a };
    let mut h = History::default();
    let mut run = |entries: &[(u128, Rect)]| {
        let mut next = sequence(1, 1, a);
        next.entries = entries.to_vec();
        feed(&mut h, next);
        advance(&mut h, false).0
    };
    assert!(run(&[(1, a), (2, b), (3, c)]).is_whole());
    assert_eq!(
        run(&[(1, a), (4, inserted), (2, b), (3, c)]),
        cells(&[inserted])
    );
    assert_eq!(run(&[(1, a), (2, b), (3, c)]), cells(&[inserted]));
    assert!(run(&[(1, a), (2, b), (3, c)]).is_empty());
    assert_eq!(run(&[(2, b), (1, a), (3, c)]), cells(&[a]));
}

// spec: GFX-REC-5
#[test]
fn partial_execution_scissors_align_to_render_area_granularity() {
    let full = Rect {
        x: 0,
        y: 0,
        w: 800,
        h: 600,
    };
    let lower = Rect {
        x: 0,
        y: 505,
        w: 800,
        h: 95,
    };
    let target = crate::record::ResourceKey((1, 0), 0, 0);
    let slot = 42u128;

    let plan_lower = |granularity: (u32, u32)| -> Vec<Rect> {
        let mut analysis = Analysis::default();
        let contents = Contents::default();
        for frame in 0..2u128 {
            let clear = Input {
                kind: Kind::Clear,
                view: full,
                attachment: None,
                color_shape: 1,
                slot,
                bounds: full,
                key: 1,
                reads: &[],
                samples: &[],
                writes: &[(target, true)],
                ignores_sampled_color: false,
                clear_keys: [Some(1), None, None],
            };
            analysis.record(&clear, [1, 0], &contents, &[], None, false);
            let draw = Input {
                kind: Kind::Draw,
                view: full,
                attachment: None,
                color_shape: 1,
                slot,
                bounds: lower,
                key: 10 + frame,
                reads: &[],
                samples: &[],
                writes: &[(target, false)],
                ignores_sampled_color: false,
                clear_keys: [None; 3],
            };
            analysis.record(&draw, [10 + frame, 0], &contents, &[], None, false);
            analysis.plan(false, slot, granularity, &contents);
            if frame == 1 {
                let mut changed = Region::empty((full.w, full.h));
                changed.add(lower.into());
                assert_eq!(analysis.changed[&slot], changed);
                let clips = analysis
                    .effective_clip(0)
                    .expect("frame 1 should execute partially")
                    .to_vec();
                analysis.finish();
                return clips;
            }
            analysis.finish();
        }
        unreachable!()
    };

    assert_eq!(
        plan_lower((1, 1)),
        vec![Rect {
            x: 0,
            y: 504,
            w: 800,
            h: 96,
        }]
    );
    assert_eq!(
        plan_lower((16, 16)),
        vec![Rect {
            x: 0,
            y: 496,
            w: 800,
            h: 104,
        }]
    );
    assert_eq!(
        plan_lower((32, 32)),
        vec![Rect {
            x: 0,
            y: 480,
            w: 800,
            h: 120,
        }]
    );
}
