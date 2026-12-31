//! Wine render stream buffers, playback cursors and timer-thread continuations.
use super::*;
use adv_machine::sched::Wait;
use std::cell::RefCell;

thread_local! {
    static PCM_SCRATCH: RefCell<(Vec<u8>, Vec<u8>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

/// Refresh from the mixer's consumed source frontier before exposing ring space.
fn advance(env: &mut ServiceEnv<'_>, id: u32, stream: &mut Stream) -> Result<(), String> {
    if !stream.running {
        return Ok(());
    }
    let align = stream.format.mixer_align();
    let Some(consumed_bytes) = stream.voice.consumed(stream.generation) else {
        return Ok(());
    };
    let consumed_frames = consumed_bytes / u64::from(align);
    let delta = consumed_frames.saturating_sub(stream.consumed);
    let frames = delta.min(u64::from(stream.held)) as u32;
    if frames != 0 {
        let first = frames.min(stream.frames - stream.cursor);
        let silent = if stream.format.mixer_bits() == 8 {
            128
        } else {
            0
        };
        silence_mix(
            env,
            stream.mix + u64::from(stream.cursor * align),
            first * align,
            silent,
        )?;
        if first != frames {
            silence_mix(env, stream.mix, (frames - first) * align, silent)?;
        }
        stream.held -= frames;
        stream.cursor = (stream.cursor + frames) % stream.frames;
        stream.consumed += u64::from(frames);
    }
    if stream.held == 0 {
        let audio = env.ext.get::<AudioControl>().clone();
        audio.drain_ring(source_id(env.services.pid, id));
        stream.cursor = stream.write;
        stream.running = false;
        stream.draining = true;
    }
    Ok(())
}

fn play(env: &mut ServiceEnv<'_>, id: u32, stream: &mut Stream) -> Result<(), String> {
    if stream.playing && !stream.running && stream.held != 0 && stream.draining {
        // Written while the mixer plays out its resampled tail: carry on from
        // the frontier, which the write position matches around the ring, so
        // the tail still sounds.
        stream.frontier += u64::from(stream.held);
        stream
            .voice
            .set_frontier(stream.generation, stream.frontier);
        env.ext.get::<AudioControl>().play_ring_at(
            source_id(env.services.pid, id),
            true,
            stream.generation,
            None,
        );
        stream.draining = false;
        stream.running = true;
    } else if stream.playing && !stream.running && stream.held != 0 {
        let generation = stream.generation + 1;
        let position = stream.cursor * stream.format.mixer_align();
        // The mixer plays silence past the frames written, as Windows does,
        // and never replays what the ring held a turn earlier.
        stream.frontier = u64::from(stream.cursor) + u64::from(stream.held);
        stream.voice.set_frontier(generation, stream.frontier);
        env.ext.get::<AudioControl>().play_ring_at(
            source_id(env.services.pid, id),
            true,
            generation,
            Some(position),
        );
        stream.generation = generation;
        stream.consumed = u64::from(stream.cursor);
        stream.running = true;
    }
    Ok(())
}

pub(super) fn call(
    env: &mut ServiceEnv<'_>,
    code: u32,
    args: u64,
    id: u32,
    s: &mut Stream,
) -> Result<(), String> {
    let at = fields(env, args);
    advance(env, id, s)?;
    let audio = env.ext.get::<AudioControl>().clone();
    let mut hr = 0;
    let mut result = at(8, 8);
    match code {
        6 => {
            if s.flags & EVENT_CALLBACK != 0 && s.event == 0 {
                hr = 0x8889_0014;
            } else if s.playing {
                hr = NOT_STOPPED;
            } else {
                s.playing = true;
                play(env, id, s)?;
            }
        }
        7 => {
            if !s.playing {
                hr = 1;
            } else {
                s.playing = false;
                if s.running || s.draining {
                    audio.stop_ring(source_id(env.services.pid, id));
                    s.running = false;
                    s.draining = false;
                }
            }
        }
        8 => {
            if s.playing {
                hr = NOT_STOPPED;
            } else if s.pending != 0 {
                hr = 0x8889_000b;
            } else {
                s.held = 0;
                s.written = 0;
                s.write = 0;
                s.cursor = 0;
                s.consumed = 0;
                s.draining = false;
                silence_mix(
                    env,
                    s.mix,
                    s.frames * s.format.mixer_align(),
                    if s.format.mixer_bits() == 8 { 128 } else { 0 },
                )?;
                audio.set_position(source_id(env.services.pid, id), 0);
            }
        }
        10 => {
            result = at(12, 12);
            let frames = read(env, args + 8)?;
            if s.pending != 0 {
                hr = OUT_OF_ORDER;
            } else if frames == 0 {
            } else if frames + s.held > s.frames {
                hr = 0x8889_0006;
            } else {
                let wrap = s.write + frames > s.frames;
                let out = if wrap {
                    s.temporary
                } else {
                    s.ring + u64::from(s.write * s.format.align)
                };
                silence(
                    env,
                    out,
                    frames * s.format.align,
                    if s.format.tag == 1 && s.format.bits == 8 {
                        128
                    } else {
                        0
                    },
                )?;
                guest::write_pointer(env, pointer(env, args + 16)?, out)?;
                s.pending = if wrap {
                    -(frames as i32)
                } else {
                    frames as i32
                };
            }
        }
        11 => {
            result = at(16, 16);
            let frames = read(env, args + 8)?;
            if frames == 0 {
                s.pending = 0;
            } else if s.pending == 0 {
                hr = OUT_OF_ORDER;
            } else if frames > s.pending.unsigned_abs() {
                hr = 0x8889_0009;
            } else {
                let input_at = if s.pending < 0 {
                    s.temporary
                } else {
                    s.ring + u64::from(s.write * s.format.align)
                };
                if read(env, args + 12)? & 2 != 0 {
                    silence(
                        env,
                        input_at,
                        frames * s.format.align,
                        if s.format.tag == 1 && s.format.bits == 8 {
                            128
                        } else {
                            0
                        },
                    )?;
                }
                let align = s.format.mixer_align();
                let first = frames.min(s.frames - s.write);
                if !(s.direct && s.pending > 0) {
                    PCM_SCRATCH.with(|cell| -> Result<(), String> {
                        let mut scratch = cell.borrow_mut();
                        let (input, output) = &mut *scratch;
                        let input_len = (frames * s.format.align) as usize;
                        input.resize(input_len, 0);
                        guest::read(env, input_at, &mut input[..input_len])?;
                        let native = s.format.tag == 1 && matches!(s.format.bits, 8 | 16);
                        let src: &[u8] = if native {
                            &input[..input_len]
                        } else {
                            output.clear();
                            output.reserve(frames as usize * usize::from(s.format.channels) * 2);
                            for sample in
                                input[..input_len].chunks_exact(usize::from(s.format.bits / 8))
                            {
                                let value = match (s.format.tag, s.format.bits) {
                                    (1, 8) => (i16::from(sample[0]) - 128) << 8,
                                    (1, 16) => i16::from_le_bytes(sample.try_into().unwrap()),
                                    (1, 24) => i16::from_le_bytes([sample[1], sample[2]]),
                                    (1, 32) => i16::from_le_bytes([sample[2], sample[3]]),
                                    (3, 32) => {
                                        (f32::from_le_bytes(sample.try_into().unwrap()) * 32768.0)
                                            .round() as i16
                                    }
                                    (3, 64) => {
                                        (f64::from_le_bytes(sample.try_into().unwrap()) * 32768.0)
                                            .round() as i16
                                    }
                                    _ => unreachable!(),
                                };
                                output.extend_from_slice(&value.to_le_bytes());
                            }
                            output.as_slice()
                        };
                        guest::write(
                            env,
                            s.mix + u64::from(s.write * align),
                            &src[..(first * align) as usize],
                        )?;
                        if first != frames {
                            guest::write(env, s.mix, &src[(first * align) as usize..])?;
                        }
                        Ok(())
                    })?;
                }
                audio.written(
                    source_id(env.services.pid, id),
                    s.write * align,
                    frames * align,
                );
                s.write = (s.write + frames) % s.frames;
                s.held += frames;
                s.written += u64::from(frames);
                s.pending = 0;
                if s.running {
                    s.frontier += u64::from(frames);
                    s.voice.set_frontier(s.generation, s.frontier);
                }
                play(env, id, s)?;
            }
        }
        18 | 20 => write(
            env,
            pointer(env, at(12, 16))?,
            if code == 18 { s.frames } else { s.held },
        )?,
        19 => write_u64(env, pointer(env, at(12, 16))?, s.period)?,
        22 => write_u64(
            env,
            pointer(env, at(12, 16))?,
            u64::from(s.format.rate)
                * if s.share == 0 {
                    u64::from(s.format.align)
                } else {
                    1
                },
        )?,
        23 => {
            result = at(12, 12);
            if read(env, args + 8)? != 0 {
                hr = 0x8000_4001;
            } else {
                // The clock counts the frames heard: the mixer's play position
                // when output reaches the speaker, never past those written.
                let align = u64::from(s.format.mixer_align());
                let presented = audio
                    .playback_clock()
                    .presented_us(env.services.clock.now_us());
                let frontier = s.consumed + u64::from(s.held);
                let heard = s
                    .voice
                    .played(presented, s.generation)
                    .map_or(s.consumed, |bytes| (bytes / align).min(frontier));
                write_u64(
                    env,
                    pointer(env, at(16, 16))?,
                    (s.written - u64::from(s.held) + heard).saturating_sub(s.consumed)
                        * if s.share == 0 {
                            u64::from(s.format.align)
                        } else {
                            1
                        },
                )?;
                let stamp = pointer(env, at(20, 24))?;
                if stamp != 0 {
                    write_u64(env, stamp, env.services.clock.now_us() * 10)?;
                }
            }
        }
        24 => {
            let master = f32::from_bits(read(env, args + 8)?);
            let volumes = pointer(env, at(12, 16))?;
            let session = pointer(env, at(16, 24))?;
            let mut gain = [0.0; 2];
            for (index, gain) in gain.iter_mut().enumerate() {
                let offset = (index as u64 % u64::from(s.format.channels)) * 4;
                *gain = master
                    * f32::from_bits(read(env, volumes + offset)?)
                    * f32::from_bits(read(env, session + offset)?);
            }
            audio.set_stereo_gain(source_id(env.services.pid, id), gain);
            return Ok(());
        }
        25 => {
            result = at(12, 16);
            if s.flags & EVENT_CALLBACK == 0 {
                hr = 0x8889_0011;
            } else if s.event != 0 {
                hr = 0x8007_007b;
            } else {
                s.event = read(env, args + 8)?;
            }
        }
        28 => hr = u32::from(!s.playing),
        _ => return Err(format!("unsupported stream entry {code}")),
    }
    write(env, result, hr)
}

pub(super) fn timer(env: &mut ServiceEnv<'_>, id: u32, next: Option<u64>) -> ServiceOutcome {
    let result = (|| {
        let mut stream = env
            .ext
            .get_mut::<Streams>()
            .streams
            .remove(&id)
            .ok_or("unknown timer stream")?;
        if stream.quit {
            env.ext.get_mut::<Streams>().streams.insert(id, stream);
            return Ok(None);
        }
        advance(env, id, &mut stream)?;
        let period = (stream.period / 10).max(1);
        let event = stream.event;
        env.ext.get_mut::<Streams>().streams.insert(id, stream);
        if event != 0 {
            adv_nt::sync::set_event_service(env, event)
                .map_err(|_| "timer event failed".to_string())?;
        }
        let now = env.services.clock.now_us();
        let target = next.unwrap_or(now).max(now.saturating_sub(period / 2));
        let adjust = (i128::from(target) - i128::from(now))
            .clamp(-i128::from(period / 2), i128::from(period / 2));
        Ok(Some((
            now + (i128::from(period) + adjust) as u64,
            target + period,
        )))
    })();
    match result {
        Ok(Some((deadline, next))) => {
            ServiceOutcome::block(Wait::Until(deadline), move |env, _| {
                timer(env, id, Some(next))
            })
        }
        Ok(None) => ServiceOutcome::Return(0),
        Err(error) => ServiceOutcome::Fail(error),
    }
}

pub(super) fn release(env: &mut ServiceEnv<'_>, args: u64) -> ServiceOutcome {
    let result = (|| {
        let id = read(env, args)?;
        let thread = read(env, args + 8)?;
        env.ext
            .get_mut::<Streams>()
            .streams
            .get_mut(&id)
            .ok_or("unknown released stream")?
            .quit = true;
        Ok((id, thread))
    })();
    let finish = move |env: &mut ServiceEnv<'_>, id: u32, thread: u32| -> ServiceOutcome {
        let result = (|| {
            if thread != 0 {
                adv_nt::server::close_service(env, thread).map_err(|e| format!("{e:?}"))?;
            }
            let stream = env
                .ext
                .get_mut::<Streams>()
                .streams
                .remove(&id)
                .ok_or("unknown released stream")?;
            env.ext
                .get::<AudioControl>()
                .remove_pcm(source_id(env.services.pid, id));
            guest::free(env, stream.ring)?;
            guest::free(env, stream.temporary)?;
            if !stream.direct {
                guest::free(env, stream.mix)?;
            }
            write(env, fields(env, args)(12, 16), 0)
        })();
        match result {
            Ok(()) => ServiceOutcome::Return(0),
            Err(error) => ServiceOutcome::Fail(error),
        }
    };
    match result {
        Ok((id, 0)) => finish(env, id, 0),
        Ok((id, thread)) => match guest::export(env, "ntdll.dll", "NtWaitForSingleObject") {
            Some(wait) => guest::call(env, wait, [thread, 0, 0], move |env, _| {
                finish(env, id, thread)
            }),
            None => ServiceOutcome::Fail("ntdll wait export missing".into()),
        },
        Err(error) => ServiceOutcome::Fail(error),
    }
}
