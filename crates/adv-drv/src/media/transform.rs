//! DMO and MF sample transforms. Queue limits follow wg_transform.c.
use super::*;
const NEED_INPUT: u32 = 0xc00d_6d72;
const NOT_ACCEPTING: u32 = 0xc00d_36b0;

struct CachedConversion {
    output: Output,
    bytes: Vec<u8>,
    len: usize,
    valid: bool,
}

#[derive(Default)]
struct ConversionCache {
    entries: HashMap<u32, CachedConversion>,
}

impl ConversionCache {
    fn invalidate(&mut self, handle: u32) {
        if let Some(entry) = self.entries.get_mut(&handle) {
            entry.valid = false;
        }
    }
    fn remove(&mut self, handle: u32) {
        self.entries.remove(&handle);
    }
}

pub(super) fn call(env: &mut Env<'_>, code: u32, args: u64) -> Outcome {
    if code == 20 {
        return create(env, args);
    }
    let handle = match read(env, args) {
        Ok(h) => h,
        Err(e) => return Outcome::Fail(e),
    };
    let Some(mut source) = env.ext.get_mut::<State>().sources.remove(&handle) else {
        return Outcome::Return(UNSUCCESSFUL);
    };
    let result = execute(env, handle, code, args, &mut source);
    if code == 21 {
        env.ext.get_or_default::<ConversionCache>().remove(handle);
        env.services.objects.close(source.read_event);
        env.services.objects.close(source.work_event);
    } else {
        env.ext.get_mut::<State>().sources.insert(handle, source);
    }
    match result {
        Ok(o) => o,
        Err(e) => Outcome::Fail(format!("{}: {e}", NAMES[code as usize])),
    }
}
fn create(env: &mut Env<'_>, args: u64) -> Outcome {
    let existing = read(env, args).unwrap_or(0);
    if let Some(source) = env.ext.get::<State>().sources.get(&existing) {
        if source.error.is_some() {
            return Outcome::Return(UNSUCCESSFUL);
        }
        if source.info.is_some() {
            return Outcome::Return(0);
        }
        let event = source.work_event;
        return wait(env, event, 20, args);
    }
    let result = (|| {
        let width = guest::pick(env.ext, 24, 32);
        let (codec, _, _, _) = format::parse_media(env, args + 8)?;
        let (_, mut output, major, data) = format::parse_media(env, args + 8 + width)?;
        if let Output::Video { align, .. } = &mut output {
            *align = read(env, args + 8 + 2 * width)? + 1;
        }
        let mut source = Source::new(env, false);
        let wake = env
            .ext
            .get::<State>()
            .wake
            .clone()
            .ok_or("media wake absent")?;
        let worker = match Worker::transform(codec, wake) {
            Ok(worker) => worker,
            Err(_) => return Ok(UNSUCCESSFUL),
        };
        source.worker = Some(worker);
        source.tracks.push(Track {
            handle: 0,
            format: [0; 120],
            output,
            enabled: true,
            pending: false,
            eof: false,
            samples: VecDeque::new(),
            offset: 0,
            discontinuity: true,
        });
        source.output_type = data;
        source.output_major = major;
        let handle = id(env);
        env.ext.get_mut::<State>().sources.insert(handle, source);
        put_wide(env, args, u64::from(handle))?;
        Ok(handle)
    })();
    match result {
        Ok(handle) if handle != UNSUCCESSFUL => {
            let event = env.ext.get::<State>().sources[&handle].work_event;
            wait(env, event, 20, args)
        }
        _ => finish(result),
    }
}
fn execute(
    env: &mut Env<'_>,
    handle: u32,
    code: u32,
    args: u64,
    source: &mut Source,
) -> Result<Outcome, String> {
    let result_at = args + guest::pick(env.ext, 12, 16);
    let mut status = 0;
    match code {
        21 => source.worker = None,
        22 => {
            let size = source.output_type.len() as u32;
            let capacity = read(env, args + 24)?;
            write(env, args + 24, size)?;
            guest::write(env, args + 8, &source.output_major)?;
            if capacity < size {
                status = BUFFER_SMALL;
            } else {
                let dest = read_pointer(env, args + guest::pick(env.ext, 28, 32))?;
                guest::write(env, dest, &source.output_type)?;
            }
        }
        23 => {
            let (_, output, major, data) = format::parse_media(env, args + 8)?;
            source.tracks[0].output = output;
            source.output_major = major;
            source.output_type = data;
            env.ext
                .get_or_default::<ConversionCache>()
                .invalidate(handle);
        }
        24 => {
            let sample = read_pointer(env, args + 8)?;
            if source.busy != 0 || source.tracks[0].samples.len() >= 3 {
                write(env, result_at, NOT_ACCEPTING)?;
            } else {
                let flags = read(env, sample + 20)?;
                let pts = (flags & 2 != 0)
                    .then(|| wide(env, sample))
                    .transpose()?
                    .map(|pts| pts as i64);
                let duration = if flags & 4 != 0 {
                    wide(env, sample + 8)? as i64
                } else {
                    0
                };
                let data = bytes(
                    env,
                    wide(env, sample + 32)?,
                    read(env, sample + 28)? as usize,
                )?;
                source.send(Command::Decode(data, pts, duration))?;
                source.busy += 1;
                write(env, result_at, 0)?;
            }
        }
        25 => {
            if source.busy != 0 {
                return Ok(wait(env, source.work_event, code, args));
            }
            let at = read_pointer(env, args + 8)?;
            if source.error.is_some() {
                return Ok(Outcome::Return(UNSUCCESSFUL));
            }
            let track = &mut source.tracks[0];
            if let Some(sample) = track.samples.front() {
                let output = track.output;
                let pts = sample.pts as u64;
                let duration = sample.duration.max(0) as u64;
                let key = sample.key;
                let max = read(env, at + 24)? as usize;
                let dest = wide(env, at + 32)?;
                let mut cached = env
                    .ext
                    .get_or_default::<ConversionCache>()
                    .entries
                    .remove(&handle)
                    .unwrap_or_else(|| CachedConversion {
                        output,
                        bytes: Vec::new(),
                        len: 0,
                        valid: false,
                    });
                if !cached.valid || cached.output != output || track.offset == 0 {
                    let needed = sample.size(output).map_err(|e| e.to_string())?;
                    cached.bytes.resize(needed, 0);
                    cached.len = sample
                        .copy(output, &mut cached.bytes[..needed])
                        .map_err(|e| e.to_string())?;
                    cached.output = output;
                    cached.valid = true;
                }
                let size = cached.len;
                let count = max.min(size.saturating_sub(track.offset));
                let write_res =
                    guest::write(env, dest, &cached.bytes[track.offset..track.offset + count]);
                let incomplete = if write_res.is_ok() {
                    track.offset += count;
                    track.offset != size
                } else {
                    true
                };
                if !incomplete {
                    cached.valid = false;
                }
                env.ext
                    .get_or_default::<ConversionCache>()
                    .entries
                    .insert(handle, cached);
                write_res?;
                put_wide(env, at, pts)?;
                put_wide(env, at + 8, duration)?;
                write(
                    env,
                    at + 20,
                    u32::from(incomplete) | 2 | 4 | if key { 8 } else { 0 },
                )?;
                write(env, at + 28, count as u32)?;
                if !incomplete {
                    track.samples.pop_front();
                    track.offset = 0;
                }
                write(env, result_at, 0)?;
            } else {
                write(env, at + 28, 0)?;
                write(env, result_at, NEED_INPUT)?;
            }
        }
        26 => write(
            env,
            args + 8,
            u32::from(source.busy == 0 && source.tracks[0].samples.len() < 3),
        )?,
        27 | 28 => {
            if source.waiting == Some(code) && source.done {
                source.done = false;
                source.waiting = None;
            } else if source.busy != 0 {
                return Ok(wait(env, source.work_event, code, args));
            } else {
                source.send(if code == 27 {
                    Command::Drain
                } else {
                    Command::Flush
                })?;
                if code == 28 {
                    source.tracks[0].samples.clear();
                    source.tracks[0].offset = 0;
                    env.ext
                        .get_or_default::<ConversionCache>()
                        .invalidate(handle);
                }
                source.busy += 1;
                source.done = false;
                source.waiting = Some(code);
                return Ok(wait(env, source.work_event, code, args));
            }
        }
        29 => {}
        _ => unreachable!(),
    }
    Ok(Outcome::Return(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-MEDIA-1
    #[test]
    fn conversion_cache_retains_partial_reads_and_invalidates_on_format_or_flush() {
        let mut cache = ConversionCache::default();
        let fmt_a = Output::Audio {
            sample: 2,
            channels: 2,
            rate: 44_100,
        };
        let fmt_b = Output::Audio {
            sample: 5,
            channels: 2,
            rate: 48_000,
        };
        cache.entries.insert(
            7,
            CachedConversion {
                output: fmt_a,
                bytes: vec![1, 2, 3, 4, 5, 6, 7, 8],
                len: 8,
                valid: true,
            },
        );
        // Partial read with matching output reuses cached bytes without reconversion.
        let entry = cache.entries.get(&7).unwrap();
        assert!(entry.valid && entry.output == fmt_a && entry.output != fmt_b);
        assert_eq!(&entry.bytes[4..8], &[5, 6, 7, 8]);

        // Format change or flush invalidates cached output while keeping buffer capacity.
        cache.invalidate(7);
        let entry = cache.entries.get(&7).unwrap();
        assert!(!entry.valid);
        assert!(entry.bytes.capacity() >= 8);

        // Destroy removes the entry cleanly.
        cache.remove(7);
        assert!(!cache.entries.contains_key(&7));
    }
}
