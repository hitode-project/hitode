//! Translation of the selected Unicode reading. A game owns at most one
//! live request. The game thread never waits for HTTP or the webview.
mod api;
mod claude;
mod gemini;
mod openai;
pub(crate) mod profiles;

use profiles::{Config, Profiles};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri::{Emitter, Manager, State, WebviewWindow, async_runtime};
use tokio::time::Instant;

// Only these error codes cross IPC. Service bodies and HTTP errors can
// contain the input, credentials or private endpoint details.
type Error = &'static str;

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Protocol {
    #[default]
    OpenAI,
    Gemini,
    Claude,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Usage {
    requests: u64,
    tokens: u64,
    reported: u64,
}

#[derive(Default)]
struct Backoff {
    until: Option<Instant>,
    since: Option<Instant>,
    strikes: u32,
}

impl Backoff {
    /// Whether a request left after the latest limit. Requests already under
    /// way say nothing new about it.
    fn follows(&self, sent: Instant) -> bool {
        self.since.is_none_or(|at| sent > at)
    }

    fn limited(&mut self, sent: Instant, retry_after: u64) -> u64 {
        let now = Instant::now();
        if self.follows(sent) {
            self.since = Some(now);
            self.strikes = (self.strikes + 1).min(5);
        }
        let seconds = (5 << (self.strikes - 1)).max(retry_after.min(86400));
        self.until = self.until.max(Some(now + Duration::from_secs(seconds)));
        seconds
    }

    fn succeeded(&mut self, sent: Instant) {
        if self.follows(sent) {
            *self = Self::default();
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Update<'a> {
    request: &'a str,
    text: &'a str,
    done: bool,
    error: Option<Error>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
    retry_after: u64,
    omitted_effort: bool,
    #[serde(skip)]
    omitted_usage: bool,
}

/// The updates of one request. Each request ends with exactly one final
/// update: dropping an unfinished reply reports it as cancelled.
struct Reply<F: Fn(Update<'_>)> {
    request: String,
    usage: Arc<Mutex<Usage>>,
    send: F,
    done: bool,
}

impl<F: Fn(Update<'_>)> Reply<F> {
    fn new(request: String, usage: Arc<Mutex<Usage>>, send: F) -> Self {
        Self {
            request,
            usage,
            send,
            done: false,
        }
    }

    fn preview(&self, text: &str) {
        self.send(text, None, 0, None);
    }

    fn finish(
        mut self,
        result: Result<&str, Error>,
        retry_after: u64,
        learned: Option<&api::Call>,
    ) {
        self.done = true;
        self.send(result.unwrap_or(""), result.err(), retry_after, learned);
    }

    fn send(
        &self,
        text: &str,
        error: Option<Error>,
        retry_after: u64,
        learned: Option<&api::Call>,
    ) {
        (self.send)(Update {
            request: &self.request,
            text,
            done: self.done,
            error,
            usage: self.done.then(|| *self.usage.lock().unwrap()),
            retry_after,
            omitted_effort: learned.is_some_and(|call| call.omitted_effort),
            omitted_usage: learned.is_some_and(|call| call.omitted_usage),
        });
    }
}

impl<F: Fn(Update<'_>)> Drop for Reply<F> {
    fn drop(&mut self) {
        if !self.done {
            self.done = true;
            self.send("", Some("cancelled"), 0, None);
        }
    }
}

#[derive(Default, Deserialize, PartialEq)]
pub(crate) struct Instructions {
    // The webview resolves "auto" against the live app locale and loads
    // both tables for that same language before submitting a reading.
    target: String,
    terms: String,
    names: String,
}

/// What surrounds a history line or a selection. The overlay knows the order
/// of the dialogue, including lines that were never translated.
#[derive(Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Surroundings {
    // Translated lines, oldest first.
    turns: Vec<(String, String)>,
    // The whole line, if the text is only a part of it.
    line: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Normal,
    Retry,
    History(Surroundings),
}

type Turn = (Arc<str>, Arc<str>);

/// The dialogue one request may carry, in UTF-8 bytes.
const CONTEXT_BYTES: usize = 4096;

/// How many of the newest whole turns fit both limits.
fn newest<'a>(
    sizes: impl DoubleEndedIterator<Item = (&'a str, &'a str)>,
    turns: usize,
    limit: usize,
) -> usize {
    let mut bytes = 0;
    sizes
        .rev()
        .take(turns)
        .take_while(|(a, b)| {
            bytes += a.len() + b.len();
            bytes <= limit
        })
        .count()
}

/// Superseded requests that may finish at once behind a stalled service.
const FINISHING: usize = 4;

#[derive(Default)]
struct Cache {
    // Requests that may still commit, by their order in the dialogue.
    open: Vec<u64>,
    recent: VecDeque<(u64, Turn)>,
    // A suffix of completed network turns. Replaying a local hit doesn't
    // change the conversation the server has seen.
    context_len: usize,
}

impl Cache {
    fn context(&self) -> impl Iterator<Item = &Turn> {
        self.recent
            .range(self.recent.len() - self.context_len..)
            .map(|(_, turn)| turn)
    }

    /// Whether the request may commit. It never can again.
    fn close(&mut self, order: u64) -> bool {
        let open = self.open.len();
        self.open.retain(|&o| o != order);
        self.open.len() != open
    }

    fn previous(&self, mode: &Mode, text: &str, turns: usize) -> Vec<Turn> {
        if let Mode::History(Surroundings { turns: lines, .. }) = mode {
            let pairs = lines.iter().map(|(a, b)| (a.as_str(), b.as_str()));
            let count = newest(pairs, turns, CONTEXT_BYTES);
            return lines[lines.len() - count..]
                .iter()
                .map(|(a, b)| (a.as_str().into(), b.as_str().into()))
                .collect();
        }
        self.context()
            .filter(|(input, _)| *mode != Mode::Retry || input.as_ref() != text)
            .cloned()
            .collect()
    }

    fn remember(&mut self, order: u64, mode: Mode, input: String, output: Arc<str>, turns: usize) {
        if matches!(mode, Mode::History(_)) {
            return;
        }
        // Commit a replacement only on success. A failed retry leaves the
        // previous answer available to the conversation and local cache.
        if mode == Mode::Retry
            && let Some(index) = self
                .recent
                .iter()
                .rposition(|(_, (text, _))| text.as_ref() == input)
        {
            if index >= self.recent.len() - self.context_len {
                self.context_len -= 1;
            }
            self.recent.remove(index);
        }
        if self.recent.len() == 64 {
            self.recent.pop_front();
        }
        // A superseded line can finish after its successor. Keep the dialogue
        // in order, and leave out a line older than the rotated context.
        let at = self.recent.partition_point(|&(o, _)| o < order);
        let follows = at >= self.recent.len() - self.context_len;
        self.recent.insert(at, (order, (input.into(), output)));
        if turns == 0 {
            self.context_len = 0;
            return;
        }
        if !follows {
            return;
        }
        self.context_len += 1;
        // Rotate in blocks. Sliding by one turn would invalidate the
        // entire dialogue prefix on every subsequent request.
        let size = self
            .context()
            .map(|(a, b)| a.len() + b.len())
            .sum::<usize>();
        if self.context_len > turns || size > CONTEXT_BYTES {
            let pairs = self.recent.iter().map(|(_, (a, b))| (&**a, &**b));
            self.context_len = newest(pairs, turns.div_ceil(2), CONTEXT_BYTES / 2);
        }
    }
}

struct Job {
    order: u64,
    // Set once the request leaves for the service.
    sent: Arc<AtomicBool>,
    task: async_runtime::JoinHandle<()>,
}

#[derive(Default)]
struct Session {
    profiles: Arc<Profiles>,
    usage: Arc<Mutex<Usage>>,
    backoff: Arc<Mutex<Backoff>>,
    revision: u64,
    instructions: Arc<Instructions>,
    order: u64,
    // The current request, after superseded ones that are still finishing.
    jobs: VecDeque<Job>,
    // Only complete results for this game and this configuration.
    cache: Arc<Mutex<Cache>>,
}

impl Session {
    fn reset(&mut self) {
        self.cancel();
        self.revision += 1;
        self.backoff = Default::default();
        self.instructions = Default::default();
        self.cache = Default::default();
    }

    fn cancel(&mut self) {
        // Aborting cannot interrupt an executing poll. Revoke its right to
        // commit under the same lock that protects completed turns.
        self.cache.lock().unwrap().open.clear();
        for job in self.jobs.drain(..) {
            job.task.abort();
        }
    }

    /// Replace the current request and return the order of the next one. With
    /// `keep`, a request the service already has finishes for its line in the
    /// history, since it may be charged anyway.
    fn supersede(&mut self, keep: bool) -> u64 {
        let current = self.order;
        self.order += 1;
        let mut cache = self.cache.lock().unwrap();
        self.jobs.retain(|job| cache.open.contains(&job.order));
        let dropped = match self.jobs.back() {
            Some(job) if job.order == current && !(keep && job.sent.load(Ordering::Relaxed)) => {
                self.jobs.pop_back()
            }
            _ if self.jobs.len() > FINISHING => self.jobs.pop_front(),
            _ => None,
        };
        if let Some(job) = dropped {
            cache.close(job.order);
            job.task.abort();
        }
        self.order
    }

    fn set_instructions(&mut self, instructions: Instructions) {
        if instructions != *self.instructions {
            self.cancel();
            self.instructions = Arc::new(instructions);
            self.cache = Default::default();
        }
    }

    fn translate(
        &mut self,
        reply: Reply<impl Fn(Update<'_>) + Send + Sync + 'static>,
        text: String,
        settle: Duration,
        mode: Mode,
        keep: bool,
    ) {
        let order = self.supersede(keep);
        if text.trim().is_empty() || self.instructions.target.is_empty() {
            return;
        }
        let profiles = self.profiles.clone();
        let usage = self.usage.clone();
        let backoff = self.backoff.clone();
        let instructions = self.instructions.clone();
        let cache = self.cache.clone();
        cache.lock().unwrap().open.push(order);
        let sent = Arc::new(AtomicBool::new(false));
        let dispatched = sent.clone();
        let task = async_runtime::spawn(async move {
            if mode == Mode::Normal {
                let cached = {
                    let mut cache = cache.lock().unwrap();
                    let output = cache
                        .recent
                        .iter()
                        .rev()
                        .find(|(_, (input, _))| input.as_ref() == text)
                        .map(|(_, (_, output))| output.clone());
                    if output.is_some() {
                        cache.close(order);
                    }
                    output
                };
                if let Some(output) = cached {
                    reply.finish(Ok(&output), 0, None);
                    return;
                }
            }
            let until = backoff.lock().unwrap().until;
            let ready = Instant::now() + settle;
            tokio::time::sleep_until(until.map_or(ready, |limit| limit.max(ready))).await;
            dispatched.store(true, Ordering::Relaxed);
            let left = Instant::now();
            let config = &profiles.active;
            let context = cache
                .lock()
                .unwrap()
                .previous(&mode, &text, config.context_limit());
            let line = match &mode {
                Mode::History(around) => around.line.as_deref(),
                _ => None,
            };
            let mut call = api::Call {
                usage,
                ..Default::default()
            };
            match api::translate(
                config,
                &instructions,
                &context,
                line,
                &text,
                &mut call,
                |partial| {
                    // Only the current line shows a preview.
                    if cache.lock().unwrap().open.last() == Some(&order) {
                        reply.preview(partial);
                    }
                },
            )
            .await
            {
                Ok(output) => {
                    let output: Arc<str> = output.into();
                    {
                        let mut cache = cache.lock().unwrap();
                        if !cache.close(order) {
                            return;
                        }
                        cache.remember(order, mode, text, output.clone(), config.context_limit());
                    }
                    backoff.lock().unwrap().succeeded(left);
                    reply.finish(Ok(&output), 0, Some(&call));
                }
                Err(error) => {
                    cache.lock().unwrap().close(order);
                    let delay = if error == "rateLimit" {
                        backoff.lock().unwrap().limited(left, call.retry_after)
                    } else {
                        0
                    };
                    reply.finish(Err(error), delay, None);
                }
            }
        });
        self.jobs.push_back(Job { order, sent, task });
    }
}

pub(crate) struct Translations {
    path: PathBuf,
    session: Mutex<Session>,
}

impl Translations {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("translation").join("settings.json"),
            session: Mutex::new(Session::default()),
        }
    }

    pub fn stop(&self) {
        let mut session = self.session.lock().unwrap();
        session.reset();
        session.usage = Default::default();
    }
}

#[tauri::command]
pub(crate) fn clear_translation_context(state: State<'_, Translations>, revision: u64) {
    let mut session = state.session.lock().unwrap();
    if revision == session.revision {
        session.cancel();
        session.cache = Default::default();
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub(crate) fn game_translate(
    window: WebviewWindow,
    state: State<'_, Translations>,
    mode: Mode,
    keep: bool,
    request: String,
    text: String,
    settle_ms: u64,
    revision: u64,
    instructions: Option<Instructions>,
) {
    let mut session = state.session.lock().unwrap();
    let reply = Reply::new(request, session.usage.clone(), move |update| {
        if update.omitted_effort || update.omitted_usage {
            let app = window.app_handle().clone();
            async_runtime::spawn_blocking(move || {
                app.state::<Translations>().remember_options(
                    revision,
                    update.omitted_effort,
                    update.omitted_usage,
                );
            });
        }
        let _ = window.emit_to(window.label(), "game-translation", update);
    });
    // A queued IPC call must not put the previous game's text or glossary
    // into a fresh session or send it to a replacement endpoint.
    if revision != session.revision {
        return;
    }
    if let Some(instructions) = instructions {
        session.set_instructions(instructions);
    }
    // A local model costs nothing and often serves one request at a time.
    // Finishing an earlier line there would only delay the current one.
    let keep = keep && !api::is_local(&session.profiles.active);
    session.translate(reply, text, Duration::from_millis(settle_ms), mode, keep);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::mpsc,
    };

    // spec: HOST-OVL-11
    #[test]
    fn history_rotates_in_whole_turns_without_evicting_local_hits() {
        let mut cache = Cache::default();
        let mut order = 0..;
        let mut remember = |cache: &mut Cache, input: &str, output: &str, turns| {
            let order = order.next().unwrap();
            cache.remember(order, Mode::Normal, input.into(), output.into(), turns);
        };
        for i in 1..=9 {
            remember(&mut cache, &i.to_string(), "訳", 8);
        }
        assert_eq!(
            cache.context().map(|(s, _)| s.as_ref()).collect::<Vec<_>>(),
            ["6", "7", "8", "9"]
        );
        assert_eq!(cache.recent.len(), 9);
        remember(&mut cache, &"あ".repeat(1400), "訳", 8);
        assert_eq!(cache.context().count(), 0);
        remember(&mut cache, "朝", "morning", 1);
        remember(&mut cache, "夜", "night", 1);
        assert_eq!(cache.context().next().unwrap().0.as_ref(), "夜");
        remember(&mut cache, "雨", "rain", 0);
        assert_eq!(cache.context().count(), 0);
        assert_eq!(cache.recent.back().unwrap().1.1.as_ref(), "rain");
    }

    // spec: HOST-OVL-11
    #[test]
    fn a_line_finishing_late_keeps_its_place_in_the_dialogue() {
        let mut cache = Cache::default();
        let lines = |cache: &Cache| {
            cache
                .context()
                .map(|(input, _)| input.to_string())
                .collect::<Vec<_>>()
        };
        cache.remember(1, Mode::Normal, "朝".into(), "morning".into(), 4);
        cache.remember(3, Mode::Normal, "夜".into(), "night".into(), 4);
        cache.remember(2, Mode::Normal, "昼".into(), "noon".into(), 4);
        assert_eq!(lines(&cache), ["朝", "昼", "夜"]);
        for (order, input) in [(5, "雨"), (6, "雪")] {
            cache.remember(order, Mode::Normal, input.into(), "訳".into(), 4);
        }
        assert_eq!(lines(&cache), ["雨", "雪"]);
        // A rotated context never grows backwards.
        cache.remember(4, Mode::Normal, "風".into(), "wind".into(), 4);
        cache.remember(2, Mode::Normal, "空".into(), "sky".into(), 4);
        assert_eq!(lines(&cache), ["風", "雨", "雪"]);
    }

    // spec: HOST-OVL-11
    #[test]
    fn manual_translations_keep_the_live_dialogue_in_order() {
        let mut cache = Cache::default();
        cache.remember(1, Mode::Normal, "風".into(), "wind".into(), 4);
        cache.remember(2, Mode::Normal, "雨".into(), "shower".into(), 4);
        let previous = cache.previous(&Mode::Retry, "雨", 4);
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0].0.as_ref(), "風");
        cache.remember(3, Mode::Retry, "雨".into(), "rain".into(), 4);
        assert_eq!(cache.context_len, 2);
        assert_eq!(cache.recent.len(), 2);
        assert_eq!(cache.recent.back().unwrap().1.1.as_ref(), "rain");
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        let around = |turns| {
            Mode::History(Surroundings {
                turns,
                ..Default::default()
            })
        };
        let inputs = |mode: &Mode, turns| {
            cache
                .previous(mode, "風", turns)
                .iter()
                .map(|(input, _)| input.to_string())
                .collect::<Vec<_>>()
        };
        // An earlier line brings its own surroundings, never the live ones.
        assert!(inputs(&around(vec![]), 4).is_empty());
        let earlier = around(vec![pair("朝", "morning"), pair("昼", "noon")]);
        assert_eq!(inputs(&earlier, 4), ["朝", "昼"]);
        assert_eq!(inputs(&earlier, 1), ["昼"]);
        assert!(inputs(&earlier, 0).is_empty());
        let long = around(vec![pair(&"あ".repeat(1400), "a"), pair("昼", "noon")]);
        assert_eq!(inputs(&long, 4), ["昼"]);
        cache.remember(4, earlier, "風".into(), "breeze".into(), 4);
        assert_eq!(cache.context_len, 2);
        assert_eq!(cache.recent.len(), 2);
        assert_eq!(cache.recent.front().unwrap().1.1.as_ref(), "wind");
    }

    // spec: HOST-OVL-11
    #[test]
    fn rate_limits_defer_new_lines_and_respect_longer_server_delays() {
        let mut delay = Backoff::default();
        let early = Instant::now();
        // Two readings of the clock can be equal.
        let later = || Instant::now() + Duration::from_millis(1);
        assert_eq!(delay.limited(early, 0), 5);
        // Lines sent before the limit share it, whatever their outcome.
        assert_eq!(delay.limited(early, 0), 5);
        delay.succeeded(early);
        assert_eq!(delay.limited(later(), 0), 10);
        assert_eq!(delay.limited(later(), 60), 60);
        let until = delay.until.unwrap();
        assert!(until > Instant::now() + Duration::from_secs(55));
        assert_eq!(delay.limited(early, 0), 20);
        assert_eq!(delay.until, Some(until));
        delay.succeeded(later());
        assert!(delay.until.is_none());
    }

    // spec: HOST-OVL-11
    #[test]
    fn only_the_latest_preview_is_sent_and_only_completed_output_is_cached() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut session = Session {
            profiles: Arc::new(Profiles {
                active: Config {
                    base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                    model: "sample".into(),
                    api_key: Some("local".into()),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        session.set_instructions(Instructions {
            target: "en".into(),
            ..Default::default()
        });
        let (release, finish) = mpsc::channel();
        let timeout = Duration::from_secs(5);
        let server = std::thread::spawn(move || {
            let mut io = BufReader::new(listener.accept().unwrap().0);
            io.get_ref().set_read_timeout(Some(timeout)).unwrap();
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(io.read_line(&mut headers).unwrap(), 0);
            }
            let headers = headers.to_lowercase();
            assert!(headers.starts_with("post /v1/chat/completions "));
            assert!(headers.contains("authorization: bearer local\r\n"));
            let length = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap();
            let mut body = vec![0; length.parse().unwrap()];
            io.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["stream"], true);
            assert_eq!(body["model"], "sample");
            assert_eq!(body["messages"][1]["content"], "風が吹く。");
            let socket = io.get_mut();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\n").unwrap();
            finish.recv_timeout(timeout).unwrap();
            socket
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"B\"}}]}\n\n")
                .unwrap();
            // The last preview must flush even when the server goes quiet.
            finish.recv_timeout(timeout).unwrap();
            socket
                .write_all(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n")
                .unwrap();
        });
        let (tx, rx) = mpsc::channel();
        let send = move |update: Update<'_>| {
            // The end of a replaced request can arrive at any point.
            if update.error == Some("cancelled") {
                return;
            }
            tx.send((
                update.request.to_owned(),
                update.text.to_owned(),
                update.done,
                update.error,
            ))
            .unwrap();
        };
        let usage = session.usage.clone();
        let reply = |id: &str| Reply::new(id.into(), usage.clone(), send.clone());
        session.translate(reply("1"), "風が".into(), timeout, Mode::Normal, true);
        session.translate(
            reply("2"),
            "風が吹く。".into(),
            Duration::ZERO,
            Mode::Normal,
            true,
        );
        assert_eq!(
            rx.recv_timeout(timeout).unwrap(),
            ("2".into(), "A".into(), false, None)
        );
        release.send(()).unwrap();
        assert_eq!(
            rx.recv_timeout(timeout).unwrap(),
            ("2".into(), "AB".into(), false, None)
        );
        release.send(()).unwrap();
        assert_eq!(
            rx.recv_timeout(timeout).unwrap(),
            ("2".into(), "AB".into(), true, None)
        );
        server.join().unwrap();
        session.translate(reply("3"), "風が吹く。".into(), timeout, Mode::Normal, true);
        assert_eq!(
            rx.recv_timeout(timeout).unwrap(),
            ("3".into(), "AB".into(), true, None)
        );
        assert_eq!(session.cache.lock().unwrap().context_len, 1);
        session.set_instructions(Instructions {
            target: "ja".into(),
            ..Default::default()
        });
        assert!(session.cache.lock().unwrap().recent.is_empty());
        assert_eq!(session.cache.lock().unwrap().context_len, 0);
        session.reset();
        assert!(session.instructions.target.is_empty());
    }

    // spec: HOST-OVL-11
    #[test]
    fn a_dispatched_line_finishes_for_the_history_after_the_next_one() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut session = Session {
            profiles: Arc::new(Profiles {
                active: Config {
                    base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                    model: "sample".into(),
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        session.set_instructions(Instructions {
            target: "en".into(),
            ..Default::default()
        });
        let timeout = Duration::from_secs(5);
        let (tx, rx) = mpsc::channel();
        let translate = |session: &mut Session, text: &str, keep| {
            let tx = tx.clone();
            let reply = Reply::new(text.into(), session.usage.clone(), move |update| {
                let text = update.error.unwrap_or(update.text).to_owned();
                tx.send((update.request.to_owned(), text, update.done))
                    .unwrap();
            });
            session.translate(reply, text.into(), Duration::ZERO, Mode::Normal, keep);
        };
        let receive = || {
            let mut io = BufReader::new(listener.accept().unwrap().0);
            io.get_ref().set_read_timeout(Some(timeout)).unwrap();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(io.read_line(&mut line).unwrap(), 0);
                let line = line.to_lowercase();
                if let Some(value) = line.strip_prefix("content-length: ") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            io.read_exact(&mut vec![0; length]).unwrap();
            io
        };
        let reply = |mut io: BufReader<std::net::TcpStream>, text: &str| {
            let body = serde_json::json!({
                "choices": [{ "message": { "content": text }, "finish_reason": "stop" }]
            })
            .to_string();
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close";
            let length = body.len();
            // An aborted request has closed its end.
            let _ = write!(
                io.get_mut(),
                "{head}\r\nContent-Length: {length}\r\n\r\n{body}"
            );
        };
        let next = || rx.recv_timeout(timeout).unwrap();
        translate(&mut session, "朝", false);
        let first = receive();
        translate(&mut session, "昼", true);
        let second = receive();
        reply(second, "noon");
        assert_eq!(next(), ("昼".into(), "noon".into(), true));
        // The next line replaces only the current request, which is done.
        translate(&mut session, "夜", false);
        let third = receive();
        reply(first, "morning");
        assert_eq!(next(), ("朝".into(), "morning".into(), true));
        let context = |session: &Session| {
            let cache = session.cache.lock().unwrap();
            cache
                .context()
                .map(|(input, _)| input.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(context(&session), ["朝", "昼"]);
        // Without a place in the history an unfinished request is dropped.
        translate(&mut session, "雨", false);
        assert_eq!(next(), ("夜".into(), "cancelled".into(), true));
        reply(third, "night");
        reply(receive(), "rain");
        assert_eq!(next(), ("雨".into(), "rain".into(), true));
        assert_eq!(context(&session), ["朝", "昼", "雨"]);
        // A stalled service holds a bounded number of earlier lines.
        let stalled: Vec<_> = (0..8)
            .map(|i| {
                translate(&mut session, &i.to_string(), true);
                receive()
            })
            .collect();
        assert_eq!(session.jobs.len(), FINISHING + 1);
        session.cancel();
        assert!(session.jobs.is_empty());
        // Every one of them reports its end, so no line keeps waiting.
        let mut ended: Vec<_> = stalled.iter().map(|_| next()).collect();
        ended.sort();
        for (i, end) in ended.into_iter().enumerate() {
            assert_eq!(end, (i.to_string(), "cancelled".into(), true));
        }
    }
}
