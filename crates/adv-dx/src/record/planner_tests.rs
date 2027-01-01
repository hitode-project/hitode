use super::*;

// spec: GFX-REC-2
#[test]
fn present_retry_rechecks_shared_output_even_with_cached_contents() {
    let mut recording = Recording::<u128>::default();
    recording.finish(12, Some(5));
    assert!(recording.repeated(12, Some(5)));
    assert!(!recording.repeated(12, Some(6)));
    assert!(!recording.repeated(12, None));
    assert!(!recording.repeated(13, Some(5)));
    recording.admit(draw(20, 1, VIEW, &[], &[(key(1), true)]));
    assert!(!recording.repeated(12, Some(5)));
}

const VIEW: Rect = Rect {
    x: 0,
    y: 0,
    w: 128,
    h: 32,
};

fn key(allocation: u64) -> ResourceKey {
    ResourceKey((0, allocation), 0, 0)
}

fn draw<'a>(
    payload: u128,
    slot: u128,
    bounds: Rect,
    reads: &'a [ResourceKey],
    writes: &'a [(ResourceKey, bool)],
) -> Op<'a, u128> {
    Op {
        payload,
        effects: damage::Input {
            kind: Kind::Draw,
            view: VIEW,
            attachment: None,
            color_shape: 0,
            slot,
            bounds,
            key: payload,
            reads,
            samples: &[],
            writes,
            ignores_sampled_color: false,
            clear_keys: [None; 3],
        },
        bytes: 0,
        fresh: false,
        reuse: None,
        trace: None,
    }
}

#[test]
// spec: GFX-REC-5
fn readback_retires_only_the_observed_version_and_its_inputs() {
    let mut recording = Recording::default();
    let [source, unrelated, output] = [key(1), key(2), key(3)];
    recording.admit(draw(10, 1, VIEW, &[], &[(source, true)]));
    recording.admit(draw(11, 2, VIEW, &[], &[(unrelated, true)]));
    recording.admit(draw(12, 3, VIEW, &[source], &[(output, true)]));
    recording.admit(draw(13, 1, VIEW, &[], &[(source, true)]));

    let plan = recording.plan(Reason::Readback(output), (1, 1));
    let payloads = |plan: &Plan<_>, recording: &Recording<_>| {
        (recording.cursor.ops..recording.commands.len())
            .filter_map(|n| plan.at(recording, n).map(|step| *step.payload))
            .collect::<Vec<_>>()
    };
    assert_eq!(payloads(&plan, &recording), [10, 12]);
    recording.retire(
        &plan,
        Cursor {
            ops: 4,
            scissors: 0,
        },
    );
    recording.end(Some(plan));

    let plan = recording.plan(Reason::Wait, (1, 1));
    assert_eq!(payloads(&plan, &recording), [11, 13]);
    assert!(!recording.observes(output, false));

    recording.forget(unrelated);
    assert!(recording.contents.get(&unrelated).is_none());
    assert!(recording.contents.get(&output).is_some());
}

#[test]
// spec: GFX-REC-1, GFX-REC-5
fn retirement_keeps_the_scissor_cursor_of_a_busy_write() {
    let mut recording = Recording::default();
    let output = key(1);
    let first = Rect { w: 8, h: 8, ..VIEW };
    let last = Rect { x: 112, ..first };
    let reason = Reason::Present {
        slot: 1,
        full: false,
    };
    let record_frame = |recording: &mut Recording<_>, value| {
        let mut clear = draw(1, 1, VIEW, &[], &[]);
        let writes = [(output, true)];
        clear.effects.writes = &writes;
        clear.effects.kind = Kind::Clear;
        clear.effects.clear_keys[0] = Some(1);
        recording.admit(clear);
        recording.admit(draw(value, 1, first, &[], &[(output, false)]));
        recording.admit(draw(value, 1, last, &[], &[(output, false)]));
    };
    record_frame(&mut recording, 10);
    let plan = recording.plan(reason, (1, 1));
    recording.retire(
        &plan,
        Cursor {
            ops: 3,
            scissors: 0,
        },
    );
    recording.end(Some(plan));
    recording.finish(0, Some(1));

    record_frame(&mut recording, 20);
    let plan = recording.plan(reason, (1, 1));
    let clipped = plan.at(&recording, 0).unwrap().scissors.unwrap();
    assert_eq!(clipped.len(), 2);
    recording.retire(
        &plan,
        Cursor {
            ops: 0,
            scissors: 1,
        },
    );

    let cursor = recording.cursor;
    let busy = plan.at(&recording, cursor.ops).unwrap();
    assert_eq!(*busy.payload, 1);
    assert_eq!(&busy.scissors.unwrap()[cursor.scissors..], &clipped[1..]);
    recording.retire(
        &plan,
        Cursor {
            ops: 1,
            scissors: 0,
        },
    );
    assert!(plan.at(&recording, 0).is_none());
    assert_eq!(*plan.at(&recording, 1).unwrap().payload, 20);
    assert_eq!(recording.cursor.scissors, 0);
}

// spec: GFX-REC-2 GFX-REC-5 GFX-REC-13
#[test]
fn shared_reads_stop_at_writes_and_keep_earlier_readers_ordered() {
    let mut recording = Recording::default();
    let [a, b, first, second] = [key(1), key(2), key(3), key(4)];
    let sources = [a, b, ResourceKey(a.0, 1, 0)];
    let writes = [(first, false)];
    let read = || draw(10, 3, VIEW, &sources, &writes);
    let before = recording
        .damage
        .read_set(&read().effects, &recording.contents)
        .unwrap();
    recording.admit(read());
    recording.admit(read());
    assert!(recording.can_merge(0, 1));
    let repeat = recording
        .damage
        .read_set(&read().effects, &recording.contents)
        .unwrap();
    assert!(Arc::ptr_eq(&before, &repeat));

    recording.admit(draw(11, 2, VIEW, &[], &[(b, true)]));
    recording.admit(draw(10, 4, VIEW, &sources, &[(second, true)]));
    assert_ne!(
        recording.command_identities[0],
        recording.command_identities[3]
    );
    let plan = recording.plan(Reason::Readback(second), (1, 1));
    for i in 0..4 {
        assert!(plan.at(&recording, i).is_some());
    }
}

// spec: GFX-REC-13
#[test]
fn permute_places_every_item_by_its_source() {
    // Every order of five items, counted in base five.
    for code in 0..5usize.pow(5) {
        let order: Vec<_> = (0..5).map(|n| code / 5usize.pow(n) % 5).collect();
        if (0..5).all(|n| order.contains(&n)) {
            let mut items = [0, 1, 2, 3, 4];
            super::permute(&mut items, &order);
            assert_eq!(items, *order);
        }
    }
}
