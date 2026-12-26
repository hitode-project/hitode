//! Streaming: one guest thread per running splitter. Direct guest sinks receive
//! compressed MPEG packets; decoder paths deliver video at the graph position.
//! Audio feeds either a guest renderer or the DirectSound mixer.
//! Receive may block while the graph is paused, so delivery has its own thread.
//! A guest audio input has a delivery thread of its own, as each output pin of
//! a Windows splitter has its own queue: a video Receive that holds its sample
//! cannot starve audio, and the audio renderer gets the sample it needs to
//! finish pausing.
use std::collections::VecDeque;

use adv_device::media::{AudioFrame, RgbFormat, RgbLayout, VideoFrame};
use adv_device::mixer::PcmBlock;
use adv_machine::{Env, Handle, Object, Outcome, Wait};

use super::filter::{OUTPUT, Role};
use super::*;
use crate::dsound::Sound;

pub(crate) const THREAD_ENTRY: &str = "<DirectShowStreamThread>";
const POLL_US: u64 = 10_000;
const MAX_VIDEO_WAIT_US: u64 = 50_000;
const GUEST_AUDIO_QUEUE: usize = 128;

/// Compute the next presentation deadline from the decoder's next known video
/// PTS so frames wake at their exact presentation instant instead of polling at
/// fixed 10 ms intervals.
fn next_frame_deadline(
    now: u64,
    media_us: u64,
    next_video_us: Option<u64>,
    paused: bool,
    free: bool,
    has_pending_audio: bool,
) -> u64 {
    if free {
        return now;
    }
    if paused || has_pending_audio {
        return now + POLL_US;
    }
    match next_video_us {
        Some(next_pts) => {
            now + next_pts
                .saturating_sub(media_us)
                .clamp(100, MAX_VIDEO_WAIT_US)
        }
        None => now + POLL_US,
    }
}
const EC_COMPLETE: u32 = 1;
/// Below the decoder's one-second seek threshold.
const FREE_END_STEP_US: u64 = 500_000;
const EC_ERRORABORT: u32 = 3;
const E_FAIL: u32 = 0x8000_4005;

#[derive(PartialEq)]
enum AudioState {
    Decoding,
    Draining,
    Ended,
}

pub(crate) struct Session {
    pub graph: u32,
    pub(super) splitter: u32,
    /// Host output pin connected to a guest input.
    video: Option<VideoTarget>,
    /// Mixer stream of a host audio renderer.
    audio: Option<u64>,
    /// Host output pin feeding a guest audio renderer.
    audio_guest: Option<u32>,
    /// Thread id of the guest audio input's [`AudioFeed`].
    audio_feed: Option<u32>,
    wake: Handle,
    generation: u32,
    seen_generation: u32,
    stopping: bool,
    prerolled: bool,
    /// At least one video picture has been output in the current segment.
    video_rendered: bool,
    ending: bool,
    ended: bool,
    discontinuity: bool,
    segment: i64,
    /// PCM for the host mixer stream.
    pending_audio: VecDeque<AudioFrame>,
    audio_state: AudioState,
    /// The mixer stream was told the graph paused; queued PCM must not play on.
    audio_paused: bool,
    host: bool,
    deadline: Option<u64>,
    waiting_worker: bool,
    next_video_deadline: Option<u64>,
    audio_end: u64,
    updates: VecDeque<Result<adv_device::media::Update, adv_device::media::Error>>,
    decoded_end: bool,
    compressed: Option<VecDeque<(u32, adv_device::media::Packet)>>,
    /// Media time a video-only stream has reached without a reference clock.
    free_us: Option<u64>,
    /// Reused RGB conversion scratch buffer for guest video delivery.
    video_scratch: Vec<u8>,
    /// A guest renderer may submit the base image itself inside Receive.
    receiving: Option<adv_machine::CtxId>,
    video_device: Option<(u64, u64)>,
}

impl Session {
    fn queue_audio(&mut self, frames: Vec<AudioFrame>, eof: bool) {
        self.pending_audio.extend(frames);
        if eof && self.audio_state == AudioState::Decoding {
            self.audio_state = AudioState::Draining;
        }
    }
}

/// The delivery thread of one guest audio input.
pub(crate) struct AudioFeed {
    graph: u32,
    pin: u32,
    wake: Handle,
    queue: VecDeque<AudioFrame>,
    segment: i64,
    discontinuity: bool,
    /// EndOfStream follows the queued samples.
    end: bool,
    stopping: bool,
}

enum End {
    Guest(u32),
    VideoRenderer(u32),
    AudioRenderer,
}

#[derive(Clone, Copy, Debug)]
enum VideoTarget {
    Guest(u32),
    Host(u32),
}

/// Follow host-to-host connections from a splitter output to its stream's end.
fn follow(env: &Env<'_>, mut out: u32) -> Option<End> {
    let state = env.ext.get::<State>();
    for _ in 0..8 {
        let pin = state.pins.get(&out)?;
        if pin.peer == 0 {
            return None;
        }
        let Some(peer) = state.pins.get(&pin.peer) else {
            return Some(End::Guest(out));
        };
        let filter = state.filters.get(&peer.filter)?;
        match filter.role {
            Role::AudioRenderer => return Some(End::AudioRenderer),
            Role::VideoRenderer => return Some(End::VideoRenderer(peer.filter)),
            Role::VideoDecoder | Role::AudioDecoder => {
                out = *filter.pins.iter().find(|p| state.pins[p].dir == OUTPUT)?;
            }
            Role::Splitter | Role::FileSource | Role::DmoDecoder => return None,
        }
    }
    None
}

/// Host renderers a session feeds. Guest renderers downstream of it are
/// counted with the graph's guest members.
fn host_renderers(video: Option<VideoTarget>, audio: bool) -> u32 {
    u32::from(matches!(video, Some(VideoTarget::Host(_)))) + u32::from(audio)
}

/// Start streaming a splitter; returns how many host renderers will report
/// completion.
pub(crate) fn start(env: &mut Env<'_>, graph: u32, filter: u32) -> u32 {
    let state_ref = state(env);
    let Some(f) = state_ref.filters.get(&filter) else {
        return 0;
    };
    if f.role != Role::Splitter || f.source.is_none() {
        return 0;
    }
    let outputs: Vec<u32> = f
        .pins
        .iter()
        .copied()
        .filter(|p| state_ref.pins[p].dir == OUTPUT)
        .collect();
    let (mut video, mut audio_renderer, mut audio_guest) = (None, false, None);
    for out in outputs {
        match follow(env, out) {
            Some(End::Guest(pin)) if state(env).pins[&pin].major == MEDIATYPE_AUDIO => {
                audio_guest = Some(pin);
            }
            Some(End::Guest(pin)) if video.is_none() => video = Some(VideoTarget::Guest(pin)),
            Some(End::VideoRenderer(renderer)) if video.is_none() => {
                video = Some(VideoTarget::Host(renderer));
            }
            Some(End::AudioRenderer) => audio_renderer = true,
            _ => {}
        }
    }
    if video.is_none() && !audio_renderer && audio_guest.is_none() {
        return 0;
    }
    let poll_wake = env.sys.poll_wake.clone();
    let guest_video = match video {
        Some(VideoTarget::Guest(pin)) => Some(pin),
        _ => None,
    };
    let rgb = guest_video.and_then(|pin| rgb_layout(state(env).pins[&pin].mt.as_ref()?));
    if let Some(decoder) = state(env)
        .filters
        .get_mut(&filter)
        .and_then(|f| f.source.as_mut()?.decoder.as_mut())
    {
        decoder.set_wake(poll_wake);
        let _ = decoder.set_cpu_only(guest_video.is_some(), rgb);
    }
    let audio = audio_renderer
        .then(|| env.ext.try_get_mut::<Sound>())
        .flatten()
        .filter(|sound| sound.enabled)
        .and_then(Sound::allocate_audio_id);
    let wake = env.sys.objects.insert(Object::Event {
        manual_reset: false,
        signaled: false,
    });
    let id = state(env).next_session;
    state(env).next_session += 1;
    state(env).sessions.insert(
        id,
        Session {
            graph,
            splitter: filter,
            video,
            audio,
            audio_guest,
            audio_feed: None,
            wake,
            generation: 1,
            seen_generation: 0,
            stopping: false,
            prerolled: false,
            video_rendered: false,
            ending: false,
            ended: false,
            discontinuity: true,
            segment: 0,
            pending_audio: VecDeque::new(),
            audio_state: AudioState::Decoding,
            audio_paused: false,
            host: false,
            deadline: Some(0),
            waiting_worker: false,
            next_video_deadline: None,
            audio_end: 0,
            updates: VecDeque::new(),
            decoded_end: false,
            compressed: None,
            free_us: None,
            video_scratch: Vec::new(),
            receiving: None,
            video_device: None,
        },
    );
    // Decoded audio for a guest renderer (not a guest decoder taking the
    // splitter's packets) goes through a delivery thread of its own.
    if let Some(pin) = audio_guest
        && state(env).pins[&pin].filter != filter
    {
        start_feed(env, id, graph, pin);
    }
    apply_volume(env, graph);
    if env.ext.try_get::<Host>().is_some() {
        let native = !matches!(video, Some(VideoTarget::Guest(_))) && audio_guest.is_none();
        session(env, id).host = native;
        if !native {
            state(env).pending_threads.push(id);
        }
        return host_renderers(video, audio_renderer);
    }
    if let Err(error) = spawn(env, "dshow-stream", id) {
        log::warn!("DirectShow: stream thread: {error}");
        state(env).sessions.remove(&id);
        env.sys.objects.close(wake);
        return 0;
    }
    log::info!("DirectShow: streaming splitter {filter:#x} (video={video:?}, audio={audio:?})");
    host_renderers(video, audio_renderer)
}

fn start_feed(env: &mut Env<'_>, session: u32, graph: u32, pin: u32) {
    let wake = env.sys.objects.insert(Object::Event {
        manual_reset: false,
        signaled: false,
    });
    let id = state(env).next_session;
    state(env).next_session += 1;
    state(env).audio_feeds.insert(
        id,
        AudioFeed {
            graph,
            pin,
            wake,
            queue: VecDeque::new(),
            segment: 0,
            discontinuity: true,
            end: false,
            stopping: false,
        },
    );
    if let Err(error) = spawn(env, "dshow-audio", id) {
        log::warn!("DirectShow: audio delivery thread: {error}");
        state(env).audio_feeds.remove(&id);
        env.sys.objects.close(wake);
        return;
    }
    self::session(env, session).audio_feed = Some(id);
}

/// Run `f` on `session`'s audio feed and wake its thread.
fn feed_update(env: &mut Env<'_>, session: u32, f: impl FnOnce(&mut AudioFeed)) {
    let Some(id) = self::session(env, session).audio_feed else {
        return;
    };
    if let Some(feed) = state(env).audio_feeds.get_mut(&id) {
        f(feed);
        let wake = feed.wake;
        env.sys.set_event(wake);
    }
}

/// Deliver one more picture after a running graph pauses.
pub(crate) fn repreroll(env: &mut Env<'_>, id: u32) {
    if let Some(s) = state(env).sessions.get_mut(&id)
        && !s.ended
    {
        s.prerolled = false;
        s.video_rendered = false;
    }
    wake(env, id);
}

pub(crate) fn wake(env: &mut Env<'_>, id: u32) {
    if let Some(stream) = state(env).sessions.get_mut(&id) {
        stream.next_video_deadline = None;
        stream.deadline = Some(0);
        let wake = stream.wake;
        env.sys.set_event(wake);
    }
}

pub(crate) fn stop(env: &mut Env<'_>, id: u32) {
    if let Some(session) = state(env).sessions.get_mut(&id) {
        session.stopping = true;
    }
    wake(env, id);
}

/// Whether a stream thread of `graph` (not a host-serviced session) is live.
pub(super) fn threads_running(env: &mut Env<'_>, graph: u32) -> bool {
    let state = state(env);
    state.sessions.values().any(|s| s.graph == graph && !s.host)
        || state.audio_feeds.values().any(|f| f.graph == graph)
}

pub(crate) fn seek(env: &mut Env<'_>, id: u32, _position: i64) {
    if let Some(session) = state(env).sessions.get_mut(&id) {
        session.generation += 1;
    }
    wake(env, id);
}

/// IBasicAudio volume (hundredths of a dB) and balance onto the mixer streams.
pub(crate) fn apply_volume(env: &mut Env<'_>, graph: u32) {
    let Some(g) = state(env).graphs.get(&graph) else {
        return;
    };
    let gain = |db100: i32| 10f32.powf(db100 as f32 / 2000.0);
    let base = gain(g.volume);
    let (left, right) = if g.balance > 0 {
        (base * gain(-g.balance), base)
    } else {
        (base, base * gain(g.balance))
    };
    let mut streams: Vec<u64> = state(env)
        .sessions
        .values()
        .filter(|s| s.graph == graph)
        .filter_map(|s| s.audio)
        .collect();
    streams.extend(super::dmo::audio_streams(env, graph));
    if let Some(sound) = env.ext.try_get_mut::<Sound>() {
        for stream in streams {
            sound.audio.set_stereo_gain(stream, [left, right]);
        }
    }
}

/// Start the guest thread `id` at [`thread_entry`]; with a host, at its next
/// call boundary.
fn spawn(env: &mut Env<'_>, name: &str, id: u32) -> Result<(), String> {
    if env.ext.try_get::<Host>().is_some() {
        state(env).pending_threads.push(id);
        return Ok(());
    }
    let entry = env
        .sys
        .thunks
        .publish(env.cpu, "quartz.dll", THREAD_ENTRY)
        .map_err(|e| e.to_string())?;
    env.sys
        .spawn(env.cpu, name, entry, &[id], 0x10000)
        .map(|_| ())
        .map_err(|e| format!("{e:?}"))
}

/// A worker for `graph`'s asynchronous Run, as quartz's thread pool work.
pub(super) fn spawn_async_run(
    env: &mut Env<'_>,
    graph: u32,
    generation: u64,
    then: impl FnOnce(&mut Env<'_>, u32) -> Outcome + 'static,
) -> Outcome {
    let id = state(env).next_session;
    state(env).next_session += 1;
    state(env).async_runs.insert(id, (graph, generation));
    let done = move |env: &mut Env<'_>, hr| {
        if hr != S_OK {
            state(env).async_runs.remove(&id);
        }
        then(env, hr)
    };
    if let Some(thread) = env.ext.try_get::<Host>().map(|host| host.thread) {
        let outcome = thread(env, id);
        return after(
            env,
            outcome,
            Box::new(move |env, results| done(env, results[0])),
        );
    }
    match spawn(env, "dshow-run", id) {
        Ok(()) => done(env, S_OK),
        Err(error) => {
            log::warn!("DirectShow: graph run thread: {error}");
            done(env, E_FAIL)
        }
    }
}

pub(crate) fn thread_failed(env: &mut Env<'_>, id: u32, hr: u32) {
    let graph = if let Some(feed) = state(env).audio_feeds.remove(&id) {
        env.sys.objects.close(feed.wake);
        let session = state(env).sessions.iter_mut().find_map(|(&session_id, s)| {
            (s.audio_feed == Some(id)).then(|| {
                s.audio_feed = None;
                session_id
            })
        });
        if let Some(session) = session {
            stop(env, session);
        }
        feed.graph
    } else if let Some(session) = state(env).sessions.remove(&id) {
        env.sys.objects.close(session.wake);
        if let Some(feed) = session
            .audio_feed
            .and_then(|id| state(env).audio_feeds.get_mut(&id))
        {
            feed.stopping = true;
            let wake = feed.wake;
            env.sys.set_event(wake);
        }
        session.graph
    } else {
        return;
    };
    graph::notify(env, graph, EC_ERRORABORT, hr, 0);
    if !threads_running(env, graph)
        && let Some(g) = state(env).graphs.get(&graph)
    {
        let idle = g.idle;
        env.sys.set_event(idle);
    }
}

pub(crate) fn thread_entry(env: &mut Env<'_>) -> Outcome {
    let id = env.arg(0);
    if let Some((graph, generation)) = state(env).async_runs.remove(&id) {
        return graph::async_run(env, graph, generation);
    }
    if state(env).audio_feeds.contains_key(&id) {
        return feed(env, id);
    }
    pump(env, id)
}

fn session<'a>(env: &'a mut Env<'_>, id: u32) -> &'a mut Session {
    state(env).sessions.get_mut(&id).unwrap()
}

fn pump(env: &mut Env<'_>, id: u32) -> Outcome {
    let Some(s) = state(env).sessions.get(&id) else {
        return Outcome::Return(0);
    };
    let (graph, stopping, generation, seen, ending, ended, prerolled, video_rendered, splitter) = (
        s.graph,
        s.stopping,
        s.generation,
        s.seen_generation,
        s.ending,
        s.ended,
        s.prerolled,
        s.video_rendered,
        s.splitter,
    );
    let graph_state = state(env)
        .graphs
        .get(&graph)
        .map(|g| (g.state, g.members_paused()));
    if stopping || graph_state.is_none_or(|(g, _)| g == graph::STOPPED) {
        return finish(env, id);
    }
    if generation != seen {
        return begin_segment(env, id);
    }
    if ending {
        return end_of_stream(env, id);
    }
    if session(env, id).compressed.is_some() {
        if ended {
            return wait(env, id, None);
        }
        return deliver_compressed(env, id);
    }
    let paused = graph_state.is_some_and(|(_, paused)| paused);
    sync_audio_pause(env, id, paused);
    if ended || (paused && prerolled) {
        return wait(env, id, None);
    }
    if !paused && session(env, id).host {
        push_audio(env, id);
        if !session(env, id).pending_audio.is_empty() {
            return wait(env, id, Some(env.sys.clock.now_us() + POLL_US));
        }
    }
    let clock = graph::clock_sample(env);
    if let Some(g) = state(env).graphs.get_mut(&graph) {
        g.sync_origin(clock);
    }
    let s = session(env, id);
    // Without a clock, renderers take pictures as soon as they come: a
    // video-only stream decodes picture after picture instead of following time.
    let unclocked =
        s.audio.is_none() && s.audio_guest.is_none() && state(env).graphs[&graph].free_running();
    let free = unclocked && !paused;
    let position = match session(env, id).free_us {
        Some(us) if unclocked => (us * 10) as i64,
        _ => graph::stream_position(env, graph),
    };
    let media_us = (position.max(0) / 10) as u64;
    let native = env.ext.try_get::<Host>().is_some();
    let preroll = free || paused && !prerolled && !video_rendered;
    let update = if native && !session(env, id).host {
        match session(env, id).updates.pop_front() {
            Some(update) => Some(update),
            // The producer signals this event for samples, errors and EOF.
            None => return wait(env, id, None),
        }
    } else {
        let update = state(env)
            .filters
            .get_mut(&splitter)
            .and_then(|f| f.source.as_mut()?.decoder.as_mut())
            .map(|decoder| {
                if native {
                    if preroll {
                        decoder.poll_preroll(media_us)
                    } else {
                        decoder.poll_frame(media_us)
                    }
                } else if preroll {
                    decoder.preroll_at(media_us).map(Some)
                } else {
                    decoder.frame_at(media_us).map(Some)
                }
            });
        let update = match update {
            Some(Ok(None)) => {
                session(env, id).waiting_worker = true;
                let deadline = if env.sys.poll_wake.is_some() {
                    None
                } else {
                    Some(env.sys.clock.now_us() + 1000)
                };
                return wait(env, id, deadline);
            }
            Some(Ok(Some(update))) => {
                session(env, id).waiting_worker = false;
                Some(Ok(update))
            }
            Some(Err(error)) => {
                session(env, id).waiting_worker = false;
                Some(Err(error))
            }
            None => None,
        };
        if free && let Some(Ok(update)) = &update {
            // Past the last picture, step on to the decoder's end time.
            session(env, id).free_us = Some(
                update
                    .video
                    .as_ref()
                    .map_or(media_us + FREE_END_STEP_US, |frame| frame.pts_us + 1),
            );
        }
        update
    };
    process_update(env, id, update, position, paused)
}

/// Pause or resume queued PCM with the graph; the mixer shifts the stream's
/// timeline by the paused time.
fn sync_audio_pause(env: &mut Env<'_>, id: u32, paused: bool) {
    let s = session(env, id);
    let (Some(stream), current) = (s.audio, s.audio_paused) else {
        return;
    };
    if current == paused {
        return;
    }
    let now = env.sys.clock.now_us();
    let Some(sound) = env.ext.try_get_mut::<Sound>() else {
        return;
    };
    sound.audio.pause_pcm(stream, paused, now);
    session(env, id).audio_paused = paused;
}

fn process_update(
    env: &mut Env<'_>,
    id: u32,
    update: Option<Result<adv_device::media::Update, adv_device::media::Error>>,
    position: i64,
    paused: bool,
) -> Outcome {
    let graph = session(env, id).graph;
    let media_us = (position.max(0) / 10) as u64;
    let update = match update {
        Some(Ok(update)) => update,
        Some(Err(error)) => {
            return abort_stream(
                env,
                id,
                E_FAIL,
                &format!("decode at {media_us} us: {error}"),
            );
        }
        None => {
            return abort_stream(
                env,
                id,
                VFW_E_UNSUPPORTED_STREAM,
                "stream decoder unavailable",
            );
        }
    };
    let stats = env.ext.get_or_default::<Playback>();
    stats.video_frames += u64::from(update.video.is_some());
    stats.audio_frames += update.audio.len() as u64;
    let s = session(env, id);
    if s.audio.is_some() {
        s.queue_audio(update.audio, update.audio_eof);
    } else {
        feed_update(env, id, |feed| feed.queue.extend(update.audio));
    }
    if !paused {
        push_audio(env, id);
    }
    let then = move |env: &mut Env<'_>| {
        let past_stop = state(env).graphs[&graph]
            .stop
            .is_some_and(|stop| position >= stop);
        let ended = update.ended || past_stop;
        let next_video_us = update.next_video_us;
        let free = {
            let s = session(env, id);
            s.audio.is_none()
                && s.audio_guest.is_none()
                && state(env).graphs[&graph].free_running()
                && !paused
        };
        let next_deadline = next_frame_deadline(
            env.sys.clock.now_us(),
            media_us,
            next_video_us,
            paused,
            free,
            !session(env, id).pending_audio.is_empty(),
        );
        let s = session(env, id);
        if update.video.is_some() {
            s.video_rendered = true;
        }
        if paused && (s.video.is_none() || s.video_rendered || ended) {
            s.prerolled = true;
        }
        let video = s.video;
        match (update.video, video) {
            (Some(frame), Some(VideoTarget::Guest(pin))) if !past_stop => {
                deliver(env, id, pin, frame, move |env| {
                    if ended {
                        end_of_stream(env, id)
                    } else {
                        pump(env, id)
                    }
                })
            }
            (Some(frame), Some(VideoTarget::Host(renderer))) if !past_stop => {
                if !state(env)
                    .filters
                    .get(&renderer)
                    .is_some_and(|f| f.graph == graph)
                {
                    return abort_stream(
                        env,
                        id,
                        VFW_E_NOT_CONNECTED,
                        "video renderer was detached",
                    );
                }
                match video::publish(env, graph, frame) {
                    Ok(outcome) => {
                        if let Some(v) = state(env)
                            .filters
                            .get_mut(&renderer)
                            .and_then(|f| f.vmr.as_mut())
                        {
                            v.prerolled = true;
                        }
                        match outcome {
                            Some(outcome) => outcome,
                            None if ended => end_of_stream(env, id),
                            None if session(env, id).host => wait(env, id, Some(next_deadline)),
                            None => pump(env, id),
                        }
                    }
                    Err(hr) => abort_stream(env, id, hr, "video presentation failed"),
                }
            }
            _ if ended => end_of_stream(env, id),
            _ => wait(env, id, Some(next_deadline)),
        }
    };
    then(env)
}

fn wait(env: &mut Env<'_>, id: u32, deadline: Option<u64>) -> Outcome {
    session(env, id).deadline = deadline;
    let handle = session(env, id).wake;
    Outcome::block(Wait::Object { handle, deadline }, move |env, _| {
        pump(env, id)
    })
}

fn finish(env: &mut Env<'_>, id: u32) -> Outcome {
    let audio = state(env).sessions.get(&id).and_then(|s| s.audio);
    if let (Some(stream), Some(sound)) = (audio, env.ext.try_get_mut::<Sound>()) {
        sound.audio.remove_pcm(stream);
    }
    feed_update(env, id, |feed| feed.stopping = true);
    if let Some(s) = state(env).sessions.remove(&id) {
        env.sys.objects.close(s.wake);
        if !threads_running(env, s.graph)
            && let Some(graph) = state(env).graphs.get(&s.graph)
        {
            let idle = graph.idle;
            env.sys.set_event(idle);
        }
    }
    Outcome::Return(0)
}

/// A failed delivery does not notify renderers of successful end-of-stream.
/// Report the error to the graph, discard queued PCM and end this stream thread.
fn abort_stream(env: &mut Env<'_>, id: u32, hresult: u32, reason: &str) -> Outcome {
    let graph = session(env, id).graph;
    if matches!(session(env, id).video, Some(VideoTarget::Host(_))) {
        video::detach(env, graph);
    }
    log::warn!("DirectShow: {reason} ({hresult:#x})");
    adv_abi::warn_unavailable(env, "DirectShowStream", reason);
    graph::notify(env, graph, EC_ERRORABORT, hresult, 0);
    graph::flush_posts(env, Box::new(move |env, _| finish(env, id)))
}

/// Start (or, after a seek, flush and restart) a segment at the graph position.
fn begin_segment(env: &mut Env<'_>, id: u32) -> Outcome {
    let s = session(env, id);
    let flush = s.seen_generation != 0;
    let (graph, splitter, video, audio, audio_guest) =
        (s.graph, s.splitter, s.video, s.audio, s.audio_guest);
    if let (Some(stream), Some(sound)) = (audio, env.ext.try_get_mut::<Sound>())
        && flush
    {
        sound.audio.flush_pcm(stream);
    }
    let direct: Vec<_> = match video {
        Some(VideoTarget::Guest(pin)) => Some(pin),
        _ => None,
    }
    .into_iter()
    .chain(audio_guest)
    .filter(|pin| env.ext.get::<State>().pins[pin].filter == splitter)
    .collect();
    let raw = !direct.is_empty();
    let position = if raw {
        state(env).filters[&splitter].position
    } else {
        graph::stream_position(env, graph).max(0)
    };
    let stop = if raw {
        let f = &state(env).filters[&splitter];
        f.stop
            .unwrap_or_else(|| f.source.as_ref().map_or(0, |s| s.duration_us as i64 * 10))
    } else {
        state(env).graphs[&graph]
            .stop
            .unwrap_or_else(|| graph::duration(env, graph))
    };
    if raw {
        let state = state(env);
        let mut packets = Vec::new();
        if let Some(media) = &state.filters[&splitter].packets {
            for stream in &media.streams {
                let major = match stream.format {
                    adv_device::media::CodecFormat::Audio { .. } => MEDIATYPE_AUDIO,
                    _ => MEDIATYPE_VIDEO,
                };
                if let Some(&pin) = direct.iter().find(|p| state.pins[p].major == major) {
                    packets.extend(
                        stream
                            .packets
                            .iter()
                            .filter(|p| {
                                p.time_100ns >= position.max(0) as u64
                                    && p.time_100ns < stop.max(0) as u64
                            })
                            .cloned()
                            .map(|p| (pin, p)),
                    );
                }
            }
        }
        packets.sort_by_key(|(_, p)| p.time_100ns);
        session(env, id).compressed = Some(packets.into());
    }
    let native = env.ext.try_get::<Host>().is_some();
    if let Some(decoder) = state(env)
        .filters
        .get_mut(&splitter)
        .and_then(|f| f.source.as_mut()?.decoder.as_mut())
        && flush
        && let Err(error) = if native {
            decoder.request_seek((position / 10) as u64)
        } else {
            decoder.seek((position / 10) as u64)
        }
    {
        return abort_stream(env, id, E_FAIL, &format!("seek to {position}: {error}"));
    }
    let s = session(env, id);
    s.seen_generation = s.generation;
    s.ending = false;
    s.ended = false;
    s.prerolled = false;
    s.video_rendered = false;
    s.video_device = None;
    s.discontinuity = true;
    s.pending_audio.clear();
    s.audio_state = AudioState::Decoding;
    s.updates.clear();
    s.decoded_end = false;
    s.waiting_worker = false;
    s.next_video_deadline = None;
    s.free_us = None;
    s.audio_end = 0;
    if flush {
        s.audio_paused = false;
    }
    s.segment = position;
    feed_update(env, id, |feed| {
        feed.queue.clear();
        feed.segment = position;
        feed.discontinuity = true;
        feed.end = false;
    });
    if let Some(VideoTarget::Host(renderer)) = video
        && let Some(v) = state(env)
            .filters
            .get_mut(&renderer)
            .and_then(|f| f.vmr.as_mut())
    {
        v.eos = false;
        v.prerolled = false;
    }
    let mut calls = VecDeque::new();
    let video_guest = match video {
        Some(VideoTarget::Guest(pin)) => Some(pin),
        _ => None,
    };
    for pin in video_guest.into_iter().chain(audio_guest) {
        let peer = state(env).pins[&pin].peer;
        if flush {
            calls.push_back(Call(peer, 15, vec![]));
            calls.push_back(Call(peer, 16, vec![]));
        }
        let rate = 1.0f64.to_bits();
        calls.push_back(Call(
            peer,
            17,
            vec![
                position as u32,
                (position >> 32) as u32,
                stop as u32,
                (stop >> 32) as u32,
                rate as u32,
                (rate >> 32) as u32,
            ],
        ));
    }
    chain(
        env,
        calls,
        Vec::new(),
        Box::new(move |env, _| pump(env, id)),
    )
}

fn end_of_stream(env: &mut Env<'_>, id: u32) -> Outcome {
    let s = session(env, id);
    s.ending = true;
    let (graph, video, audio, audio_guest, audio_feed) =
        (s.graph, s.video, s.audio, s.audio_guest, s.audio_feed);
    // Pending PCM must precede End in the same FIFO; an accepted End cannot
    // strand frames that were refused by the data queue on the previous pass.
    push_audio(env, id);
    if !session(env, id).pending_audio.is_empty() {
        let deadline = env.sys.clock.now_us() + POLL_US;
        return wait(env, id, Some(deadline));
    }
    if session(env, id).host
        && audio.is_some()
        && ((env.ext.get::<State>().graphs[&graph]
            .position(graph::clock_sample(env))
            .max(0)
            / 10) as u64)
            < session(env, id).audio_end
    {
        return wait(env, id, Some(env.sys.clock.now_us() + POLL_US));
    }
    let s = session(env, id);
    s.ending = false;
    s.ended = true;
    let renderer_audio = follow_audio(env, id);
    if renderer_audio {
        graph::notify(env, graph, EC_COMPLETE, 0, 0);
    }
    let mut calls = VecDeque::new();
    if audio_feed.is_some() {
        // EndOfStream follows the samples still queued on that thread.
        feed_update(env, id, |feed| feed.end = true);
    } else if let Some(pin) = audio_guest {
        calls.push_back(Call(state(env).pins[&pin].peer, 14, vec![]));
    }
    match video {
        Some(VideoTarget::Guest(pin)) => {
            calls.push_back(Call(state(env).pins[&pin].peer, 14, vec![]));
        }
        Some(VideoTarget::Host(renderer)) => {
            if let Some(v) = state(env)
                .filters
                .get_mut(&renderer)
                .and_then(|f| f.vmr.as_mut())
            {
                v.eos = true;
            }
            graph::notify(env, graph, EC_COMPLETE, 0, 0);
        }
        None => {}
    }
    chain(
        env,
        calls,
        Vec::new(),
        Box::new(move |env, _| graph::flush_posts(env, Box::new(move |env, _| pump(env, id)))),
    )
}

/// Whether this session feeds a host audio renderer (counted in `expected`).
fn follow_audio(env: &mut Env<'_>, id: u32) -> bool {
    let splitter = session(env, id).splitter;
    let state = state(env);
    let outputs: Vec<u32> = state.filters[&splitter]
        .pins
        .iter()
        .copied()
        .filter(|p| state.pins[p].dir == OUTPUT)
        .collect();
    outputs
        .into_iter()
        .any(|out| matches!(follow(env, out), Some(End::AudioRenderer)))
}

fn push_audio(env: &mut Env<'_>, id: u32) {
    let clock = graph::clock_sample(env);
    let now = clock.guest_us;
    let graph = session(env, id).graph;
    // Use the same instant for graph position and guest PTS, after decoding.
    // Timed by where sound mixed now lands, it is heard as graph time
    // reaches it.
    let media_us = state(env).graphs[&graph].mixed_position(clock).max(0) / 10;
    let Some(stream) = session(env, id).audio else {
        return;
    };
    while let Some(frame) = session(env, id).pending_audio.pop_front() {
        let block = PcmBlock {
            stream_id: stream,
            guest_pts_us: (now as i64 + frame.pts_us as i64 - media_us).max(0) as u64,
            sample_rate: frame.sample_rate,
            channels: frame.channels,
            samples: frame.samples,
        };
        let Some(sound) = env.ext.try_get_mut::<Sound>() else {
            return;
        };
        let end = frame.pts_us
            + block.samples.len() as u64 * 1_000_000
                / (u64::from(block.sample_rate) * u64::from(block.channels));
        if let Err(block) = sound.audio.push_pcm(block) {
            // The mixer queue is full; retry on the next pass.
            session(env, id).pending_audio.push_front(AudioFrame {
                pts_us: frame.pts_us,
                sample_rate: block.sample_rate,
                channels: block.channels,
                samples: block.samples,
            });
            return;
        }
        session(env, id).audio_end = session(env, id).audio_end.max(end);
    }
    // Decoding can finish well before the last picture. End the mixer stream
    // behind its last block, even if it took several passes to accept it.
    let s = session(env, id);
    if s.audio_state != AudioState::Ended
        && (s.audio_state == AudioState::Draining || s.ending)
        && let Some(sound) = env.ext.try_get_mut::<Sound>()
    {
        sound.audio.end_pcm(stream);
        session(env, id).audio_state = AudioState::Ended;
    }
}

fn deliver_compressed(env: &mut Env<'_>, id: u32) -> Outcome {
    let Some((pin, packet)) = session(env, id).compressed.as_mut().unwrap().pop_front() else {
        return end_of_stream(env, id);
    };
    let p = &state(env).pins[&pin];
    let (mem, allocator) = (p.mem, p.allocator);
    let Some(sample) = sample::take(env, allocator) else {
        session(env, id)
            .compressed
            .as_mut()
            .unwrap()
            .push_front((pin, packet));
        return wait(env, id, Some(env.sys.clock.now_us() + POLL_US));
    };
    let s = &state(env).samples[&sample];
    let (buffer, capacity) = (s.buffer, s.size as usize);
    let size = packet.data.len().min(capacity);
    let _ = env.cpu.write(buffer, &packet.data[..size]);
    let start = packet.time_100ns as i64 - session(env, id).segment;
    let s = state(env).samples.get_mut(&sample).unwrap();
    s.actual = size as u32;
    s.time = Some((start, start + packet.duration_100ns as i64));
    guest_call(env, mem, 6, vec![sample], move |env, hr| {
        release(env, sample);
        if hr & 0x8000_0000 != 0 {
            return abort_stream(env, id, hr, "compressed Receive failed");
        }
        pump(env, id)
    })
}

/// A guest audio input's delivery thread. Samples go out paused or running;
/// the renderer holds one in Receive until it runs, which completes its pause.
fn feed(env: &mut Env<'_>, id: u32) -> Outcome {
    let all = state(env);
    let f = &all.audio_feeds[&id];
    let (graph, pin, wake, stopping, queued, end) = (
        f.graph,
        f.pin,
        f.wake,
        f.stopping,
        !f.queue.is_empty(),
        f.end,
    );
    let stopped = all
        .graphs
        .get(&graph)
        .is_none_or(|g| g.state == graph::STOPPED);
    if stopping {
        return leave_feed(env, id);
    }
    if queued && !stopped {
        return deliver_audio(env, id);
    }
    if end && !queued {
        state(env).audio_feeds.get_mut(&id).unwrap().end = false;
        let peer = state(env).pins[&pin].peer;
        return chain(
            env,
            [Call(peer, 14, vec![])].into(),
            Vec::new(),
            Box::new(move |env, _| feed(env, id)),
        );
    }
    Outcome::block(
        Wait::Object {
            handle: wake,
            deadline: None,
        },
        move |env, _| feed(env, id),
    )
}

fn leave_feed(env: &mut Env<'_>, id: u32) -> Outcome {
    if let Some(feed) = state(env).audio_feeds.remove(&id) {
        env.sys.objects.close(feed.wake);
        if !threads_running(env, feed.graph)
            && let Some(graph) = state(env).graphs.get(&feed.graph)
        {
            let idle = graph.idle;
            env.sys.set_event(idle);
        }
    }
    Outcome::Return(0)
}

fn deliver_audio(env: &mut Env<'_>, id: u32) -> Outcome {
    let f = &state(env).audio_feeds[&id];
    let (graph, pin, wake) = (f.graph, f.pin, f.wake);
    let p = &state(env).pins[&pin];
    let (mem, allocator) = (p.mem, p.allocator);
    let Some(sample) = sample::take(env, allocator) else {
        return Outcome::block(
            Wait::Object {
                handle: wake,
                deadline: Some(env.sys.clock.now_us() + POLL_US),
            },
            move |env, _| feed(env, id),
        );
    };
    let f = state(env).audio_feeds.get_mut(&id).unwrap();
    let frame = f.queue.pop_front().unwrap();
    let discontinuity = std::mem::take(&mut f.discontinuity);
    let segment = f.segment;
    let graph_state = &state(env).graphs[&graph];
    let base = 10f32.powf(graph_state.volume as f32 / 2000.0);
    let gains = [
        base * 10f32.powf(-graph_state.balance.max(0) as f32 / 2000.0),
        base * 10f32.powf(graph_state.balance.min(0) as f32 / 2000.0),
    ];
    let bytes: Vec<u8> = frame
        .samples
        .iter()
        .enumerate()
        .flat_map(|(i, value)| {
            let channel = i % usize::from(frame.channels);
            let gain = if frame.channels == 1 {
                base
            } else {
                gains[channel.min(1)]
            };
            ((*value * gain * 32768.0) as i16).to_le_bytes()
        })
        .collect();
    let sample_data = &state(env).samples[&sample];
    let (buffer, capacity) = (sample_data.buffer, sample_data.size as usize);
    if bytes.len() > capacity || env.cpu.write(buffer, &bytes).is_err() {
        release(env, sample);
        return abort_feed(env, id, E_FAIL, "audio sample write failed");
    }
    let duration = frame.samples.len() as i64 * 10_000_000
        / (i64::from(frame.sample_rate) * i64::from(frame.channels));
    let start = frame.pts_us as i64 * 10 - segment;
    let sample_data = state(env).samples.get_mut(&sample).unwrap();
    sample_data.actual = bytes.len() as u32;
    sample_data.time = Some((start, start + duration));
    sample_data.discontinuity = discontinuity;
    guest_call(env, mem, 6, vec![sample], move |env, hr| {
        release(env, sample);
        if hr & 0x8000_0000 != 0 && !state(env).audio_feeds[&id].stopping {
            return abort_feed(env, id, hr, "audio Receive failed");
        }
        feed(env, id)
    })
}

/// A refused sample ends this input's delivery, as a failed Receive ends a
/// quartz output queue; the graph hears of it.
fn abort_feed(env: &mut Env<'_>, id: u32, hresult: u32, reason: &str) -> Outcome {
    let f = state(env).audio_feeds.get_mut(&id).unwrap();
    f.queue.clear();
    f.end = false;
    let graph = f.graph;
    log::warn!("DirectShow: {reason} ({hresult:#x})");
    adv_abi::warn_unavailable(env, "DirectShowStream", reason);
    graph::notify(env, graph, EC_ERRORABORT, hresult, 0);
    graph::flush_posts(env, Box::new(move |env, _| feed(env, id)))
}

fn deliver(
    env: &mut Env<'_>,
    id: u32,
    pin: u32,
    frame: VideoFrame,
    then: impl FnOnce(&mut Env<'_>) -> Outcome + 'static,
) -> Outcome {
    let p = &state(env).pins[&pin];
    let (mem, allocator) = (p.mem, p.allocator);
    let Some(mt) = p.mt.clone() else {
        return then(env);
    };
    if mem == 0 || allocator == 0 {
        return then(env);
    }
    let Some(sample) = sample::take(env, allocator) else {
        log::debug!("DirectShow: no free sample; dropping a frame");
        return then(env);
    };
    let s = &state(env).samples[&sample];
    let (buffer, capacity) = (s.buffer, s.size.min(mt.sample_size) as usize);
    let length = if let Some(length) = convert_rgb(&frame, &mt, |len| {
        if len > capacity {
            return None;
        }
        env.cpu.writable_bytes(buffer, len)
    }) {
        length
    } else {
        let mut bytes = std::mem::take(&mut session(env, id).video_scratch);
        convert_into(&frame, &mt, &mut bytes);
        let length = bytes.len().min(capacity);
        let write = env.cpu.write(buffer, &bytes[..length]);
        session(env, id).video_scratch = bytes;
        if write.is_err() {
            release(env, sample);
            return then(env);
        }
        length
    };
    let frame_100ns = mt
        .format
        .get(40..48)
        .map_or(0, |b| i64::from_le_bytes(b.try_into().unwrap()))
        .max(1);
    let context = env.context;
    let session = session(env, id);
    session.receiving = Some(context);
    let start = frame.pts_us as i64 * 10 - session.segment;
    let discontinuity = std::mem::take(&mut session.discontinuity);
    let s = state(env).samples.get_mut(&sample).unwrap();
    s.actual = length as u32;
    s.time = Some((start, start + frame_100ns));
    s.sync_point = true;
    s.discontinuity = discontinuity;
    guest_call(env, mem, 6, vec![sample], move |env, hr| {
        self::session(env, id).receiving = None;
        release(env, sample);
        if hr & 0x8000_0000 != 0 {
            log::debug!("DirectShow: Receive returned {hr:#x}");
        }
        then(env)
    })
}

/// Other threads can redraw the same video between Receive calls. Keep the
/// association on the stream so it ends with this segment or graph.
#[cfg(feature = "gpu")]
pub(crate) fn presented_video(env: &mut Env<'_>, device: (u64, u64)) -> Option<(u32, u32)> {
    let state = env.ext.try_get_mut::<State>()?;
    for stream in state.sessions.values_mut() {
        if stream.stopping || stream.ended {
            continue;
        }
        if stream.receiving == Some(env.context) {
            stream.video_device = Some(device);
        }
        if stream.video_device == Some(device)
            && let Some(VideoTarget::Guest(pin)) = stream.video
        {
            let (w, h, _) = state.pins.get(&pin)?.mt.as_ref()?.video_geometry()?;
            return Some((w, h.unsigned_abs()));
        }
    }
    None
}

/// Top-down BGRA into the negotiated RGB layout (bottom-up for positive heights),
/// reusing `out`'s existing allocation across frames.
pub(crate) fn convert_into(frame: &VideoFrame, mt: &MediaType, out: &mut Vec<u8>) {
    if convert_rgb(frame, mt, |len| {
        out.resize(len, 0);
        Some(out)
    })
    .is_none()
    {
        convert_bgra_into(frame.width, frame.height, &frame.bgra(), mt, out);
    }
}

/// The RGB layout of a media type; `None` for UYVY and other depths.
fn rgb_layout(mt: &MediaType) -> Option<RgbLayout> {
    let (width, height, bits) = mt.video_geometry()?;
    if mt.sub == MEDIASUBTYPE_UYVY {
        return None;
    }
    let format = match bits {
        32 => RgbFormat::Bgrx,
        24 => RgbFormat::Bgr24,
        16 if mt.sub == MEDIASUBTYPE_RGB565 => RgbFormat::Rgb565,
        16 => RgbFormat::Rgb555,
        _ => return None,
    };
    Some(RgbLayout {
        format,
        bottom_up: height > 0,
        stride: (width as usize * format.bytes_per_pixel() + 3) & !3,
    })
}

fn convert_rgb<'a>(
    frame: &VideoFrame,
    mt: &MediaType,
    buffer: impl FnOnce(usize) -> Option<&'a mut [u8]>,
) -> Option<usize> {
    let (width, height, bits) = mt.video_geometry()?;
    if width != frame.width || height.unsigned_abs() != frame.height {
        return None;
    }
    if mt.sub == MEDIASUBTYPE_UYVY {
        if bits != 16 || !width.is_multiple_of(2) {
            return None;
        }
        let stride = width as usize * 2;
        let total = stride * frame.height as usize;
        let out = buffer(total)?;
        if !frame.write_uyvy(stride, out) {
            return None;
        }
        return Some(total);
    }
    let RgbLayout {
        format,
        bottom_up,
        stride,
    } = rgb_layout(mt)?;
    let row_bytes = width as usize * format.bytes_per_pixel();
    let total = stride * frame.height as usize;
    let out = buffer(total)?;
    if !frame.write_rgb(format, bottom_up, stride, out) {
        return None;
    }
    if stride > row_bytes {
        for row in out.chunks_mut(stride) {
            row[row_bytes..].fill(0);
        }
    }
    Some(total)
}

pub(crate) fn convert_bgra_into(
    frame_width: u32,
    frame_height: u32,
    bgra: &[u8],
    mt: &MediaType,
    out: &mut Vec<u8>,
) {
    let Some((width, height, bits)) = mt.video_geometry() else {
        out.clear();
        return;
    };
    let uyvy = mt.sub == MEDIASUBTYPE_UYVY;
    if uyvy && (bits != 16 || !width.is_multiple_of(2)) {
        out.clear();
        return;
    }
    let rows = height.unsigned_abs();
    let bytes_per = usize::from(bits / 8);
    let stride = ((width as usize * bytes_per) + 3) & !3;
    let total = stride * rows as usize;
    out.resize(total, 0);
    let (w, h) = (
        width.min(frame_width) as usize,
        rows.min(frame_height) as usize,
    );
    if w < width as usize || h < rows as usize || stride > w * bytes_per {
        if uyvy {
            out.as_chunks_mut::<4>().0.fill([128, 16, 128, 16]);
        } else {
            out.fill(0);
        }
    }
    if uyvy {
        let w = w & !1;
        for y in 0..h {
            let src = &bgra[y * frame_width as usize * 4..];
            let dst = &mut out[y * stride..];
            for x in (0..w).step_by(2) {
                let (b0, g0, r0) = (
                    i32::from(src[x * 4]),
                    i32::from(src[x * 4 + 1]),
                    i32::from(src[x * 4 + 2]),
                );
                let (b1, g1, r1) = (
                    i32::from(src[(x + 1) * 4]),
                    i32::from(src[(x + 1) * 4 + 1]),
                    i32::from(src[(x + 1) * 4 + 2]),
                );
                let y0 = (((66 * r0 + 129 * g0 + 25 * b0 + 128) >> 8) + 16).clamp(0, 255) as u8;
                let y1 = (((66 * r1 + 129 * g1 + 25 * b1 + 128) >> 8) + 16).clamp(0, 255) as u8;
                let (r, g, b) = ((r0 + r1) / 2, (g0 + g1) / 2, (b0 + b1) / 2);
                let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                dst[x * 2..x * 2 + 4].copy_from_slice(&[u, y0, v, y1]);
            }
        }
        return;
    }
    let rgb565 = mt.sub == MEDIASUBTYPE_RGB565;
    for y in 0..h {
        let src = &bgra[y * frame_width as usize * 4..];
        let row = if height > 0 { rows as usize - 1 - y } else { y };
        let dst = &mut out[row * stride..];
        for x in 0..w {
            let (b, g, r) = (src[x * 4], src[x * 4 + 1], src[x * 4 + 2]);
            let d = &mut dst[x * bytes_per..];
            match bits {
                32 => d[..4].copy_from_slice(&[b, g, r, 0]),
                24 => d[..3].copy_from_slice(&[b, g, r]),
                _ => {
                    let value = if rgb565 {
                        (u16::from(r >> 3) << 11) | (u16::from(g >> 2) << 5) | u16::from(b >> 3)
                    } else {
                        (u16::from(r >> 3) << 10) | (u16::from(g >> 3) << 5) | u16::from(b >> 3)
                    };
                    d[..2].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
}

pub(crate) fn convert_bgra(
    frame_width: u32,
    frame_height: u32,
    bgra: &[u8],
    mt: &MediaType,
) -> Vec<u8> {
    let mut out = Vec::new();
    convert_bgra_into(frame_width, frame_height, bgra, mt, &mut out);
    out
}

/// Decode for guest filters at the host boundary; their thread delivers
/// callbacks and samples through guest vtables. Report newly signaled work so
/// the owner resumes the consumer before sleeping on the next frame deadline.
fn produce(env: &mut Env<'_>, id: u32) -> bool {
    let s = session(env, id);
    if s.stopping || s.decoded_end || s.generation != s.seen_generation {
        s.next_video_deadline = None;
        return false;
    }
    let (graph, splitter) = (s.graph, s.splitter);
    let Some(graph_state) = state(env).graphs.get(&graph) else {
        session(env, id).next_video_deadline = None;
        return false;
    };
    if graph_state.state == graph::STOPPED {
        session(env, id).next_video_deadline = None;
        return false;
    }
    let paused = graph_state.members_paused();
    let clocked = !paused && !graph_state.free_running() && graph_state.rate == 1.0;
    if session(env, id).compressed.is_some() {
        return false;
    }
    if paused && session(env, id).prerolled {
        session(env, id).next_video_deadline = None;
        return false;
    }
    sync_audio_pause(env, id, paused);
    if !paused {
        push_audio(env, id);
    }
    let s = session(env, id);
    let (queued, feed) = (
        !s.updates.is_empty() || !s.pending_audio.is_empty(),
        s.audio_feed,
    );
    if queued
        || (clocked
            && !s.waiting_worker
            && s.next_video_deadline
                .is_some_and(|due| due > env.sys.clock.now_us()))
        || feed.is_some_and(|id| {
            state(env)
                .audio_feeds
                .get(&id)
                .is_some_and(|f| f.queue.len() >= GUEST_AUDIO_QUEUE)
        })
    {
        return false;
    }
    let clock = graph::clock_sample(env);
    if let Some(g) = state(env).graphs.get_mut(&graph) {
        g.sync_origin(clock);
    }
    let position = graph::stream_position(env, graph).max(0) as u64 / 10;
    let preroll = paused && !session(env, id).prerolled;
    let update = state(env)
        .filters
        .get_mut(&splitter)
        .and_then(|f| f.source.as_mut()?.decoder.as_mut())
        .map(|decoder| {
            if preroll {
                decoder.poll_preroll(position)
            } else {
                decoder.poll_frame(position)
            }
        });
    let result = match update {
        Some(Ok(None)) => {
            session(env, id).waiting_worker = true;
            None
        }
        None => None,
        Some(Ok(Some(update))) => {
            let next_deadline = next_frame_deadline(
                env.sys.clock.now_us(),
                position,
                update.next_video_us,
                paused,
                false,
                !session(env, id).pending_audio.is_empty(),
            );
            let s = session(env, id);
            s.waiting_worker = false;
            s.next_video_deadline = update.next_video_us.map(|_| next_deadline);
            Some(Ok(update))
        }
        Some(Err(error)) => {
            session(env, id).waiting_worker = false;
            Some(Err(error))
        }
    };
    let mut delivered = false;
    if let Some(mut result) = result {
        let mut host_audio = 0u64;
        let mut guest_audio = Vec::new();
        {
            let s = session(env, id);
            match &mut result {
                Ok(update) => {
                    s.decoded_end = update.ended;
                    if update.ended {
                        s.next_video_deadline = None;
                    }
                    if s.audio.is_some() {
                        host_audio = update.audio.len() as u64;
                        s.queue_audio(std::mem::take(&mut update.audio), update.audio_eof);
                    } else if s.audio_feed.is_some() && !update.audio.is_empty() {
                        // Feed the guest audio thread directly so a video
                        // Receive cannot starve a guest audio renderer.
                        guest_audio = std::mem::take(&mut update.audio);
                    }
                    if paused
                        && !s.prerolled
                        && s.video.is_none()
                        && (host_audio != 0 || !guest_audio.is_empty())
                    {
                        s.prerolled = true;
                    }
                }
                Err(_) => {
                    s.decoded_end = true;
                    s.next_video_deadline = None;
                }
            }
        }
        if host_audio != 0 {
            env.ext.get_or_default::<Playback>().audio_frames += host_audio;
        }
        if !guest_audio.is_empty() {
            env.ext.get_or_default::<Playback>().audio_frames += guest_audio.len() as u64;
            feed_update(env, id, |feed| feed.queue.extend(guest_audio));
            delivered = true;
        }
        let s = session(env, id);
        if match &result {
            Ok(update) => {
                update.video.is_some()
                    || update.ended
                    || (s.audio_guest.is_some() && !update.audio.is_empty())
            }
            Err(_) => true,
        } {
            s.updates.push_back(result);
            let wake = s.wake;
            env.sys.set_event(wake);
            delivered = true;
        }
    }
    if !paused {
        push_audio(env, id);
    }
    delivered
}

/// Service native renderers without scheduling a guest streaming thread.
pub(super) fn pump_host<B: adv_cpu::backend::Backend>(
    machine: &mut adv_machine::Machine<B>,
) -> Result<Option<u64>, String> {
    if machine.ext.try_get::<Host>().is_none() {
        return Ok(None);
    }
    machine.visit_context(None, |env| {
        let now = env.sys.clock.now_us();
        let guest: Vec<u32> = env
            .ext
            .try_get::<State>()
            .into_iter()
            .flat_map(|s| s.sessions.iter())
            .filter_map(|(&id, s)| (!s.host).then_some(id))
            .collect();
        let mut delivered = false;
        for id in guest {
            delivered |= produce(env, id);
        }
        let ids: Vec<u32> = env
            .ext
            .try_get::<State>()
            .into_iter()
            .flat_map(|s| {
                s.sessions.iter().filter_map(|(&id, sess)| {
                    let ready = sess.waiting_worker
                        && s.filters
                            .get(&sess.splitter)
                            .and_then(|f| f.source.as_ref()?.decoder.as_ref())
                            .is_some_and(adv_device::media::Decoder::has_reply);
                    (sess.host && (sess.deadline.is_some_and(|d| d <= now) || ready)).then_some(id)
                })
            })
            .collect();
        for id in ids {
            match pump(env, id) {
                Outcome::Block { .. } | Outcome::Return(_) => {}
                Outcome::Fail(error) => return Err(error),
                _ => return Err("native video service requested guest execution".into()),
            }
        }
        if delivered {
            return Ok(Some(now));
        }
        let has_wake = env.sys.poll_wake.is_some();
        Ok(env
            .ext
            .try_get::<State>()
            .into_iter()
            .flat_map(|s| {
                s.sessions.values().filter_map(|sess| {
                    let reply_ready = sess.waiting_worker
                        && s.filters
                            .get(&sess.splitter)
                            .and_then(|f| f.source.as_ref()?.decoder.as_ref())
                            .is_some_and(adv_device::media::Decoder::has_reply);
                    if reply_ready {
                        return Some(now);
                    }
                    if sess.host {
                        sess.deadline
                    } else if sess.stopping || sess.ended || sess.decoded_end {
                        None
                    } else if sess.waiting_worker {
                        (!has_wake).then_some(now + 1000)
                    } else {
                        sess.next_video_deadline
                            .filter(|&d| d > now)
                            .or(Some(now + POLL_US))
                    }
                })
            })
            .min())
    })?
}

#[cfg(test)]
mod tests {
    use adv_cpu::JitCpu;
    use adv_cpu::backend::GuestExt;
    use adv_machine::Machine;

    use super::*;
    use crate::dshow::tests::{activate, env, machine, method, query};

    const OUTPUT: u32 = 0x500000;

    // spec: MEDIA-STREAM-1
    #[test]
    fn uyvy_padding_is_limited_range_black() {
        let mut out = vec![255; 16];
        convert_bgra_into(
            2,
            1,
            &[255; 8],
            &MediaType::video_uyvy(4, 2, 333333),
            &mut out,
        );
        assert_eq!(&out[4..], &[128, 16, 128, 16].repeat(3));
    }
    #[test]
    // spec: MEDIA-VIDEO-7
    fn bgra_to_uyvy_uses_limited_bt601() {
        let mt = MediaType::video_uyvy(4, 1, 333_333);
        let pixels = [
            0, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        // Black/white share neutral chroma; red/red shares chroma 90/240.
        assert_eq!(
            convert_bgra(4, 1, &pixels, &mt),
            [128, 16, 128, 235, 90, 82, 240, 82]
        );
    }

    #[test]
    fn uyvy_fallback_rejects_an_odd_negotiated_width() {
        let mt = MediaType::video_uyvy(3, 1, 333_333);
        let mut out = vec![42; 8];
        convert_bgra_into(3, 1, &[0; 12], &mt, &mut out);
        assert!(out.is_empty());
    }

    fn failure_session() -> (Machine<JitCpu>, u32, u32, Handle) {
        let mut m = machine();
        let graph = activate(&mut m, CLSID_FILTERGRAPH, IID_IGRAPHBUILDER);
        let events = query(&mut m, graph, IID_IMEDIAEVENTEX);
        let wake = m.sys.objects.insert(Object::Event {
            manual_reset: false,
            signaled: false,
        });
        m.ext.get_mut::<State>().sessions.insert(
            1,
            Session {
                graph,
                splitter: 0,
                // Error handling must not call this renderer's EndOfStream.
                video: Some(VideoTarget::Guest(0xdead_beef)),
                audio: None,
                audio_guest: None,
                audio_feed: None,
                wake,
                generation: 1,
                seen_generation: 1,
                stopping: false,
                prerolled: false,
                video_rendered: false,
                ending: false,
                ended: false,
                discontinuity: true,
                segment: 0,
                pending_audio: VecDeque::new(),
                audio_state: AudioState::Decoding,
                audio_paused: false,
                host: false,
                deadline: Some(0),
                waiting_worker: false,
                next_video_deadline: None,
                audio_end: 0,
                updates: VecDeque::new(),
                decoded_end: false,
                compressed: None,
                free_us: None,
                video_scratch: Vec::new(),
                receiving: None,
                video_device: None,
            },
        );
        (m, graph, events, wake)
    }

    // spec: MEDIA-GRAPH-18
    #[test]
    fn stop_returns_only_after_the_stream_thread_leaves() {
        let (mut m, graph, _, _) = failure_session();
        let control = query(&mut m, graph, IID_IMEDIACONTROL);
        let idle = m.ext.get::<State>().graphs[&graph].idle;
        m.sys.reset_event(idle);
        m.ext
            .get_mut::<State>()
            .graphs
            .get_mut(&graph)
            .unwrap()
            .state = graph::PAUSED;
        let stop = crate::dshow::tests::start_method(&mut m, "IMediaControl::Stop", &[control]);
        let Outcome::Block {
            wait: Wait::Object { handle, .. },
            then,
            ..
        } = stop
        else {
            panic!("Stop must wait for the stream thread");
        };
        assert_eq!(handle, idle);
        assert!(matches!(pump(&mut env(&mut m), 1), Outcome::Return(0)));
        assert!(matches!(
            m.sys.objects.get(idle),
            Some(Object::Event { signaled: true, .. })
        ));
        let resumed = then(
            &mut env(&mut m),
            adv_machine::Resume::Woke(adv_machine::WakeReason::Signaled),
        );
        assert!(matches!(resumed, Outcome::Return(S_OK)));
    }

    // spec: MEDIA-STREAM-1
    #[test]
    fn guest_audio_receives_pcm_blocks_with_segment_times() {
        #[derive(Default)]
        struct Received(Vec<(Vec<i16>, (i64, i64), bool)>);
        #[derive(Default)]
        struct Ended(u32);
        let (mut m, graph, _, _) = failure_session();
        m.ext.insert(Received::default());
        m.sys.thunks.resolver_mut::<Registry>().unwrap().add(
            "authored-audio.dll",
            "Receive",
            Conv::Stdcall { argc: 2 },
            |env| {
                let pointer = env.arg(1);
                let sample = &state(env).samples[&pointer];
                let (buffer, actual, time, discontinuity) = (
                    sample.buffer,
                    sample.actual,
                    sample.time.unwrap(),
                    sample.discontinuity,
                );
                let mut bytes = vec![0; actual as usize];
                env.cpu.read(buffer, &mut bytes).unwrap();
                let pcm = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                env.ext
                    .get_mut::<Received>()
                    .0
                    .push((pcm, time, discontinuity));
                Outcome::Return(S_OK)
            },
        );
        let receive = m.resolve_import("authored-audio.dll", "Receive").unwrap();
        m.cpu.write_u32(OUTPUT + 0x100, OUTPUT + 0x200).unwrap();
        m.cpu.write_u32(OUTPUT + 0x200 + 6 * 4, receive).unwrap();
        let decoder = activate(&mut m, CLSID_MPEG_AUDIO_CODEC, IID_IBASEFILTER);
        let out = *m.ext.get::<State>().filters[&decoder].pins.last().unwrap();
        let allocator = sample::create_allocator(&mut env(&mut m), 1, 44100 * 4).unwrap();
        let all = m.ext.get_mut::<State>();
        let pin = all.pins.get_mut(&out).unwrap();
        pin.mem = OUTPUT + 0x100;
        pin.allocator = allocator;
        let s = all.sessions.get_mut(&1).unwrap();
        s.video = None;
        s.audio_guest = Some(out);
        // A pausing graph still feeds its audio renderer: the renderer needs a
        // sample to finish pausing, so withholding audio would stall Run.
        all.graphs.get_mut(&graph).unwrap().state = graph::PAUSED;
        assert_eq!(all.graphs[&graph].volume, 0);
        // EndOfStream on the renderer's input ends the test's thread.
        m.sys.thunks.resolver_mut::<Registry>().unwrap().add(
            "authored-audio.dll",
            "EndOfStream",
            Conv::Stdcall { argc: 1 },
            |env| {
                assert_eq!(env.ext.get::<Received>().0.len(), 2);
                env.ext.get_mut::<Ended>().0 += 1;
                state(env).audio_feeds.get_mut(&7).unwrap().stopping = true;
                Outcome::Return(S_OK)
            },
        );
        m.ext.insert(Ended::default());
        let end = m
            .resolve_import("authored-audio.dll", "EndOfStream")
            .unwrap();
        m.cpu.write_u32(OUTPUT + 0x300, OUTPUT + 0x400).unwrap();
        m.cpu.write_u32(OUTPUT + 0x400 + 14 * 4, end).unwrap();
        m.ext.get_mut::<State>().pins.get_mut(&out).unwrap().peer = OUTPUT + 0x300;
        let wake = m.sys.objects.insert(Object::Event {
            manual_reset: false,
            signaled: false,
        });
        m.ext.get_mut::<State>().audio_feeds.insert(
            7,
            AudioFeed {
                graph,
                pin: out,
                wake,
                queue: [1000, 2000]
                    .map(|pts_us| AudioFrame {
                        pts_us,
                        sample_rate: 1000,
                        channels: 2,
                        samples: vec![0.25, -0.5],
                    })
                    .into(),
                segment: 10_000,
                discontinuity: true,
                end: true,
                stopping: false,
            },
        );
        let outcome = feed(&mut env(&mut m), 7);
        assert_eq!(
            super::super::graph::source::tests::finish(&mut m, outcome),
            0
        );
        assert_eq!(
            m.ext.get::<Received>().0,
            vec![
                (vec![8192, -16384], (0, 10_000), true),
                (vec![8192, -16384], (10_000, 20_000), false),
            ]
        );
        assert_eq!(m.ext.get::<Ended>().0, 1);
        assert!(m.ext.get::<State>().audio_feeds.is_empty());
    }

    // spec: MEDIA-STREAM-1, DEV-AUDIO-5, MEDIA-STREAM-11
    #[test]
    fn decoded_audio_keeps_its_timeline_after_producer_work() {
        let (mut m, graph, _, _) = failure_session();
        crate::dsound::register(m.sys.thunks.resolver_mut::<adv_abi::Registry>().unwrap());
        crate::dsound::install(&mut m).unwrap();
        let control = query(&mut m, graph, IID_IMEDIACONTROL);
        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), S_OK);
        let audio = m.ext.get::<Sound>().audio.clone();
        audio.sync_clock(m.sys.clock.now_us());
        let mut reader = audio.stream().device_reader(1000, 1).unwrap();
        let s = m.ext.get_mut::<State>().sessions.get_mut(&1).unwrap();
        s.audio = Some(1);
        s.video = None;
        for (pts, value) in [(0, 0.25), (24_000, 0.5)] {
            let position = graph::stream_position(&env(&mut m), graph);
            // frame_at can spend time decoding before process_update receives PCM.
            m.sys.clock.advance_to(m.sys.clock.now_us() + 10_000);
            let update = adv_device::media::Update {
                video: None,
                audio: vec![AudioFrame {
                    pts_us: pts,
                    sample_rate: 1000,
                    channels: 1,
                    samples: vec![value; 24],
                }],
                audio_eof: pts == 24_000,
                ended: false,
                next_video_us: None,
            };
            let _ = process_update(&mut env(&mut m), 1, Some(Ok(update)), position, false);
        }
        // Read past the audio tail while the graph is still running.
        let mut out = [0.0; 64];
        reader.read(&mut out, 0);
        assert_eq!(&out[..24], &[0.25; 24]);
        assert_eq!(&out[24..48], &[0.5; 24]);
        assert_eq!(&out[48..], &[0.0; 16]);
        assert_eq!(audio.stream().metrics().missing_output_frames, 0);
        assert!(!m.ext.get::<State>().sessions[&1].ended);
        assert_eq!(audio.stream().metrics().ends, 1);
    }

    fn assert_error_only(m: &mut Machine<JitCpu>, events: u32, wake: Handle, hresult: u32) {
        assert!(!m.ext.get::<State>().sessions.contains_key(&1));
        assert!(m.sys.objects.get(wake).is_none());
        let diagnostics = m.ext.get::<adv_abi::ApiDiagnostics>();
        assert_eq!(diagnostics.stub_calls, 0);
        assert!(
            diagnostics
                .warnings
                .keys()
                .any(|(api, _)| api == "DirectShowStream")
        );
        assert_eq!(
            method(
                m,
                "IMediaEventEx::GetEvent",
                &[events, OUTPUT, OUTPUT + 4, OUTPUT + 8, 0]
            ),
            S_OK
        );
        assert_eq!(m.cpu.read_u32(OUTPUT).unwrap(), EC_ERRORABORT);
        assert_eq!(m.cpu.read_u32(OUTPUT + 4).unwrap(), hresult);
        assert_eq!(m.cpu.read_u32(OUTPUT + 8).unwrap(), 0);
        assert_eq!(
            method(
                m,
                "IMediaEventEx::GetEvent",
                &[events, OUTPUT, OUTPUT + 4, OUTPUT + 8, 0]
            ),
            0x8000_4004
        );
    }

    // spec: MEDIA-FAIL-2
    #[test]
    fn decode_failure_reports_error_without_successful_eos() {
        let (mut m, _, events, wake) = failure_session();
        let error = adv_device::media::Error::Decode("authored decoder failure".into());
        assert!(matches!(
            process_update(&mut env(&mut m), 1, Some(Err(error)), 0, false),
            Outcome::Return(0)
        ));
        assert_error_only(&mut m, events, wake, E_FAIL);
    }

    // spec: MEDIA-FAIL-1, MEDIA-FAIL-2
    #[test]
    fn missing_decoder_reports_error_without_successful_eos() {
        let (mut m, _, events, wake) = failure_session();
        assert!(matches!(
            process_update(&mut env(&mut m), 1, None, 0, false),
            Outcome::Return(0)
        ));
        assert_error_only(&mut m, events, wake, VFW_E_UNSUPPORTED_STREAM);
    }

    fn audio_session() -> (
        Machine<JitCpu>,
        u32,
        adv_device::AudioControl,
        adv_device::DeviceReader,
    ) {
        let (mut m, graph, _, _) = failure_session();
        crate::dsound::register(m.sys.thunks.resolver_mut::<adv_abi::Registry>().unwrap());
        crate::dsound::install(&mut m).unwrap();
        m.ext.get_mut::<Sound>().enabled = true;
        let splitter = activate(&mut m, CLSID_MPEG1_SPLITTER, IID_IBASEFILTER);
        let renderer = activate(&mut m, CLSID_DSOUND_RENDER, IID_IBASEFILTER);
        let out = filter::new_pin(
            &mut env(&mut m),
            splitter,
            filter::OUTPUT,
            "Audio",
            MEDIATYPE_AUDIO,
            None,
        )
        .unwrap();
        let input = m.ext.get::<State>().filters[&renderer].pins[0];
        let state = m.ext.get_mut::<State>();
        state.pins.get_mut(&out).unwrap().peer = input;
        state.pins.get_mut(&input).unwrap().peer = out;
        let g = state.graphs.get_mut(&graph).unwrap();
        g.state = graph::RUNNING;
        g.expected = 1;
        let s = state.sessions.get_mut(&1).unwrap();
        s.splitter = splitter;
        s.video = None;
        s.audio = Some(1);
        let audio = m.ext.get::<Sound>().audio.clone();
        assert!(
            audio
                .push_pcm(PcmBlock {
                    stream_id: 1,
                    guest_pts_us: 0,
                    sample_rate: 1000,
                    channels: 1,
                    samples: vec![0.5; 1000]
                })
                .is_ok()
        );
        let reader = audio.stream().device_reader(1000, 2).unwrap();
        // A command that changes nothing only takes a command slot.
        for _ in 0..6144 {
            audio.send_nothing(1);
        }
        (m, graph, audio, reader)
    }

    /// Fill stream 1's data queue with one-frame blocks until it refuses
    /// more. The test holds the device reader, so the mixer takes nothing
    /// until `recover`.
    fn saturate_stream(audio: &adv_device::AudioControl) {
        let mut pts = 1_000_000;
        while audio
            .push_pcm(PcmBlock {
                stream_id: 1,
                guest_pts_us: pts,
                sample_rate: 1000,
                channels: 1,
                samples: vec![0.5],
            })
            .is_ok()
        {
            pts += 1000;
        }
    }

    /// Play out everything queued, two seconds at the test's 1000 Hz.
    fn play_out(audio: &adv_device::AudioControl, reader: &mut adv_device::DeviceReader) {
        for _ in 0..4 {
            reader.read(&mut [0.0; 1000], 0);
            audio.maintain();
        }
    }

    fn recover(audio: &adv_device::AudioControl, reader: &mut adv_device::DeviceReader) {
        for _ in 0..4 {
            reader.read(&mut [0.0; 2], 0);
            audio.maintain();
        }
    }

    #[test]
    fn finish_past_a_full_command_queue_ends_the_session_at_once() {
        let (mut m, _, audio, mut reader) = audio_session();
        let wake = m.ext.get::<State>().sessions[&1].wake;
        assert!(matches!(finish(&mut env(&mut m), 1), Outcome::Return(0)));
        recover(&audio, &mut reader);
        assert!(!m.ext.get::<State>().sessions.contains_key(&1));
        assert!(m.sys.objects.get(wake).is_none());
        assert_eq!(audio.stream().metrics().removals, 1);
    }

    // spec: MEDIA-STREAM-3
    #[test]
    fn graph_pause_holds_queued_pcm_and_resume_plays_it() {
        let (mut m, _, audio, mut reader) = audio_session();
        // A full stream queue takes the pause behind its PCM.
        saturate_stream(&audio);
        sync_audio_pause(&mut env(&mut m), 1, true);
        assert!(m.ext.get::<State>().sessions[&1].audio_paused);
        recover(&audio, &mut reader);
        let mut out = [1.0; 8];
        reader.read(&mut out, 0);
        audio.maintain();
        assert_eq!(out, [0.0; 8]);
        sync_audio_pause(&mut env(&mut m), 1, false);
        assert!(!m.ext.get::<State>().sessions[&1].audio_paused);
        reader.read(&mut out, 0);
        assert!(out.iter().any(|sample| *sample != 0.0), "{out:?}");
    }

    #[test]
    fn seek_past_a_full_command_queue_flushes_the_stream_at_once() {
        let (mut m, _, audio, mut reader) = audio_session();
        let s = m.ext.get_mut::<State>().sessions.get_mut(&1).unwrap();
        s.generation = 2;
        s.ended = true;
        s.prerolled = true;
        s.discontinuity = false;
        s.pending_audio.push_back(AudioFrame {
            pts_us: 0,
            sample_rate: 1000,
            channels: 1,
            samples: vec![0.25],
        });
        let _ = begin_segment(&mut env(&mut m), 1);
        recover(&audio, &mut reader);
        assert_eq!(audio.stream().metrics().flushes, 1);
    }

    // spec: MEDIA-FAIL-3, MEDIA-STREAM-11
    #[test]
    fn end_past_a_full_command_queue_is_handed_at_once() {
        let (mut m, graph, audio, mut reader) = audio_session();
        let s = m.ext.get_mut::<State>().sessions.get_mut(&1).unwrap();
        s.queue_audio(Vec::new(), true);
        push_audio(&mut env(&mut m), 1);
        assert_eq!(m.ext.get::<State>().graphs[&graph].completed, 0);
        let _ = end_of_stream(&mut env(&mut m), 1);
        assert!(m.ext.get::<State>().sessions[&1].ended);
        assert_eq!(m.ext.get::<State>().graphs[&graph].completed, 1);
        recover(&audio, &mut reader);
        assert_eq!(audio.stream().metrics().ends, 1);
    }

    // spec: MEDIA-FAIL-3
    #[test]
    fn end_retries_pending_pcm_before_sending_end() {
        let (mut m, graph, audio, mut reader) = audio_session();
        m.ext
            .get_mut::<State>()
            .sessions
            .get_mut(&1)
            .unwrap()
            .pending_audio
            .push_back(AudioFrame {
                pts_us: 1_000_000,
                sample_rate: 1000,
                channels: 1,
                samples: vec![0.25],
            });
        saturate_stream(&audio);
        let outcome = end_of_stream(&mut env(&mut m), 1);
        let s = &m.ext.get::<State>().sessions[&1];
        assert!(!s.ended);
        assert_eq!(s.pending_audio.len(), 1);
        assert_eq!(m.ext.get::<State>().graphs[&graph].completed, 0);
        let Outcome::Block { then, .. } = outcome else {
            panic!("PCM must retry")
        };
        play_out(&audio, &mut reader);
        let _ = then(
            &mut env(&mut m),
            adv_machine::Resume::Woke(adv_machine::WakeReason::Timeout),
        );
        reader.read(&mut [], 0);
        let s = &m.ext.get::<State>().sessions[&1];
        assert!(s.ended && s.pending_audio.is_empty());
        // The first block, those filling the data queue, then the pending one.
        assert_eq!(audio.stream().metrics().queued_blocks, 129);
        assert_eq!(audio.stream().metrics().ends, 1);
    }

    // spec: MEDIA-STREAM-1, MEDIA-STREAM-4
    #[test]
    fn produce_forwards_guest_audio_directly_to_feed_without_waiting_for_video() {
        if !adv_device::media::Decoder::available() {
            return;
        }
        let movie = include_bytes!("graph/render/fixtures/guest_movie.mpg").to_vec();
        let decoder = adv_device::media::Decoder::open_memory(movie).unwrap();
        let (mut m, graph, _, _) = failure_session();
        let control = query(&mut m, graph, IID_IMEDIACONTROL);
        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), S_OK);
        // Advance past any initial video PTS so both video and audio are due together.
        m.sys.clock.advance_to(m.sys.clock.now_us() + 200_000);
        let splitter = activate(&mut m, CLSID_MPEG1_SPLITTER, IID_IBASEFILTER);
        let feed_wake = m.sys.objects.insert(Object::Event {
            manual_reset: false,
            signaled: false,
        });
        let all = m.ext.get_mut::<State>();
        let info = decoder.info().clone();
        all.filters.get_mut(&splitter).unwrap().source = Some(filter::Source {
            file_handle: None,
            duration_us: info.duration_us,
            info: Some(info),
            decoder: Some(decoder),
        });
        all.audio_feeds.insert(
            7,
            AudioFeed {
                graph,
                pin: 0,
                wake: feed_wake,
                queue: VecDeque::new(),
                segment: 0,
                discontinuity: true,
                end: false,
                stopping: false,
            },
        );
        let s = all.sessions.get_mut(&1).unwrap();
        s.splitter = splitter;
        s.audio_guest = Some(0xbeef);
        s.audio_feed = Some(7);

        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            produce(&mut env(&mut m), 1);
            let all = m.ext.get::<State>();
            if !all.audio_feeds[&7].queue.is_empty() && !all.sessions[&1].updates.is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "decoder did not produce initial video and guest audio"
            );
            std::thread::yield_now();
        }
        let all = m.ext.get::<State>();
        assert!(
            !all.audio_feeds[&7].queue.is_empty(),
            "guest audio must enter audio_feed directly from produce()"
        );
        assert!(matches!(
            m.sys.objects.get(feed_wake),
            Some(Object::Event { signaled: true, .. })
        ));
        let queued = all.sessions[&1].updates.front().unwrap().as_ref().unwrap();
        assert!(queued.video.is_some());
        assert!(
            queued.audio.is_empty(),
            "audio must not stay trapped behind video in session.updates"
        );
        assert!(m.ext.get::<Playback>().audio_frames > 0);
    }

    // spec: MEDIA-STREAM-1
    #[test]
    fn running_graph_position_follows_live_audio_clock_across_guest_clock_stalls() {
        let audio = adv_device::AudioControl::new(true);
        let clock = audio.playback_clock();
        let (mut m, graph, _, _) = failure_session();
        crate::dsound::install_with_audio(&mut m, audio.clone()).unwrap();
        let control = query(&mut m, graph, IID_IMEDIACONTROL);

        // Run before the audio device activates: the device position follows
        // guest time until a device runs.
        assert_eq!(method(&mut m, "IMediaControl::Run", &[control]), S_OK);
        let guest_t0 = m.sys.clock.now_us();
        m.sys.clock.advance_to(guest_t0 + 100_000);
        assert_eq!(graph::stream_position(&env(&mut m), graph), 1_000_000);

        // The device starts where the position is.
        assert!(clock.start_device(guest_t0 + 100_000));
        clock.set_live_limit(guest_t0 + 100_000);
        clock.publish_device(guest_t0 + 100_000, 0);
        assert_eq!(graph::stream_position(&env(&mut m), graph), 1_000_000);

        // Simulate 1.5 s of real audio playback while clamped guest time only advances 0.4 s.
        m.sys.clock.advance_to(guest_t0 + 500_000);
        clock.set_live_limit(guest_t0 + 1_600_000);
        clock.publish_device(guest_t0 + 1_600_000, 0);
        assert_eq!(graph::stream_position(&env(&mut m), graph), 16_000_000);
    }

    // spec: MEDIA-STREAM-4, WINE-MEDIA-2
    #[test]
    fn next_frame_deadline_uses_exact_video_pts_delta_without_10ms_quantization() {
        // 29.97 fps: 33_367 us between frames; at media_us = 10_000, next PTS = 33_367.
        assert_eq!(
            next_frame_deadline(1_000_000, 10_000, Some(33_367), false, false, false),
            1_023_367
        );
        // 60 fps: 16_667 us frame period; avoids 10 ms POLL_US judder.
        assert_eq!(
            next_frame_deadline(2_000_000, 0, Some(16_667), false, false, false),
            2_016_667
        );
        // Large gap is capped at MAX_VIDEO_WAIT_US (50 ms) so audio lead stays responsive.
        assert_eq!(
            next_frame_deadline(3_000_000, 0, Some(500_000), false, false, false),
            3_050_000
        );
        // Free-running unclocked video wakes immediately.
        assert_eq!(
            next_frame_deadline(4_000_000, 0, Some(33_367), false, true, false),
            4_000_000
        );
        // Pending host audio or paused state falls back to POLL_US.
        assert_eq!(
            next_frame_deadline(5_000_000, 0, Some(33_367), false, false, true),
            5_000_000 + POLL_US
        );
    }

    // spec: MEDIA-STREAM-4, WINE-MEDIA-2
    #[test]
    fn pump_host_never_returns_past_deadline_for_guest_session() {
        let (mut m, graph, _, _) = failure_session();
        m.ext.insert(Host {
            allocator: crate::interop::GuestAllocator {
                allocate: |_, _| unreachable!(),
                free: |_, _| unreachable!(),
            },
            open: |_, _, _| unreachable!(),
            demux: |_, _, _| unreachable!(),
            read: |_, _, _| unreachable!(),
            close: |_, _| unreachable!(),
            thread: |_, _| unreachable!(),
            event: |_| unreachable!(),
            signal: |_, _, _| unreachable!(),
            post: |_, _| unreachable!(),
            media_types: |_, _| unreachable!(),
            sample: |_, _, _, _| unreachable!(),
            export: |_, _, _| None,
        });
        let now = m.sys.clock.now_us();
        let past = now.saturating_sub(50_000);

        // Guest-rendered session with a stale past deadline and queued updates
        // must not busy-spin at a past timestamp.
        {
            let st = m.ext.get_mut::<State>();
            st.graphs.get_mut(&graph).unwrap().state = graph::RUNNING;
            let sess = st.sessions.get_mut(&1).unwrap();
            sess.host = false;
            sess.next_video_deadline = Some(past);
            sess.updates.push_back(Ok(adv_device::media::Update {
                video: None,
                audio: Vec::new(),
                audio_eof: false,
                ended: false,
                next_video_us: None,
            }));
        }
        assert_eq!(pump_host(&mut m).unwrap(), Some(now + POLL_US));

        // Paused + prerolled clears the stale deadline and avoids spinning.
        {
            let st = m.ext.get_mut::<State>();
            st.graphs.get_mut(&graph).unwrap().state = graph::PAUSED;
            let sess = st.sessions.get_mut(&1).unwrap();
            sess.updates.clear();
            sess.prerolled = true;
            sess.next_video_deadline = Some(past);
        }
        assert_eq!(pump_host(&mut m).unwrap(), Some(now + POLL_US));
        assert_eq!(m.ext.get::<State>().sessions[&1].next_video_deadline, None);

        // Finished (`decoded_end`) clears the deadline and returns None.
        {
            let st = m.ext.get_mut::<State>();
            let sess = st.sessions.get_mut(&1).unwrap();
            sess.decoded_end = true;
            sess.next_video_deadline = Some(past);
        }
        assert_eq!(pump_host(&mut m).unwrap(), None);
        assert_eq!(m.ext.get::<State>().sessions[&1].next_video_deadline, None);
    }
}
