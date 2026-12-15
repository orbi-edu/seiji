//! Session recordings: while an admin has them on, each watched stretch of a lease (from its
//! first viewer to its last) leaves a directory `<dataDir>/recordings/<id>/`:
//!
//! - `video-N.mp4`: the screen, as the helper encoded it (a new file at each new stream format);
//! - `events.jsonl`: the viewer trace's lines for the lease, touch positions on inputs, and every
//!   frame the helper made (`made`);
//! - `spans.jsonl`: OpenTelemetry spans (OTLP/JSON, one export request a line) for every input,
//!   viewer stall and viewer, each with where it is in the video;
//! - `app.log`: the installed app's unified-log lines;
//! - `meta.json`: the lease, the files, and a summary (input timings, the slowest inputs, inputs
//!   the screen never answered, stalls).
//!
//! No typed text and no key codes: inputs keep their kind, times and touch positions only.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use base64::Engine;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::mp4::Mp4Writer;
use super::{now_ms, now_us};

/// A page that shows no frame for this long while frames are made, or a frame that comes this
/// much later than the viewer's frames usually do, is a stall.
const STALL_MS: f64 = 250.0;
/// The frame ages (made to shown) kept per viewer for its usual age, the lowest of them.
const AGE_WINDOW: usize = 120;
/// An input the page has not answered this long after it reached the helper never will be.
const ANSWER_WAIT_US: i64 = 10_000_000;
/// The frames kept to time the inputs and stalls they answer.
const FRAME_RING: usize = 1200;
/// Spans per line of `spans.jsonl` (and per export to the collector).
const SPAN_BATCH: usize = 256;
/// The slowest inputs, unanswered inputs and stalls that `meta.json` lists.
const MAX_LISTED: usize = 50;
/// Timings kept per kind of input for the percentiles.
const MAX_SAMPLES: usize = 10_000;
/// Helper lines and warnings kept as events of the recording's span.
const MAX_ROOT_EVENTS: usize = 500;
/// Exports that may wait for the collector; past it a batch is not exported (it stays in the file).
const EXPORT_QUEUE: usize = 64;

/// Every recording, the byte budget they share, and the setting an admin changes while Seiji runs.
pub struct Recordings {
    dir: PathBuf,
    on: AtomicBool,
    retention_s: i64,
    max_bytes: u64,
    used: Arc<AtomicU64>,
    /// `<otlpEndpoint>/v1/traces`.
    otlp: Option<String>,
    exporter: OnceLock<Option<mpsc::Sender<String>>>,
    live: StdMutex<HashMap<String, Arc<Recorder>>>,
}

/// What a recording is of.
pub(super) struct Info {
    pub lease: String,
    pub user: String,
    pub platform: String,
    pub model: String,
    pub runtime: Option<String>,
}

impl Recordings {
    pub fn new(cfg: &crate::config::Recording, data_dir: &Path) -> Self {
        let dir = data_dir.join("recordings");
        let used = dir_bytes(&dir);
        Self {
            dir,
            on: AtomicBool::new(cfg.enabled),
            retention_s: cfg.retention_hours as i64 * 3600,
            max_bytes: cfg.max_bytes,
            used: Arc::new(AtomicU64::new(used)),
            otlp: cfg.otlp_endpoint.as_ref().map(|u| format!("{}/v1/traces", u.trim_end_matches('/'))),
            exporter: OnceLock::new(),
            live: StdMutex::default(),
        }
    }

    pub fn on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }

    /// Every watched lease starts or stops recording within a second.
    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    /// The bytes all recordings take, and the most they may.
    pub fn usage(&self) -> (u64, u64) {
        (self.used.load(Ordering::Relaxed), self.max_bytes)
    }

    /// Starts a recording: its directory, its files and a first `meta.json`.
    pub(super) fn start(&self, info: Info) -> std::io::Result<Arc<Recorder>> {
        if self.used.load(Ordering::Relaxed) >= self.max_bytes {
            return Err(std::io::Error::other("the recordings take all of viewer.recording.maxBytes"));
        }
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        let id = format!("rec_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let dir = self.dir.join(&id);
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let events = BufWriter::new(create(&dir.join("events.jsonl"))?);
        let spans = BufWriter::new(create(&dir.join("spans.jsonl"))?);
        let rec = Arc::new(Recorder {
            id: id.clone(),
            dir,
            info,
            started_ms: now_ms(),
            used: self.used.clone(),
            max_bytes: self.max_bytes,
            exporter: self.exporter(),
            stop: CancellationToken::new(),
            state: StdMutex::new(State::new(events, spans)),
        });
        rec.write_meta(&rec.state.lock().expect("recording mutex"));
        self.live.lock().expect("recordings mutex").insert(id, rec.clone());
        Ok(rec)
    }

    /// Ends a recording; `reason` goes to its `meta.json`.
    pub(super) fn end(&self, rec: &Recorder, reason: &str) {
        rec.close(&mut rec.state.lock().expect("recording mutex"), reason);
        self.live.lock().expect("recordings mutex").remove(&rec.id);
    }

    /// The exporter task, made on the first recording (`None` without `otlpEndpoint`).
    fn exporter(&self) -> Option<mpsc::Sender<String>> {
        self.exporter
            .get_or_init(|| {
                let url = self.otlp.clone()?;
                let (tx, mut rx) = mpsc::channel::<String>(EXPORT_QUEUE);
                tokio::spawn(async move {
                    let client = reqwest::Client::new();
                    while let Some(body) = rx.recv().await {
                        let sent = client
                            .post(&url)
                            .header(reqwest::header::CONTENT_TYPE, "application/json")
                            .timeout(std::time::Duration::from_secs(10))
                            .body(body)
                            .send()
                            .await;
                        match sent {
                            Ok(r) if r.status().is_success() => {}
                            Ok(r) => tracing::warn!(status = %r.status(), "the OTLP collector refused recording spans"),
                            Err(e) => tracing::warn!(error = %e, "cannot export recording spans"),
                        }
                    }
                });
                Some(tx)
            })
            .clone()
    }

    /// Every recording's `meta.json`, newest first; a live one as it is now.
    pub fn list(&self) -> Vec<Value> {
        let live = self.live.lock().expect("recordings mutex").clone();
        let mut all: Vec<Value> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let id = e.file_name().to_str()?.to_string();
                valid_id(&id).then_some(())?;
                match live.get(&id) {
                    Some(rec) => Some(rec.meta(&rec.state.lock().expect("recording mutex"))),
                    None => read_meta(&e.path()),
                }
            })
            .collect();
        all.sort_by_key(|m| std::cmp::Reverse(m["started_ms"].as_i64().unwrap_or(0)));
        all
    }

    pub fn meta(&self, id: &str) -> Option<Value> {
        if !valid_id(id) {
            return None;
        }
        if let Some(rec) = self.live.lock().expect("recordings mutex").get(id) {
            return Some(rec.meta(&rec.state.lock().expect("recording mutex")));
        }
        read_meta(&self.dir.join(id))
    }

    /// The path of one of a recording's files, if the name is one and the file exists.
    pub fn file(&self, id: &str, name: &str) -> Option<PathBuf> {
        let video = name
            .strip_prefix("video-")
            .and_then(|n| n.strip_suffix(".mp4"))
            .is_some_and(|n| !n.is_empty() && n.len() <= 6 && n.bytes().all(|b| b.is_ascii_digit()));
        let known = matches!(name, "meta.json" | "events.jsonl" | "spans.jsonl" | "app.log") || video;
        if !valid_id(id) || !known {
            return None;
        }
        let path = self.dir.join(id).join(name);
        path.is_file().then_some(path)
    }

    /// Deletes the recordings that ended more than `retentionHours` ago (the reaper calls it).
    pub fn prune(&self, at: i64) {
        let live = self.live.lock().expect("recordings mutex").keys().cloned().collect::<Vec<_>>();
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let Some(id) = e.file_name().to_str().map(str::to_string) else { continue };
            if !valid_id(&id) || live.contains(&id) {
                continue;
            }
            // A recording that never ended (Seiji stopped) counts from its directory's last change.
            let ended = read_meta(&e.path()).and_then(|m| m["ended_ms"].as_i64()).map(|ms| ms / 1000).or_else(|| {
                let modified = e.metadata().ok()?.modified().ok()?;
                Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64)
            });
            if ended.is_some_and(|t| at - t >= self.retention_s) {
                match std::fs::remove_dir_all(e.path()) {
                    Ok(()) => tracing::info!(recording = %id, "deleted an expired recording"),
                    Err(err) => tracing::warn!(recording = %id, "deleting an expired recording: {err}"),
                }
            }
        }
        self.used.store(dir_bytes(&self.dir), Ordering::Relaxed);
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("rec_").is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn read_meta(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(dir.join("meta.json")).ok()?).ok()
}

fn create(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// One recording, fed by the lease's hub, its viewers and their pages.
pub(super) struct Recorder {
    pub(super) id: String,
    dir: PathBuf,
    info: Info,
    started_ms: i64,
    used: Arc<AtomicU64>,
    max_bytes: u64,
    exporter: Option<mpsc::Sender<String>>,
    /// Cancelled when the recording ends: stops its log collection.
    pub(super) stop: CancellationToken,
    state: StdMutex<State>,
}

struct Segment {
    file: String,
    /// The capture time of the video's first picture (its time 0).
    first_us: Option<i64>,
    width: u32,
    height: u32,
    frames: u64,
}

/// A frame the helper made, kept to time what it answers.
struct Made {
    seq: u32,
    key: bool,
    /// The picture of the frame before, sent again: it answers no input and ends no stall.
    repeat: bool,
    capture_us: i64,
    encode_us: i64,
    read_us: i64,
    /// Per viewer: when Seiji wrote it to the page.
    written: Vec<(String, i64)>,
    /// Per viewer: when the page received and showed it (ms).
    shown: Vec<(String, f64, f64)>,
}

/// An input that reached the helper, waiting for the page to say which frame answered it.
struct Pending {
    viewer: String,
    kind: String,
    ts: f64,
    read_us: i64,
    sent_us: Option<i64>,
    done_us: i64,
    lock_ms: Option<f64>,
    pace_ms: Option<f64>,
    point: Option<(f64, f64)>,
}

#[derive(Default)]
struct Kind {
    count: u64,
    answered: u64,
    total_ms: Vec<f64>,
}

#[derive(Default)]
struct Summary {
    frames_made: u64,
    keyframes: u64,
    moves: u64,
    kinds: BTreeMap<String, Kind>,
    /// Viewer: frames written and frames skipped.
    sent: BTreeMap<String, (u64, u64)>,
    slowest: Vec<Value>,
    unanswered: Vec<Value>,
    unanswered_count: u64,
    stalls: Vec<Value>,
    stall_count: u64,
}

struct State {
    /// Why it ended; `Some` takes nothing more.
    ended: Option<String>,
    ended_ms: Option<i64>,
    bytes: u64,
    events: Option<BufWriter<File>>,
    spans: Option<BufWriter<File>>,
    log: Option<File>,
    /// The timestamp of the last log line kept: lines up to it are already in `app.log`.
    log_last: String,
    video: Option<Mp4Writer>,
    video_bytes: u64,
    /// The `format` of the video being written: description, width, height.
    format: Option<(String, u32, u32)>,
    segments: Vec<Segment>,
    frames: VecDeque<Made>,
    pending: Vec<Pending>,
    /// Per viewer: the last frame its page showed, and when.
    last_shown: HashMap<String, (u32, f64)>,
    /// Per viewer: the ages (Seiji read it to the page showed it, ms) of its last frames.
    ages: HashMap<String, VecDeque<f64>>,
    /// Per viewer: when it joined (ms) and whether it had control.
    viewers: HashMap<String, (i64, bool)>,
    batch: Vec<Value>,
    root_events: Vec<Value>,
    summary: Summary,
}

impl State {
    fn new(events: BufWriter<File>, spans: BufWriter<File>) -> Self {
        Self {
            ended: None,
            ended_ms: None,
            bytes: 0,
            events: Some(events),
            spans: Some(spans),
            log: None,
            log_last: String::new(),
            video: None,
            video_bytes: 0,
            format: None,
            segments: Vec::new(),
            frames: VecDeque::new(),
            pending: Vec::new(),
            last_shown: HashMap::new(),
            ages: HashMap::new(),
            viewers: HashMap::new(),
            batch: Vec::new(),
            root_events: Vec::new(),
            summary: Summary::default(),
        }
    }

    /// The video file and its time of a moment, for a span.
    fn video_at(&self, at_us: i64) -> Option<(String, f64)> {
        let seg = self.segments.iter().rev().find(|s| s.first_us.is_some_and(|f| f <= at_us))?;
        Some((seg.file.clone(), (at_us - seg.first_us?) as f64 / 1000.0))
    }
}

impl Recorder {
    /// Seconds since the recording started.
    pub(super) fn elapsed_s(&self) -> u64 {
        ((now_ms() - self.started_ms).max(0) / 1000) as u64
    }

    pub(super) fn ended(&self) -> bool {
        self.state.lock().expect("recording mutex").ended.is_some()
    }

    /// Counts `n` more bytes; past the budget the recording ends.
    fn charge(&self, st: &mut State, n: u64) -> bool {
        st.bytes += n;
        if self.used.fetch_add(n, Ordering::Relaxed) + n <= self.max_bytes {
            return true;
        }
        tracing::warn!(recording = %self.id, "recordings reached viewer.recording.maxBytes: this one stops");
        self.close(st, "budget");
        false
    }

    fn line(&self, st: &mut State, v: &Value) {
        let Some(f) = st.events.as_mut() else { return };
        let mut line = serde_json::to_vec(v).unwrap_or_default();
        line.push(b'\n');
        match f.write_all(&line) {
            Ok(()) => {
                self.charge(st, line.len() as u64);
            }
            Err(e) => {
                tracing::warn!(recording = %self.id, "recording stopped: {e}");
                self.close(st, "error");
            }
        }
    }

    /// One line of the viewer trace for this lease (`ev` `frame`, `input`, `shown`, `answer`,
    /// `clock`, `helper`, `warning`). Inputs may carry `x` and `y`.
    pub(super) fn event(&self, v: &Value) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_some() {
            return;
        }
        self.line(&mut st, v);
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
        match v["ev"].as_str() {
            Some("frame") => {
                let viewer = s("viewer");
                let written = v["written_us"].as_i64();
                let sent = st.summary.sent.entry(viewer.clone()).or_default();
                if written.is_some() {
                    sent.0 += 1
                } else {
                    sent.1 += 1
                }
                let seq = v["seq"].as_u64().unwrap_or(u64::MAX) as u32;
                if let (Some(at), Some(f)) = (written, st.frames.iter_mut().rev().find(|f| f.seq == seq)) {
                    f.written.push((viewer, at));
                }
            }
            Some("input") => {
                let kind = s("kind");
                if kind == "move" {
                    st.summary.moves += 1;
                    return;
                }
                let p = Pending {
                    viewer: s("viewer"),
                    kind,
                    ts: v["ts"].as_f64().unwrap_or(f64::NAN),
                    read_us: v["read_us"].as_i64().unwrap_or_default(),
                    sent_us: v["sent_us"].as_i64(),
                    done_us: v["done_us"].as_i64().unwrap_or_default(),
                    lock_ms: v["lock_ms"].as_f64(),
                    pace_ms: v["pace_ms"].as_f64(),
                    point: v["x"].as_f64().zip(v["y"].as_f64()),
                };
                // Text and the diagnosis have no frame that answers them.
                if v["ts"].is_number() && p.sent_us.is_some() {
                    st.pending.push(p);
                } else {
                    self.input_span(&mut st, p, None);
                }
            }
            Some("shown") => {
                let viewer = s("viewer");
                let (Some(seq), Some(received), Some(shown)) =
                    (v["seq"].as_u64(), v["received_ms"].as_f64(), v["shown_ms"].as_f64())
                else {
                    return;
                };
                let seq = seq as u32;
                // How late this frame is, past the viewer's usual frame age. A repeat shows a
                // picture the page already has: it neither ends a stall nor sets the usual age.
                let mut late = None;
                if let Some(f) = st.frames.iter_mut().rev().find(|f| f.seq == seq) {
                    f.shown.push((viewer.clone(), received, shown));
                    if f.repeat {
                        return;
                    }
                    let age = shown - f.read_us as f64 / 1000.0;
                    let ages = st.ages.entry(viewer.clone()).or_default();
                    if let Some(floor) = ages.iter().copied().reduce(f64::min) {
                        late = Some(age - floor);
                    }
                    if ages.len() >= AGE_WINDOW {
                        ages.pop_front();
                    }
                    ages.push_back(age);
                }
                let last = st.last_shown.insert(viewer.clone(), (seq, shown));
                let Some((last_seq, last_ms)) = last else { return };
                if shown - last_ms <= STALL_MS {
                    return;
                }
                let decode = shown - received;
                // New pictures made in the gap; all of them when the ring no longer holds it.
                let covered = st.frames.front().is_some_and(|f| f.seq <= last_seq.wrapping_add(1));
                let new_between = st.frames.iter().filter(|f| f.seq > last_seq && f.seq < seq && !f.repeat).count();
                if let Some(late) = late.filter(|l| *l > STALL_MS) {
                    // It reached Seiji in time and the page showed it late: the link or the decoder.
                    let from = (shown - late).max(last_ms);
                    self.stall_span(&mut st, &viewer, (last_seq, from), (seq, shown), "late", decode);
                } else if seq > last_seq.wrapping_add(1) && (!covered || new_between > 0) {
                    // Frames made in the gap never reached the page.
                    self.stall_span(&mut st, &viewer, (last_seq, last_ms), (seq, shown), "skipped", decode);
                }
            }
            Some("answer") => {
                let viewer = s("viewer");
                let ts = v["ts"].as_f64().unwrap_or(f64::NAN);
                let Some(i) = st.pending.iter().position(|p| p.viewer == viewer && p.ts == ts) else { return };
                let p = st.pending.remove(i);
                let answer = (v["seen_ms"].as_f64(), v["capture_us"].as_i64(), v["shown_ms"].as_f64());
                self.input_span(&mut st, p, Some(answer));
            }
            Some("helper") | Some("warning") => {
                let line = v["line"].as_str().unwrap_or_default();
                if !line.contains("[debug]") && st.root_events.len() < MAX_ROOT_EVENTS {
                    let at = v["at_us"].as_i64().unwrap_or_else(now_us);
                    st.root_events.push(event(at, &s("ev"), vec![("line", json!(line))]));
                }
            }
            _ => {}
        }
    }

    /// The stream's format (the helper's `format`): a new one starts a new video file.
    pub(super) fn format(&self, description: &str, width: u32, height: u32) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_some()
            || st.format.as_ref().is_some_and(|(d, w, h)| d == description && *w == width && *h == height)
        {
            return;
        }
        self.end_video(&mut st);
        st.format = Some((description.to_string(), width, height));
        let Ok(avcc) = base64::engine::general_purpose::STANDARD.decode(description) else { return };
        let file = format!("video-{}.mp4", st.segments.len() + 1);
        match Mp4Writer::create(&self.dir.join(&file), &avcc, width, height) {
            Ok(w) => {
                st.video_bytes = w.bytes();
                let n = w.bytes();
                st.video = Some(w);
                st.segments.push(Segment { file: file.clone(), first_us: None, width, height, frames: 0 });
                if st.root_events.len() < MAX_ROOT_EVENTS {
                    let e = event(
                        now_us(),
                        "video",
                        vec![("file", json!(file)), ("width", json!(width)), ("height", json!(height))],
                    );
                    st.root_events.push(e);
                }
                self.charge(&mut st, n);
            }
            Err(e) => tracing::warn!(recording = %self.id, "cannot start {file}: {e}"),
        }
    }

    fn end_video(&self, st: &mut State) {
        if let Some(w) = st.video.take() {
            let before = st.video_bytes;
            match w.finish() {
                Ok(total) => {
                    self.charge(st, total.saturating_sub(before));
                }
                Err(e) => tracing::warn!(recording = %self.id, "cannot finish a recording's video: {e}"),
            }
        }
    }

    /// A frame the helper made, read at `read_us`: into the video, and kept to time what it
    /// answers.
    pub(super) fn made(&self, seq: u32, f: &crate::devices::VideoFrame, read_us: i64) {
        let (key, sample, capture_us) = (f.key, &f.data[..], f.captured_us);
        let encode_us = f.encoded_us.unwrap_or(capture_us);
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_some() {
            return;
        }
        st.summary.frames_made += 1;
        st.summary.keyframes += u64::from(key);
        if let Some(w) = st.video.as_mut() {
            let pushed = w.push(sample, key, capture_us);
            let total = w.bytes();
            match pushed {
                Ok(()) => {
                    let grown = total.saturating_sub(st.video_bytes);
                    st.video_bytes = total;
                    if let Some(seg) = st.segments.last_mut() {
                        // The video starts at its first keyframe: the frames before it are dropped.
                        if seg.first_us.is_none() && key {
                            seg.first_us = Some(capture_us);
                        }
                        seg.frames += u64::from(seg.first_us.is_some());
                    }
                    if !self.charge(&mut st, grown) {
                        return;
                    }
                }
                Err(e) => {
                    tracing::warn!(recording = %self.id, "a recording's video stopped: {e}");
                    st.video = None;
                }
            }
        }
        let line = json!({
            "ev": "made", "seq": seq, "key": key, "repeat": f.repeat, "bytes": sample.len(),
            "capture_us": capture_us, "encode_us": encode_us, "read_us": read_us,
        });
        self.line(&mut st, &line);
        if st.frames.len() >= FRAME_RING {
            st.frames.pop_front();
        }
        let repeat = f.repeat;
        st.frames.push_back(Made { seq, key, repeat, capture_us, encode_us, read_us, written: vec![], shown: vec![] });
    }

    pub(super) fn viewer_joined(&self, viewer: &str, control: bool) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_none() {
            st.viewers.insert(viewer.to_string(), (now_ms(), control));
        }
    }

    /// A viewer left; one that joined before the recording started counts from its start.
    pub(super) fn viewer_left(&self, viewer: &str, control: bool) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_none() {
            st.viewers.entry(viewer.to_string()).or_insert((self.started_ms, control));
            self.watch_span(&mut st, viewer);
        }
    }

    /// Every second: expire unanswered inputs, write what is buffered.
    pub(super) fn tick(&self) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_some() {
            return;
        }
        let now = now_us();
        let (old, keep): (Vec<_>, Vec<_>) =
            std::mem::take(&mut st.pending).into_iter().partition(|p| now - p.done_us > ANSWER_WAIT_US);
        st.pending = keep;
        for p in old {
            self.input_span(&mut st, p, None);
        }
        self.flush_spans(&mut st);
        if let Some(f) = st.events.as_mut() {
            let _ = f.flush();
        }
    }

    /// The text of `log show --style compact`: the lines after the last one kept go to `app.log`.
    pub(super) fn app_log(&self, text: &str) {
        let mut st = self.state.lock().expect("recording mutex");
        if st.ended.is_some() {
            return;
        }
        let mut out = String::new();
        let mut keep = false;
        let mut last = st.log_last.clone();
        for line in text.lines() {
            // A line that starts with its time: `2026-12-08 20:47:01.123 …`; other lines go with it.
            let stamp = line.get(..23).filter(|s| s.as_bytes()[0].is_ascii_digit() && s.as_bytes()[4] == b'-');
            if let Some(stamp) = stamp {
                keep = stamp > st.log_last.as_str();
                if keep {
                    last = stamp.to_string();
                }
            }
            if keep {
                out.push_str(line);
                out.push('\n');
            }
        }
        st.log_last = last;
        if out.is_empty() {
            return;
        }
        if st.log.is_none() {
            match OpenOptions::new().append(true).create(true).mode(0o600).open(self.dir.join("app.log")) {
                Ok(f) => st.log = Some(f),
                Err(e) => {
                    tracing::warn!(recording = %self.id, "cannot keep the app's log: {e}");
                    return;
                }
            }
        }
        if st.log.as_mut().is_some_and(|f| f.write_all(out.as_bytes()).is_ok()) {
            self.charge(&mut st, out.len() as u64);
        }
    }

    /// Ends the recording: the spans still open, the video, and the final `meta.json`.
    fn close(&self, st: &mut State, reason: &str) {
        if st.ended.is_some() {
            return;
        }
        // Spans first: they may still charge bytes, and a budget stop comes back here.
        st.ended = Some(reason.to_string());
        st.ended_ms = Some(now_ms());
        for p in std::mem::take(&mut st.pending) {
            self.input_span(st, p, None);
        }
        for viewer in st.viewers.keys().cloned().collect::<Vec<_>>() {
            self.watch_span(st, &viewer);
        }
        let root = {
            let attrs = vec![
                ("seiji.recording.end_reason", json!(reason)),
                ("seiji.recording.frames_made", json!(st.summary.frames_made)),
                ("seiji.recording.bytes", json!(st.bytes)),
            ];
            let mut s = span(&new_trace(), None, "viewer recording", self.started_ms * 1000, now_us(), attrs);
            s["events"] = Value::Array(std::mem::take(&mut st.root_events));
            s
        };
        st.batch.push(root);
        self.flush_spans(st);
        self.end_video(st);
        if let Some(mut f) = st.events.take() {
            let _ = f.flush();
        }
        if let Some(mut f) = st.spans.take() {
            let _ = f.flush();
        }
        st.log = None;
        st.frames.clear();
        self.write_meta(st);
        self.stop.cancel();
    }

    fn write_meta(&self, st: &State) {
        let tmp = self.dir.join("meta.json.tmp");
        let body = serde_json::to_vec_pretty(&self.meta(st)).unwrap_or_default();
        let written = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut f| f.write_all(&body))
            .and_then(|()| std::fs::rename(&tmp, self.dir.join("meta.json")));
        if let Err(e) = written {
            tracing::warn!(recording = %self.id, "cannot write a recording's meta.json: {e}");
        }
    }

    fn meta(&self, st: &State) -> Value {
        let s = &st.summary;
        let inputs: serde_json::Map<String, Value> = s
            .kinds
            .iter()
            .map(|(k, v)| {
                let (p50, p95) = percentiles(&v.total_ms);
                (
                    k.clone(),
                    json!({ "count": v.count, "answered": v.answered, "total_ms_p50": p50, "total_ms_p95": p95 }),
                )
            })
            .collect();
        let sent: serde_json::Map<String, Value> =
            s.sent.iter().map(|(v, (w, k))| (v.clone(), json!({ "written": w, "skipped": k }))).collect();
        json!({
            "id": self.id,
            "lease_id": self.info.lease,
            "user": self.info.user,
            "platform": self.info.platform,
            "model": self.info.model,
            "runtime": self.info.runtime,
            "seiji_commit": crate::COMMIT,
            "started_ms": self.started_ms,
            "ended_ms": st.ended_ms,
            "end_reason": st.ended,
            "bytes": st.bytes,
            "videos": st.segments.iter().map(|g| json!({
                "file": g.file, "first_capture_us": g.first_us, "width": g.width, "height": g.height, "frames": g.frames,
            })).collect::<Vec<_>>(),
            "summary": {
                "frames_made": s.frames_made,
                "keyframes": s.keyframes,
                "touch_moves": s.moves,
                "inputs": inputs,
                "frames_to_viewers": sent,
                "slowest_inputs": s.slowest,
                "unanswered_inputs": s.unanswered,
                "unanswered_count": s.unanswered_count,
                "stalls": s.stalls,
                "stall_count": s.stall_count,
            },
        })
    }

    fn flush_spans(&self, st: &mut State) {
        while !st.batch.is_empty() {
            let spans: Vec<Value> = st.batch.drain(..st.batch.len().min(SPAN_BATCH)).collect();
            let body = json!({ "resourceSpans": [{
                "resource": { "attributes": attributes(vec![
                    ("service.name", json!("seiji")),
                    ("service.version", json!(crate::COMMIT.unwrap_or(env!("CARGO_PKG_VERSION")))),
                    ("seiji.recording.id", json!(self.id)),
                    ("seiji.lease.id", json!(self.info.lease)),
                    ("enduser.id", json!(self.info.user)),
                    ("seiji.platform", json!(self.info.platform)),
                    ("device.model.identifier", json!(self.info.model)),
                    ("seiji.device.runtime", json!(self.info.runtime)),
                ]) },
                "scopeSpans": [{ "scope": { "name": "seiji.viewer" }, "spans": spans }],
            }]})
            .to_string();
            let Some(f) = st.spans.as_mut() else { return };
            if f.write_all(body.as_bytes()).and_then(|()| f.write_all(b"\n")).is_err() {
                st.spans = None;
                return;
            }
            if let Some(tx) = &self.exporter
                && tx.try_send(body.clone()).is_err()
            {
                tracing::warn!(recording = %self.id, "the OTLP export queue is full: spans stay in spans.jsonl only");
            }
            if !self.charge(st, body.len() as u64 + 1) {
                return;
            }
        }
    }

    /// The span of one input, with a child for each stage of its way to the screen.
    fn input_span(&self, st: &mut State, p: Pending, answer: Option<(Option<f64>, Option<i64>, Option<f64>)>) {
        let (seen_ms, capture_us, shown_ms) = answer.unwrap_or((None, None, None));
        let answered = shown_ms.is_some();
        let frame = capture_us.and_then(|c| st.frames.iter().rev().find(|f| f.capture_us == c));
        let written = frame.and_then(|f| f.written.iter().find(|(v, _)| *v == p.viewer).map(|(_, at)| *at));
        let received = frame.and_then(|f| f.shown.iter().find(|(v, ..)| *v == p.viewer).map(|(_, r, _)| *r));
        let ms_us = |ms: f64| (ms * 1000.0) as i64;
        let start = seen_ms.map(ms_us).unwrap_or(p.read_us);
        let end = shown_ms.map(ms_us).unwrap_or(p.done_us).max(start);
        let stages = [
            ("upload", seen_ms.map(ms_us), Some(p.read_us)),
            ("server", Some(p.read_us), p.sent_us),
            ("device", p.sent_us, capture_us),
            ("encode", capture_us, frame.map(|f| f.encode_us)),
            ("helper", frame.map(|f| f.encode_us), frame.map(|f| f.read_us)),
            ("server out", frame.map(|f| f.read_us), written),
            ("network", written, received.map(ms_us)),
            ("decode", received.map(ms_us), shown_ms.map(ms_us)),
        ];
        let total_ms = (end - start) as f64 / 1000.0;
        let video = st.video_at(start);
        let mut attrs = vec![
            ("seiji.recording.id", json!(self.id)),
            ("seiji.viewer", json!(p.viewer)),
            ("seiji.input.kind", json!(p.kind)),
            ("seiji.input.answered", json!(answered)),
            ("seiji.input.total_ms", json!(total_ms)),
        ];
        if let Some((x, y)) = p.point {
            attrs.extend([("seiji.input.x", json!(x)), ("seiji.input.y", json!(y))]);
        }
        attrs.extend(p.lock_ms.map(|v| ("seiji.input.lock_ms", json!(v))));
        attrs.extend(p.pace_ms.map(|v| ("seiji.input.pace_ms", json!(v))));
        attrs.extend(frame.map(|f| ("seiji.frame.seq", json!(f.seq))));
        if let Some((file, at)) = &video {
            attrs.extend([("seiji.video.file", json!(file)), ("seiji.video.offset_ms", json!(at))]);
        }
        let trace = new_trace();
        let root = span(&trace, None, &format!("input {}", p.kind), start, end, attrs);
        let parent = root["spanId"].as_str().unwrap_or_default().to_string();
        let mut breakdown = serde_json::Map::new();
        for (name, a, b) in stages {
            if let (Some(a), Some(b)) = (a, b)
                && b >= a
            {
                breakdown.insert(name.to_string(), json!((b - a) as f64 / 1000.0));
                st.batch.push(span(&trace, Some(&parent), name, a, b, vec![("seiji.recording.id", json!(self.id))]));
            }
        }
        st.batch.push(root);

        // The summary.
        let kind = st.summary.kinds.entry(p.kind.clone()).or_default();
        kind.count += 1;
        let listed = json!({
            "kind": p.kind, "viewer": p.viewer, "at_ms": start / 1000, "total_ms": total_ms, "stages_ms": breakdown,
            "x": p.point.map(|(x, _)| x), "y": p.point.map(|(_, y)| y),
            "video": video.as_ref().map(|(f, at)| json!({ "file": f, "offset_ms": at })),
        });
        if answered {
            kind.answered += 1;
            if kind.total_ms.len() < MAX_SAMPLES {
                kind.total_ms.push(total_ms);
            }
            let slowest = &mut st.summary.slowest;
            let at = slowest.partition_point(|v| v["total_ms"].as_f64().unwrap_or(0.0) >= total_ms);
            if at < MAX_LISTED {
                slowest.insert(at, listed);
                slowest.truncate(MAX_LISTED);
            }
        } else if p.sent_us.is_some() && p.ts.is_finite() {
            st.summary.unanswered_count += 1;
            if st.summary.unanswered.len() < MAX_LISTED {
                st.summary.unanswered.push(listed);
            }
        }
        if st.batch.len() >= SPAN_BATCH {
            self.flush_spans(st);
        }
    }

    /// A stall on a page: frames made in a gap never reached it (`skipped`), or a frame reached
    /// Seiji in time and the page showed it late (`late`). `decode_ms`: the page's received to
    /// shown of the frame that ended it.
    fn stall_span(
        &self,
        st: &mut State,
        viewer: &str,
        (from_seq, from_ms): (u32, f64),
        (to_seq, to_ms): (u32, f64),
        kind: &str,
        decode_ms: f64,
    ) {
        let between = |f: &&Made| f.seq > from_seq && f.seq < to_seq;
        let sent = st.frames.iter().filter(between).filter(|f| f.written.iter().any(|(v, _)| v == viewer)).count();
        let keys = st.frames.iter().filter(between).filter(|f| f.key).count();
        let made = to_seq.saturating_sub(from_seq).saturating_sub(1);
        let (start, end) = ((from_ms * 1000.0) as i64, (to_ms * 1000.0) as i64);
        let video = st.video_at(start);
        let mut attrs = vec![
            ("seiji.recording.id", json!(self.id)),
            ("seiji.viewer", json!(viewer)),
            ("seiji.stall.kind", json!(kind)),
            ("seiji.stall.ms", json!(to_ms - from_ms)),
            ("seiji.stall.decode_ms", json!(decode_ms)),
            ("seiji.stall.frames_made", json!(made)),
            ("seiji.stall.frames_sent", json!(sent)),
            ("seiji.stall.keyframes_made", json!(keys)),
        ];
        if let Some((file, at)) = &video {
            attrs.extend([("seiji.video.file", json!(file)), ("seiji.video.offset_ms", json!(at))]);
        }
        st.batch.push(span(&new_trace(), None, "viewer stall", start, end, attrs));
        st.summary.stall_count += 1;
        if st.summary.stalls.len() < MAX_LISTED {
            st.summary.stalls.push(json!({
                "viewer": viewer, "kind": kind, "at_ms": start / 1000, "ms": to_ms - from_ms,
                "decode_ms": decode_ms, "frames_made": made, "frames_sent": sent,
                "video": video.map(|(f, at)| json!({ "file": f, "offset_ms": at })),
            }));
        }
    }

    fn watch_span(&self, st: &mut State, viewer: &str) {
        let (joined, control) = st.viewers.remove(viewer).unwrap_or((self.started_ms, false));
        let (written, skipped) = st.summary.sent.get(viewer).copied().unwrap_or_default();
        let attrs = vec![
            ("seiji.recording.id", json!(self.id)),
            ("seiji.viewer", json!(viewer)),
            ("seiji.viewer.control", json!(control)),
            ("seiji.viewer.frames_written", json!(written)),
            ("seiji.viewer.frames_skipped", json!(skipped)),
        ];
        st.batch.push(span(&new_trace(), None, "viewer watch", joined * 1000, now_us(), attrs));
    }
}

fn percentiles(v: &[f64]) -> (Option<f64>, Option<f64>) {
    if v.is_empty() {
        return (None, None);
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let at = |q: f64| s[((s.len() - 1) as f64 * q).round() as usize];
    (Some(at(0.5)), Some(at(0.95)))
}

fn new_trace() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn new_span() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..16].to_string()
}

/// OTLP/JSON attributes.
fn attributes(kv: Vec<(&str, Value)>) -> Vec<Value> {
    kv.into_iter()
        .filter_map(|(k, v)| {
            let value = match v {
                Value::String(s) => json!({ "stringValue": s }),
                Value::Bool(b) => json!({ "boolValue": b }),
                Value::Number(n) if n.is_f64() => json!({ "doubleValue": n }),
                Value::Number(n) => json!({ "intValue": n.to_string() }),
                _ => return None,
            };
            Some(json!({ "key": k, "value": value }))
        })
        .collect()
}

/// An OTLP/JSON span (internal kind); times in Unix µs.
fn span(trace: &str, parent: Option<&str>, name: &str, start_us: i64, end_us: i64, attrs: Vec<(&str, Value)>) -> Value {
    json!({
        "traceId": trace,
        "spanId": new_span(),
        "parentSpanId": parent.unwrap_or_default(),
        "name": name,
        "kind": 1,
        "startTimeUnixNano": (start_us.max(0) as u64 * 1000).to_string(),
        "endTimeUnixNano": (end_us.max(start_us).max(0) as u64 * 1000).to_string(),
        "attributes": attributes(attrs),
    })
}

fn event(at_us: i64, name: &str, attrs: Vec<(&str, Value)>) -> Value {
    json!({ "timeUnixNano": (at_us.max(0) as u64 * 1000).to_string(), "name": name, "attributes": attributes(attrs) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recordings(dir: &Path, max_bytes: u64) -> Recordings {
        let cfg = crate::config::Recording { enabled: true, retention_hours: 1, max_bytes, otlp_endpoint: None };
        Recordings::new(&cfg, dir)
    }

    fn info() -> Info {
        Info { lease: "l_1".into(), user: "ana".into(), platform: "ios".into(), model: "m".into(), runtime: None }
    }

    #[test]
    fn only_a_recordings_own_files_are_served() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        assert!(r.file(&rec.id, "meta.json").is_some());
        assert!(r.file(&rec.id, "events.jsonl").is_some());
        for bad in ["../meta.json", "meta.json.tmp", "video-.mp4", "video-1.mp4", "seiji.db", ""] {
            assert!(r.file(&rec.id, bad).is_none(), "{bad}");
        }
        assert!(r.file("rec_../../etc", "meta.json").is_none());
        assert!(r.meta("l_0123abcdef01").is_none(), "a lease id is no recording id");
    }

    #[test]
    fn a_recording_stops_at_the_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 4096);
        let rec = r.start(info()).unwrap();
        for n in 0..100 {
            rec.event(&json!({ "ev": "helper", "line": format!("seiji-sim: line {n} {}", "x".repeat(40)) }));
        }
        let meta = r.meta(&rec.id).unwrap();
        assert_eq!(meta["end_reason"], "budget", "{meta}");
        let events = std::fs::read_to_string(dir.path().join("recordings").join(&rec.id).join("events.jsonl")).unwrap();
        assert!(events.lines().count() < 60, "it stopped at the budget: {} bytes", events.len());
        assert!(r.start(info()).is_err(), "no new recording past the budget");
    }

    #[test]
    fn an_answered_input_has_a_span_for_each_stage_and_its_place_in_the_video() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        // An avcC: version 1, High profile, one SPS, one PPS.
        rec.format("AWQAH//hAARnZAAfAQACaM4=", 402, 874);
        let key = [0, 0, 0, 2, 0x65, 0];
        rec.made(0, &vf(true, false, &key, 1_000_000, 1_002_000), 1_003_000);
        let input = json!({"ev": "input", "viewer": "v1", "kind": "down", "ts": 5.0, "read_us": 1_100_000,
            "sent_us": 1_101_000, "done_us": 1_101_500, "x": 0.25, "y": 0.75});
        rec.event(&input);
        rec.made(1, &vf(false, false, &[0, 0, 0, 2, 0x41, 1], 1_140_000, 1_143_000), 1_144_000);
        rec.event(&json!({"ev": "frame", "viewer": "v1", "seq": 1, "written_us": 1_145_000, "read_us": 1_144_000}));
        rec.event(&json!({"ev": "shown", "viewer": "v1", "seq": 1, "received_ms": 1_180.0, "shown_ms": 1_200.0}));
        rec.event(&json!({"ev": "answer", "viewer": "v1", "ts": 5.0, "seen_ms": 1_070.0, "capture_us": 1_140_000,
            "shown_ms": 1_200.0}));
        r.end(&rec, "lease_ended");

        let at = dir.path().join("recordings").join(&rec.id);
        let lines = std::fs::read_to_string(at.join("spans.jsonl")).unwrap();
        let spans: Vec<Value> = lines
            .lines()
            .flat_map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["resourceSpans"][0]["scopeSpans"][0]["spans"]
                    .as_array()
                    .unwrap()
                    .clone()
            })
            .collect();
        let named = |n: &str| spans.iter().find(|s| s["name"] == n).unwrap_or_else(|| panic!("no {n}: {spans:?}"));
        let down = named("input down");
        let attr = |s: &Value, k: &str| {
            s["attributes"].as_array().unwrap().iter().find(|a| a["key"] == k).map(|a| a["value"].clone())
        };
        assert_eq!(down["startTimeUnixNano"], "1070000000");
        assert_eq!(down["endTimeUnixNano"], "1200000000");
        assert_eq!(attr(down, "seiji.input.x"), Some(json!({"doubleValue": 0.25})));
        assert_eq!(attr(down, "seiji.video.offset_ms"), Some(json!({"doubleValue": 70.0})));
        let device = named("device");
        assert_eq!(device["parentSpanId"], down["spanId"]);
        assert_eq!(
            (device["startTimeUnixNano"].as_str(), device["endTimeUnixNano"].as_str()),
            (Some("1101000000"), Some("1140000000"))
        );
        for stage in ["upload", "server", "encode", "helper", "server out", "network", "decode"] {
            assert_eq!(named(stage)["traceId"], down["traceId"], "{stage}");
        }
        named("viewer recording");
        let meta: Value = serde_json::from_slice(&std::fs::read(at.join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta["summary"]["inputs"]["down"]["total_ms_p50"], 130.0, "{meta}");
        assert_eq!(meta["summary"]["slowest_inputs"][0]["stages_ms"]["device"], 39.0, "{meta}");
        assert_eq!(meta["videos"][0]["frames"], 2);
        let mp4 = std::fs::read(at.join("video-1.mp4")).unwrap();
        assert_eq!(&mp4[4..8], b"ftyp");
    }

    #[test]
    fn a_page_gap_with_frames_made_is_a_stall_and_a_still_screen_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        let shown =
            |seq: u32, ms: f64| json!({"ev": "shown", "viewer": "v1", "seq": seq, "received_ms": ms, "shown_ms": ms});
        rec.event(&shown(1, 1000.0));
        rec.event(&shown(2, 5000.0)); // still screen: nothing made in between
        rec.event(&shown(9, 5900.0)); // six frames made, none shown for 900 ms
        r.end(&rec, "turned_off");
        let meta = r.meta(&rec.id).unwrap();
        assert_eq!(meta["summary"]["stall_count"], 1, "{meta}");
        assert_eq!(meta["summary"]["stalls"][0]["frames_made"], 6);
        assert_eq!(meta["summary"]["stalls"][0]["ms"], 900.0);
        assert_eq!(meta["summary"]["stalls"][0]["kind"], "skipped");
    }

    #[test]
    fn a_frame_shown_late_is_a_stall_even_when_none_was_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        // Seiji reads each frame at `made_ms`; the page receives it 70 ms later and shows it at `shown_ms`.
        let frame = |seq: u32, made_ms: f64, shown_ms: f64| {
            let us = (made_ms * 1000.0) as i64;
            rec.made(seq, &vf(false, false, &[0, 0, 0, 2, 0x41, 0], us - 6000, us - 1000), us);
            rec.event(&json!({"ev": "shown", "viewer": "v1", "seq": seq, "received_ms": made_ms + 70.0, "shown_ms": shown_ms}));
        };
        for n in 1..=5 {
            let at = 1000.0 + f64::from(n) * 16.0;
            frame(n, at, at + 100.0); // the usual age: 100 ms
        }
        frame(6, 1200.0, 2200.0); // the decoder held it 930 ms
        frame(7, 5000.0, 5100.0); // after a still screen, on time
        r.end(&rec, "turned_off");
        let meta = r.meta(&rec.id).unwrap();
        let stalls = &meta["summary"]["stalls"];
        assert_eq!(meta["summary"]["stall_count"], 1, "{meta}");
        assert_eq!(stalls[0]["kind"], "late");
        assert_eq!(stalls[0]["ms"], 900.0, "from when it was due to when it showed");
        assert_eq!(stalls[0]["decode_ms"], 930.0);
        assert_eq!(stalls[0]["frames_made"], 0);
    }

    #[test]
    fn repeats_held_through_a_device_pause_are_no_stall() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        let frame = |seq: u32, repeat: bool, made_ms: f64, shown_ms: f64| {
            let us = (made_ms * 1000.0) as i64;
            rec.made(seq, &vf(false, repeat, &[0, 0, 0, 2, 0x41, 0], us - 6000, us - 1000), us);
            rec.event(&json!({"ev": "shown", "viewer": "v1", "seq": seq, "received_ms": made_ms + 70.0, "shown_ms": shown_ms}));
        };
        for n in 1..=5 {
            let at = 1000.0 + f64::from(n) * 16.0;
            frame(n, false, at, at + 100.0);
        }
        // The last change shows on time; its 3 repeats wait in the decoder while the device draws
        // nothing for 1 s, and come out with the next change.
        for n in 6..=8 {
            frame(n, true, 1100.0 + f64::from(n) * 16.0, 2300.0);
        }
        frame(9, false, 2200.0, 2300.0);
        r.end(&rec, "turned_off");
        let meta = r.meta(&rec.id).unwrap();
        assert_eq!(meta["summary"]["stall_count"], 0, "{meta}");
    }

    #[test]
    fn an_expired_recording_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let old = r.start(info()).unwrap();
        r.end(&old, "turned_off");
        let live = r.start(info()).unwrap();
        // From the recording's own end, so a clock second that ticks during the test changes nothing.
        let ended = r.meta(&old.id).unwrap()["ended_ms"].as_i64().unwrap() / 1000;
        r.prune(ended + 3599);
        assert_eq!(r.list().len(), 2, "kept within retentionHours");
        r.prune(ended + 3600);
        let ids: Vec<Value> = r.list().into_iter().map(|m| m["id"].clone()).collect();
        assert_eq!(ids, [json!(live.id)], "a live recording stays");
        assert!(r.usage().0 > 0);
    }

    #[test]
    fn the_app_log_keeps_each_line_once() {
        let dir = tempfile::tempdir().unwrap();
        let r = recordings(dir.path(), 1 << 30);
        let rec = r.start(info()).unwrap();
        let head = "Timestamp               Ty Process[PID:TID]\n";
        rec.app_log(&format!(
            "{head}2026-12-08 20:47:01.100 Df Demo[1:2] one\n  more of one\n2026-12-08 20:47:02.000 Df Demo[1:2] two\n"
        ));
        rec.app_log(&format!(
            "{head}2026-12-08 20:47:02.000 Df Demo[1:2] two\n2026-12-08 20:47:03.000 Df Demo[1:2] three\n"
        ));
        let log = std::fs::read_to_string(dir.path().join("recordings").join(&rec.id).join("app.log")).unwrap();
        assert_eq!(
            log,
            "2026-12-08 20:47:01.100 Df Demo[1:2] one\n  more of one\n2026-12-08 20:47:02.000 Df Demo[1:2] two\n2026-12-08 20:47:03.000 Df Demo[1:2] three\n"
        );
    }

    fn vf(key: bool, repeat: bool, data: &[u8], captured_us: i64, encoded_us: i64) -> crate::devices::VideoFrame {
        let data = bytes::Bytes::copy_from_slice(data);
        crate::devices::VideoFrame { key, captured_us, encoded_us: Some(encoded_us), data, repeat }
    }
}
