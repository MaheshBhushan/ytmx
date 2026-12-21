//! The player daemon: owns mpv, the queue, prefetching and radio.
//!
//! mpv's playlist is kept at most two entries long: [current, next]. The next
//! track's stream is resolved while the current one plays and appended, so
//! mpv pre-buffers it (`--prefetch-playlist`) and transitions gaplessly; a
//! manual skip to an already-appended track is just `playlist-next`.

use crate::api::Api;
use crate::ipc::{Event, Repeat, Request, Response, State};
use crate::model::{self, Item};
use crate::mpv::Mpv;
use crate::resolve::{Resolver, Stream};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use interprocess::local_socket::tokio::{Stream as LocalConn, prelude::*};
use interprocess::local_socket::ListenerOptions;
use tokio::sync::{mpsc, oneshot, watch};

type Reply = oneshot::Sender<Response>;

enum Mode {
    Replace,
    Insert { next: bool },
}

enum Internal {
    Resolved { epoch: u64, video_id: String, res: Result<Stream, String> },
    Prefetched { pepoch: u64, video_id: String, res: Result<Stream, String> },
    QueueReady { reply: Option<Reply>, res: Result<Loaded, String>, mode: Mode },
    Extended { radio_id: u64, res: Result<Loaded, String> },
}

struct Loaded {
    items: Vec<Item>,
    start: usize,
    cont: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Persist {
    volume: f64,
    repeat: Repeat,
    autoplay: bool,
}

impl Default for Persist {
    fn default() -> Self {
        Persist { volume: 70.0, repeat: Repeat::Off, autoplay: true }
    }
}

fn persist_path() -> std::path::PathBuf {
    crate::paths::config_dir().join("player.json")
}

struct Player {
    api: Api,
    res: Arc<Resolver>,
    mpv: Arc<Mpv>,
    int: mpsc::UnboundedSender<Internal>,
    queue: Vec<Item>,
    index: Option<usize>,
    qver: u64,
    paused: bool,
    loading: bool,
    /// The current track ended or failed with nothing to follow it: mpv is silent.
    idle: bool,
    position: f64,
    duration: f64,
    volume: f64,
    muted: bool,
    /// The desktop mixer; when present `volume` is the system output volume.
    mixer: Option<crate::sysvol::Mixer>,
    repeat: Repeat,
    autoplay: bool,
    radio_cont: Option<String>,
    /// Which queue a radio request belongs to; bumped when the queue is replaced.
    radio_id: u64,
    extending: bool,
    advance_after_extend: bool,
    epoch: u64,
    pepoch: u64,
    /// mpv's playlist entry id for the current track.
    mpv_cur: Option<i64>,
    /// (video id, mpv playlist entry id) appended to mpv after the current track.
    mpv_next: Option<(String, i64)>,
    failures: u32,
    /// Times the current track was restarted because mpv could not play it.
    retries: u32,
    error: Option<String>,
    toast: Option<String>,
    toast_id: u64,
    state_tx: watch::Sender<State>,
    queue_tx: watch::Sender<(u64, Arc<Vec<Item>>)>,
}

/// Body for /next from a watchEndpoint / watchPlaylistEndpoint.
fn next_body(endpoint: &Value) -> Value {
    let (kind, v) = model::endpoint_kind(endpoint).map(|(k, v)| (k.to_string(), v.clone())).unwrap_or_default();
    let mut b = json!({});
    for k in ["videoId", "playlistId", "params", "index", "playlistSetVideoId", "playerParams"] {
        if let Some(x) = v.get(k) {
            b[k] = x.clone();
        }
    }
    if kind == "watchEndpoint" && b.get("playlistId").is_none() {
        // A bare song plays as its radio, like the web client.
        if let Some(id) = v["videoId"].as_str() {
            b["playlistId"] = json!(format!("RDAMVM{id}"));
            b["params"] = json!("wAEB");
        }
    }
    b
}

// ---------- queue edits ----------
// Index bookkeeping without I/O; `Player` wraps each with mpv and prefetch work.

/// The track after `index`; wraps to the start under Repeat::All.
fn next_index(index: Option<usize>, len: usize, repeat: Repeat) -> Option<usize> {
    let i = index?;
    if i + 1 < len {
        Some(i + 1)
    } else if repeat == Repeat::All && len > 0 {
        Some(0)
    } else {
        None
    }
}

/// Insert `items` after the current track (`next`) or at the end; returns where they start.
fn insert_tracks(queue: &mut Vec<Item>, index: Option<usize>, items: Vec<Item>, next: bool) -> usize {
    let at = match (index, next) {
        (Some(i), true) => i + 1,
        _ => queue.len(),
    }
    .min(queue.len());
    queue.splice(at..at, items.into_iter().map(|mut t| {
        t.selected = false;
        t
    }));
    at
}

/// Append radio tracks not already queued; true when anything was added.
fn append_fresh(queue: &mut Vec<Item>, items: Vec<Item>) -> bool {
    let mut have: std::collections::HashSet<String> = queue.iter().filter_map(|t| t.video_id.clone()).collect();
    let before = queue.len();
    queue.extend(items.into_iter().filter(|t| t.video_id.as_ref().is_some_and(|v| have.insert(v.clone()))).map(|mut t| {
        t.selected = false;
        t
    }));
    queue.len() > before
}

/// Move the track at `from` to `to`, keeping `index` on the same track. False when nothing moved.
fn move_track(queue: &mut Vec<Item>, index: &mut Option<usize>, from: usize, to: usize) -> bool {
    if from >= queue.len() || to >= queue.len() || from == to {
        return false;
    }
    let t = queue.remove(from);
    queue.insert(to, t);
    if let Some(i) = index.as_mut() {
        *i = if *i == from {
            to
        } else if from < *i && to >= *i {
            *i - 1
        } else if from > *i && to <= *i {
            *i + 1
        } else {
            *i
        };
    }
    true
}

#[derive(Debug, PartialEq)]
enum Removed {
    /// The playing track went away; `index` points at the one that took its place.
    Current,
    /// The playing track was the last one; nothing is current now.
    Ended,
    /// Another track went away while one plays.
    Other,
    /// Nothing was playing.
    Idle,
}

/// Remove the track at `at`, keeping `index` on the same track. None when `at` is out of range.
fn remove_track(queue: &mut Vec<Item>, index: &mut Option<usize>, at: usize) -> Option<Removed> {
    if at >= queue.len() {
        return None;
    }
    queue.remove(at);
    Some(match *index {
        Some(i) if i == at && at < queue.len() => Removed::Current,
        Some(i) if i == at => {
            *index = None;
            Removed::Ended
        }
        Some(i) => {
            if at < i {
                *index = Some(i - 1);
            }
            Removed::Other
        }
        None => Removed::Idle,
    })
}

/// Keep only the current track (or nothing).
fn clear_queue(queue: &mut Vec<Item>, index: &mut Option<usize>) {
    match *index {
        Some(i) => {
            let cur = queue.remove(i);
            *queue = vec![cur];
            *index = Some(0);
        }
        None => queue.clear(),
    }
}

/// Shuffle the tracks after the current one.
fn shuffle_upcoming<R: rand::Rng + ?Sized>(queue: &mut [Item], index: Option<usize>, rng: &mut R) {
    use rand::seq::SliceRandom;
    let from = index.map(|i| i + 1).unwrap_or(0);
    if from < queue.len() {
        queue[from..].shuffle(rng);
    }
}

async fn load_next(api: &Api, body: Value) -> Result<Loaded, String> {
    let wanted = body.get("videoId").and_then(Value::as_str).map(String::from);
    let r = api.next(body).await.map_err(|e| format!("{e:#}"))?;
    let w = model::parse_next(&r);
    let items: Vec<Item> = w.items.into_iter().filter(|i| i.video_id.is_some()).collect();
    if items.is_empty() {
        return Err("nothing playable there".into());
    }
    let start = items.iter().position(|i| i.selected).or_else(|| wanted.and_then(|w| items.iter().position(|i| i.video_id.as_deref() == Some(&w)))).unwrap_or(0);
    Ok(Loaded { items, start, cont: w.continuation })
}

impl Player {
    fn publish(&self) {
        let cur = self.index.and_then(|i| self.queue.get(i)).cloned();
        self.state_tx.send_replace(State {
            current: cur,
            index: self.index,
            queue_len: self.queue.len(),
            queue_version: self.qver,
            paused: self.paused,
            loading: self.loading,
            position: self.position,
            duration: self.duration,
            volume: self.volume,
            muted: self.muted,
            system_volume: self.mixer.is_some(),
            repeat: self.repeat,
            autoplay: self.autoplay,
            error: self.error.clone(),
            toast_id: self.toast_id,
            toast: self.toast.clone(),
        });
    }

    fn publish_queue(&mut self) {
        self.qver += 1;
        self.queue_tx.send_replace((self.qver, Arc::new(self.queue.clone())));
        self.publish();
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.toast = Some(msg.into());
        self.toast_id += 1;
        self.publish();
    }

    fn save(&self) {
        // The stored volume is mpv's; with a system mixer keep whatever was stored.
        let volume = match self.mixer {
            Some(_) => std::fs::read(persist_path()).ok().and_then(|b| serde_json::from_slice::<Persist>(&b).ok()).map(|p| p.volume).unwrap_or(70.0),
            None => self.volume,
        };
        let p = Persist { volume, repeat: self.repeat, autoplay: self.autoplay };
        let _ = std::fs::write(persist_path(), serde_json::to_vec(&p).unwrap_or_default());
    }

    fn vid(&self, i: usize) -> Option<String> {
        self.queue.get(i).and_then(|t| t.video_id.clone())
    }

    fn next_index(&self) -> Option<usize> {
        next_index(self.index, self.queue.len(), self.repeat)
    }

    fn start(&mut self, i: usize) {
        let Some(vid) = self.vid(i) else { return };
        self.index = Some(i);
        self.epoch += 1;
        self.pepoch += 1;
        self.mpv_next = None;
        self.loading = true;
        self.advance_after_extend = false;
        self.idle = false;
        self.retries = 0;
        self.error = None;
        self.position = 0.0;
        self.duration = 0.0;
        let (res, tx, epoch) = (self.res.clone(), self.int.clone(), self.epoch);
        tokio::spawn(async move {
            let r = res.resolve(&vid).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Internal::Resolved { epoch, video_id: vid, res: r });
        });
        self.publish();
    }

    /// Nothing is current any more: silence mpv and drop whatever is still resolving.
    async fn halt(&mut self) {
        let _ = self.mpv.cmd(json!(["stop"])).await;
        self.epoch += 1;
        self.pepoch += 1;
        self.mpv_next = None;
        self.mpv_cur = None;
        self.advance_after_extend = false;
        self.index = None;
        self.loading = false;
        self.idle = false;
        self.position = 0.0;
    }

    async fn on_resolved(&mut self, epoch: u64, vid: String, res: Result<Stream, String>) {
        if epoch != self.epoch {
            return;
        }
        match res {
            Ok(s) => {
                match self.mpv.load(&s.url, "replace", s.user_agent.as_deref()).await {
                    Ok(id) => self.mpv_cur = Some(id),
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
                let _ = self.mpv.set("pause", json!(false)).await;
                self.loading = false;
                self.failures = 0;
                self.report(vid);
                self.prefetch();
                self.maybe_extend();
                self.publish();
            }
            Err(e) => {
                self.loading = false;
                self.failures += 1;
                let title = self.index.and_then(|i| self.queue.get(i)).map(|t| t.title.clone()).unwrap_or_default();
                self.error = Some(format!("{title}: {e}"));
                self.say(format!("Can't play {title}; skipping"));
                if self.failures < 5
                    && let Some(n) = self.next_index() {
                        self.start(n);
                    } else {
                        self.idle = true;
                    }
            }
        }
    }

    fn report(&self, vid: String) {
        let api = self.api.clone();
        tokio::spawn(async move {
            if let Err(e) = api.report_playback(&vid).await {
                eprintln!("history report for {vid}: {e:#}");
            }
        });
    }

    fn prefetch(&mut self) {
        let Some(n) = self.next_index() else { return };
        let Some(vid) = self.vid(n) else { return };
        if self.mpv_next.as_ref().is_some_and(|(v, _)| *v == vid) {
            return;
        }
        let (res, tx, pepoch) = (self.res.clone(), self.int.clone(), self.pepoch);
        // Warm the one after too, so a double skip is also instant.
        let after = self.vid(n + 1);
        tokio::spawn(async move {
            let r = res.resolve(&vid).await.map_err(|e| format!("{e:#}"));
            let _ = tx.send(Internal::Prefetched { pepoch, video_id: vid, res: r });
            if let Some(a) = after {
                let _ = res.resolve(&a).await;
            }
        });
    }

    async fn on_prefetched(&mut self, pepoch: u64, vid: String, res: Result<Stream, String>) {
        if pepoch != self.pepoch || self.loading || self.idle || self.mpv_next.is_some() {
            return;
        }
        let Some(n) = self.next_index() else { return };
        if self.vid(n).as_deref() != Some(&vid) || Some(n) == self.index {
            return;
        }
        if let Ok(s) = res
            // "-play": the current track may have just ended, its event still on the way.
            && let Ok(id) = self.mpv.load(&s.url, "append-play", s.user_agent.as_deref()).await {
                self.mpv_next = Some((vid, id));
            }
    }

    /// The upcoming track changed: drop what mpv has queued and prefetch again.
    async fn invalidate_next(&mut self) {
        self.pepoch += 1;
        if self.mpv_next.take().is_some() {
            let _ = self.mpv.cmd(json!(["playlist-clear"])).await;
        }
        self.prefetch();
    }

    fn maybe_extend(&mut self) {
        let Some(i) = self.index else { return };
        if self.extending || i + 3 < self.queue.len() || self.repeat != Repeat::Off {
            return;
        }
        let body = if let Some(tok) = self.radio_cont.clone() {
            json!({ "continuation": tok })
        } else if self.autoplay {
            let Some(last) = self.queue.last().and_then(|t| t.video_id.clone()) else { return };
            json!({ "videoId": last, "playlistId": format!("RDAMVM{last}"), "params": "wAEB" })
        } else {
            return;
        };
        self.extending = true;
        let (api, tx, radio_id) = (self.api.clone(), self.int.clone(), self.radio_id);
        tokio::spawn(async move {
            let res = async {
                let r = api.next(body).await.map_err(|e| format!("{e:#}"))?;
                let w = model::parse_next(&r);
                Ok(Loaded { items: w.items, start: 0, cont: w.continuation })
            }
            .await;
            let _ = tx.send(Internal::Extended { radio_id, res });
        });
    }

    /// Forget the queue's radio; a request still under way no longer applies.
    fn drop_radio(&mut self) {
        self.radio_id += 1;
        self.radio_cont = None;
        self.extending = false;
        self.advance_after_extend = false;
    }

    async fn on_extended(&mut self, radio_id: u64, res: Result<Loaded, String>) {
        if radio_id != self.radio_id {
            return;
        }
        self.extending = false;
        let advance = std::mem::take(&mut self.advance_after_extend);
        match res {
            Ok(l) => {
                let added = append_fresh(&mut self.queue, l.items);
                // A spent continuation with nothing new ends that radio; autoplay takes over.
                self.radio_cont = if added { l.cont } else { None };
                self.publish_queue();
                if advance && added {
                    if let Some(n) = self.next_index() {
                        self.start(n);
                    }
                } else {
                    self.prefetch();
                }
            }
            Err(e) => eprintln!("radio: {e}"),
        }
    }

    async fn advance(&mut self, manual: bool) {
        if let Some(n) = self.next_index() {
            if let Some((v, id)) = &self.mpv_next
                && self.vid(n).as_ref() == Some(v) && !self.loading {
                    // Already buffered in mpv: instant. It is entry 1 even if mpv has just
                    // moved to it by itself. Recorded now, so a second skip right behind
                    // this one goes on from here.
                    let id = *id;
                    let _ = self.mpv.cmd(json!(["playlist-play-index", 1])).await;
                    self.on_started(id).await;
                    return;
                }
            self.start(n);
        } else if self.autoplay || self.radio_cont.is_some() {
            self.advance_after_extend = true;
            self.maybe_extend();
            if !self.extending {
                self.advance_after_extend = false;
            }
        } else if manual {
            self.say("End of the queue");
        }
    }

    /// mpv moved to the appended track on its own (or was told to by `advance`).
    /// Matched by entry id: a song queued twice in a row has the same URL.
    async fn on_started(&mut self, entry: i64) {
        let Some((vid, id)) = self.mpv_next.clone() else { return };
        if id != entry {
            return;
        }
        if let Some(n) = self.next_index()
            && self.vid(n).as_deref() == Some(vid.as_str()) {
                self.index = Some(n);
            }
        self.mpv_next = None;
        self.mpv_cur = Some(entry);
        self.advance_after_extend = false;
        self.epoch += 1;
        self.pepoch += 1;
        self.position = 0.0;
        let _ = self.mpv.cmd(json!(["playlist-remove", 0])).await;
        self.report(vid);
        self.prefetch();
        self.maybe_extend();
        self.publish();
    }

    async fn on_mpv(&mut self, ev: Value) {
        match ev["event"].as_str() {
            Some("property-change") => {
                let d = &ev["data"];
                match ev["name"].as_str() {
                    Some("pause") => self.paused = d.as_bool().unwrap_or(false),
                    // With a system mixer mpv stays at 100; its volume isn't the one shown.
                    Some("volume") if self.mixer.is_none() => self.volume = d.as_f64().unwrap_or(self.volume),
                    Some("duration") => self.duration = d.as_f64().unwrap_or(0.0),
                    _ => return,
                }
                self.publish();
            }
            Some("start-file") => {
                if let Some(id) = ev["playlist_entry_id"].as_i64() {
                    self.on_started(id).await;
                }
            }
            // Only the current entry's end counts: an event may be about one already left.
            Some("end-file") if ev["playlist_entry_id"].as_i64() == self.mpv_cur => match ev["reason"].as_str() {
                Some("eof") if self.mpv_next.is_none() && !self.loading => {
                    // mpv may already be on an entry the queue has dropped since.
                    let _ = self.mpv.cmd(json!(["stop"])).await;
                    self.idle = true;
                    self.advance(false).await;
                }
                Some("error") if !self.loading => {
                    // Usually an expired URL: resolve it again, twice at most.
                    if let Some(i) = self.index {
                        if let Some(v) = self.vid(i) {
                            self.res.forget(&v);
                        }
                        let tries = self.retries + 1;
                        if tries < 3 {
                            self.start(i);
                            self.retries = tries;
                        } else {
                            self.idle = self.mpv_next.is_none();
                            self.say("Playback failed");
                        }
                    }
                }
                _ => {}
            },
            Some("playback-restart") => self.retries = 0,
            Some("mpv-exited") => {
                eprintln!("mpv exited; stopping daemon");
                crate::paths::remove_socket("player");
                std::process::exit(1);
            }
            _ => {}
        }
    }

    async fn on_queue_ready(&mut self, reply: Option<Reply>, res: Result<Loaded, String>, mode: Mode) {
        let resp = match res {
            Err(e) => Response { ok: false, error: Some(e), ..Default::default() },
            Ok(l) => {
                let n = l.items.len();
                let first = l.items.get(l.start).map(|t| t.title.clone()).unwrap_or_default();
                match mode {
                    Mode::Replace => {
                        self.queue = l.items;
                        self.drop_radio();
                        self.radio_cont = l.cont;
                        self.publish_queue();
                        self.start(l.start);
                        Response { ok: true, message: Some(format!("Playing {first}")), ..Default::default() }
                    }
                    Mode::Insert { next } => {
                        // Nothing plays, or a skip past the last track waits for more.
                        let start_now = self.index.is_none() || self.idle || self.advance_after_extend;
                        let at = insert_tracks(&mut self.queue, self.index, l.items, next);
                        self.publish_queue();
                        if start_now {
                            self.start(at);
                        } else {
                            self.invalidate_next().await;
                        }
                        let what = if n == 1 { first } else { format!("{n} tracks") };
                        Response { ok: true, message: Some(if next { format!("{what} will play next") } else { format!("Added {what} to the queue") }), ..Default::default() }
                    }
                }
            }
        };
        if let Some(r) = reply {
            if let Some(m) = &resp.message {
                self.toast = Some(m.clone());
                self.toast_id += 1;
            } else if let Some(e) = &resp.error {
                self.toast = Some(e.clone());
                self.toast_id += 1;
            }
            self.publish();
            let _ = r.send(resp);
        }
    }

    fn state(&self) -> State {
        self.state_tx.borrow().clone()
    }

    fn ok(&self) -> Response {
        Response { ok: true, state: Some(self.state()), ..Default::default() }
    }

    /// Handle a request; returns None when the reply comes later.
    async fn handle(&mut self, req: Request, reply: Reply) -> Option<Reply> {
        let resp = match req {
            Request::Play { endpoint } => {
                let (api, tx) = (self.api.clone(), self.int.clone());
                tokio::spawn(async move {
                    let res = load_next(&api, next_body(&endpoint)).await;
                    let _ = tx.send(Internal::QueueReady { reply: Some(reply), res, mode: Mode::Replace });
                });
                return None;
            }
            Request::Enqueue { endpoint, next } => {
                let (api, tx) = (self.api.clone(), self.int.clone());
                tokio::spawn(async move {
                    let t = endpoint.pointer("/queueAddEndpoint/queueTarget").cloned().unwrap_or_default();
                    let res = async {
                        let r = if let Some(v) = t["videoId"].as_str() {
                            api.get_queue(Some(&[v.to_string()]), None).await
                        } else {
                            api.get_queue(None, t["playlistId"].as_str()).await
                        }
                        .map_err(|e| format!("{e:#}"))?;
                        let items: Vec<Item> = model::items_in(&r).into_iter().filter(|i| i.video_id.is_some()).collect();
                        if items.is_empty() {
                            return Err("nothing to add".to_string());
                        }
                        Ok(Loaded { items, start: 0, cont: None })
                    }
                    .await;
                    let _ = tx.send(Internal::QueueReady { reply: Some(reply), res, mode: Mode::Insert { next } });
                });
                return None;
            }
            Request::Add { items, next } => {
                let items: Vec<Item> = items.into_iter().filter(|i| i.video_id.is_some()).collect();
                self.on_queue_ready(Some(reply), Ok(Loaded { items, start: 0, cont: None }), Mode::Insert { next }).await;
                return None;
            }
            Request::Toggle => {
                if self.index.is_none() && !self.queue.is_empty() {
                    self.start(0);
                } else {
                    let _ = self.mpv.cmd(json!(["cycle", "pause"])).await;
                }
                self.ok()
            }
            Request::Pause | Request::Resume => {
                let _ = self.mpv.set("pause", json!(matches!(req, Request::Pause))).await;
                self.ok()
            }
            Request::Next => {
                self.advance(true).await;
                self.ok()
            }
            Request::Prev => {
                match self.index {
                    Some(i) if self.position < 3.0 && i > 0 => self.start(i - 1),
                    _ => {
                        let _ = self.mpv.cmd(json!(["seek", 0, "absolute"])).await;
                    }
                }
                self.ok()
            }
            Request::Seek { seconds, relative } => {
                let mode = if relative { "relative" } else { "absolute" };
                match self.mpv.cmd(json!(["seek", seconds, mode, "exact"])).await {
                    Ok(_) => {
                        if let Some(p) = self.mpv.get("time-pos").await.and_then(|v| v.as_f64()) {
                            self.position = p;
                        }
                        self.publish();
                        self.ok()
                    }
                    Err(_) => Response { ok: false, error: Some("nothing is playing".into()), ..Default::default() },
                }
            }
            Request::Volume { value, relative } => {
                match self.mixer.clone() {
                    Some(m) => {
                        let v = if relative { self.volume + value } else { value };
                        if let Some(l) = m.set(v).await {
                            self.volume = l.volume;
                            self.muted = l.muted;
                        }
                    }
                    None => {
                        let v = if relative { self.volume + value } else { value }.clamp(0.0, 130.0);
                        let _ = self.mpv.set("volume", json!(v)).await;
                        self.volume = v;
                        self.save();
                    }
                }
                self.publish();
                self.ok()
            }
            Request::Mute => {
                match self.mixer.clone() {
                    Some(m) => {
                        if let Some(l) = m.toggle_mute().await {
                            self.volume = l.volume;
                            self.muted = l.muted;
                        }
                    }
                    None => {
                        self.muted = !self.muted;
                        let _ = self.mpv.set("mute", json!(self.muted)).await;
                    }
                }
                self.publish();
                self.ok()
            }
            Request::Jump { index } => {
                if index < self.queue.len() {
                    self.start(index);
                    self.ok()
                } else {
                    Response { ok: false, error: Some(format!("no queue entry {}", index + 1)), ..Default::default() }
                }
            }
            Request::Remove { index } => self.remove(index).await,
            Request::RemoveVideo { video_id } => match self.queue.iter().position(|t| t.video_id.as_deref() == Some(video_id.as_str())) {
                Some(i) => self.remove(i).await,
                None => Response { ok: false, error: Some("not in the queue".into()), ..Default::default() },
            },
            Request::Move { from, to } => {
                if move_track(&mut self.queue, &mut self.index, from, to) {
                    self.publish_queue();
                    self.invalidate_next().await;
                }
                self.ok()
            }
            Request::Clear => {
                clear_queue(&mut self.queue, &mut self.index);
                self.drop_radio();
                self.publish_queue();
                self.invalidate_next().await;
                self.ok()
            }
            Request::Shuffle => {
                shuffle_upcoming(&mut self.queue, self.index, &mut rand::rng());
                self.publish_queue();
                self.invalidate_next().await;
                self.say("Shuffled the queue");
                self.ok()
            }
            Request::Repeat { mode } => {
                self.repeat = mode.unwrap_or(match self.repeat {
                    Repeat::Off => Repeat::All,
                    Repeat::All => Repeat::One,
                    Repeat::One => Repeat::Off,
                });
                let _ = self.mpv.set("loop-file", json!(if self.repeat == Repeat::One { "inf" } else { "no" })).await;
                self.save();
                self.invalidate_next().await;
                self.publish();
                self.ok()
            }
            Request::Autoplay { on } => {
                self.autoplay = on.unwrap_or(!self.autoplay);
                self.save();
                self.publish();
                self.ok()
            }
            Request::Radio => {
                let Some(vid) = self.index.and_then(|i| self.vid(i)) else {
                    let _ = reply.send(Response { ok: false, error: Some("nothing is playing".into()), ..Default::default() });
                    return None;
                };
                let (api, tx) = (self.api.clone(), self.int.clone());
                tokio::spawn(async move {
                    let res = load_next(&api, json!({ "videoId": vid, "playlistId": format!("RDAMVM{vid}"), "params": "wAEB" })).await;
                    let _ = tx.send(Internal::QueueReady { reply: Some(reply), res, mode: Mode::Replace });
                });
                return None;
            }
            Request::SetLike { video_id, status } => {
                for t in self.queue.iter_mut().filter(|t| t.video_id.as_deref() == Some(video_id.as_str())) {
                    model::set_like(t, &status);
                }
                self.publish_queue();
                self.ok()
            }
            Request::Stop => {
                self.halt().await;
                self.publish();
                self.ok()
            }
            Request::State => self.ok(),
            Request::Queue => Response { ok: true, state: Some(self.state()), queue: Some(self.queue.clone()), ..Default::default() },
            Request::Watch => self.ok(),
            Request::Quit => {
                let _ = reply.send(Response { ok: true, message: Some("Stopped".into()), ..Default::default() });
                let _ = self.mpv.cmd(json!(["quit"])).await;
                crate::paths::remove_socket("player");
                std::process::exit(0);
            }
        };
        let _ = reply.send(resp);
        None
    }

    async fn remove(&mut self, index: usize) -> Response {
        let Some(removed) = remove_track(&mut self.queue, &mut self.index, index) else {
            return Response { ok: false, error: Some(format!("no queue entry {}", index + 1)), ..Default::default() };
        };
        match removed {
            Removed::Current => {
                self.publish_queue();
                self.start(index);
            }
            Removed::Ended => {
                self.halt().await;
                self.publish_queue();
            }
            Removed::Other => {
                self.publish_queue();
                self.invalidate_next().await;
            }
            Removed::Idle => self.publish_queue(),
        }
        self.ok()
    }
}

async fn serve_conn(stream: LocalConn, req_tx: mpsc::UnboundedSender<(Request, Reply)>, mut state_rx: watch::Receiver<State>, mut queue_rx: watch::Receiver<(u64, Arc<Vec<Item>>)>) {
    let (r, mut w) = tokio::io::split(stream);
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = Response { ok: false, error: Some(format!("bad request: {e}")), ..Default::default() };
                let _ = w.write_all(format!("{}\n", serde_json::to_string(&resp).unwrap_or_default()).as_bytes()).await;
                continue;
            }
        };
        let watching = matches!(req, Request::Watch);
        let (tx, rx) = oneshot::channel();
        if req_tx.send((req, tx)).is_err() {
            return;
        }
        let Ok(resp) = rx.await else { return };
        if w.write_all(format!("{}\n", serde_json::to_string(&resp).unwrap_or_default()).as_bytes()).await.is_err() {
            return;
        }
        if watching {
            // Stream state and queue changes until the client goes away.
            let send = |ev: Event| format!("{}\n", serde_json::to_string(&ev).unwrap_or_default());
            let q = queue_rx.borrow_and_update().clone();
            let s = state_rx.borrow_and_update().clone();
            if w.write_all(send(Event::Queue { version: q.0, items: (*q.1).clone() }).as_bytes()).await.is_err() || w.write_all(send(Event::State(s)).as_bytes()).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    r = queue_rx.changed() => {
                        if r.is_err() { return; }
                        let q = queue_rx.borrow_and_update().clone();
                        if w.write_all(send(Event::Queue { version: q.0, items: (*q.1).clone() }).as_bytes()).await.is_err() { return; }
                    }
                    r = state_rx.changed() => {
                        if r.is_err() { return; }
                        let s = state_rx.borrow_and_update().clone();
                        if w.write_all(send(Event::State(s)).as_bytes()).await.is_err() { return; }
                    }
                    l = lines.next_line() => {
                        if !matches!(l, Ok(Some(_))) { return; }
                    }
                }
            }
        }
    }
}

pub async fn run() -> Result<()> {
    if crate::ipc::connect_local("player").await.is_ok() {
        anyhow::bail!("a ytmx daemon is already running");
    }
    // A socket file left by a crashed daemon (Unix) would block binding.
    crate::paths::remove_socket("player");
    let listener = ListenerOptions::new().name(crate::paths::ipc_name("player")?).create_tokio().context("opening the player socket")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(crate::paths::socket_file("player"), std::fs::Permissions::from_mode(0o600));
    }

    let api = Api::new().await?;
    let res = Resolver::new(api.session.as_ref())?;
    let persist: Persist = std::fs::read(persist_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    // Volume is the desktop's when a mixer answers; mpv then stays at 100 so
    // nothing attenuates twice. Otherwise mpv's own volume, remembered here.
    let mixer = crate::sysvol::Mixer::detect().await;
    let start_level = match &mixer {
        Some(m) => m.get().await,
        None => None,
    };
    let (vol_tx, mut vol_rx) = mpsc::unbounded_channel();
    if let Some(m) = &mixer {
        m.watch(vol_tx);
    }
    let mpv = Mpv::spawn(if mixer.is_some() { 100.0 } else { persist.volume }, ev_tx).await?;
    for (i, p) in ["pause", "volume", "duration"].iter().enumerate() {
        mpv.observe(i as u64 + 1, p).await?;
    }
    if persist.repeat == Repeat::One {
        let _ = mpv.set("loop-file", json!("inf")).await;
    }

    let (int_tx, mut int_rx) = mpsc::unbounded_channel();
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<(Request, Reply)>();
    let (state_tx, state_rx) = watch::channel(State::default());
    let (queue_tx, queue_rx) = watch::channel((0u64, Arc::new(Vec::new())));

    let mut p = Player {
        api,
        res,
        mpv,
        int: int_tx,
        queue: Vec::new(),
        index: None,
        qver: 0,
        paused: false,
        loading: false,
        idle: false,
        position: 0.0,
        duration: 0.0,
        volume: start_level.map(|l| l.volume).unwrap_or(persist.volume),
        muted: start_level.is_some_and(|l| l.muted),
        mixer,
        repeat: persist.repeat,
        autoplay: persist.autoplay,
        radio_cont: None,
        radio_id: 0,
        extending: false,
        advance_after_extend: false,
        epoch: 0,
        pepoch: 0,
        mpv_cur: None,
        mpv_next: None,
        failures: 0,
        retries: 0,
        error: None,
        toast: None,
        toast_id: 0,
        state_tx,
        queue_tx,
    };
    p.publish();

    tokio::spawn(async move {
        while let Ok(s) = listener.accept().await {
            tokio::spawn(serve_conn(s, req_tx.clone(), state_rx.clone(), queue_rx.clone()));
        }
    });

    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            Some((req, reply)) = req_rx.recv() => { p.handle(req, reply).await; }
            Some(ev) = ev_rx.recv() => p.on_mpv(ev).await,
            Some(l) = vol_rx.recv() => {
                p.volume = l.volume;
                p.muted = l.muted;
                p.publish();
            }
            Some(m) = int_rx.recv() => match m {
                Internal::Resolved { epoch, video_id, res } => p.on_resolved(epoch, video_id, res).await,
                Internal::Prefetched { pepoch, video_id, res } => p.on_prefetched(pepoch, video_id, res).await,
                Internal::QueueReady { reply, res, mode } => p.on_queue_ready(reply, res, mode).await,
                Internal::Extended { radio_id, res } => p.on_extended(radio_id, res).await,
            },
            _ = tick.tick() => {
                if p.index.is_some() && !p.paused && !p.loading
                    && let Some(pos) = p.mpv.get("time-pos").await.and_then(|v| v.as_f64()) {
                        p.position = pos;
                        p.publish();
                    }
            }
        }
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use rand::SeedableRng;
    use tear_pbt::prelude::*;

    #[derive(Clone, Debug)]
    enum Op {
        /// `ytmx add` / enqueue: `n` new tracks, after the current one or at the end.
        Insert { n: usize, next: bool },
        /// A radio continuation from a small pool, so repeats are common.
        Extend(Vec<usize>),
        Move(usize, usize),
        Remove(usize),
        Jump(usize),
        Clear,
        Shuffle(u64),
        Stop,
        Repeat(bool),
    }

    fn op() -> Gen<Op> {
        let i = || gens::usize_range(0..=4);
        // Adds and index-moving edits dominate, so most runs edit around a playing track.
        gens::frequency([
            (4, gens::tuple((gens::usize_range(1..=3), gens::bool())).map(|(n, next)| Op::Insert { n, next })),
            (2, gens::vec(gens::usize_range(0..=4), 0..=4).map(Op::Extend)),
            (4, gens::tuple((i(), i())).map(|(a, b)| Op::Move(a, b))),
            (2, i().map(Op::Remove)),
            (2, i().map(Op::Jump)),
            (1, gens::constant(Op::Clear)),
            (1, gens::u64_range(0..=u64::MAX).map(Op::Shuffle)),
            (1, gens::constant(Op::Stop)),
            (1, gens::bool().map(Op::Repeat)),
        ])
    }

    fn track(id: String) -> Item {
        Item { title: id.clone(), video_id: Some(id), selected: true, ..Default::default() }
    }

    fn ids(q: &[Item]) -> Vec<String> {
        q.iter().map(|t| t.video_id.clone().unwrap_or_default()).collect()
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    #[tear_pbt::test(runs = 300)]
    fn queue_edits_keep_the_playing_track() {
        property(gens::vec(op(), 1..=12), |cx, ops| {
            let mut queue: Vec<Item> = Vec::new();
            let mut index: Option<usize> = None;
            let mut repeat = Repeat::Off;
            let mut fresh = 0;
            for op in &ops {
                let before = ids(&queue);
                // Indices land in 0..=len: mostly real tracks, sometimes one past the end.
                let fit = |x: usize| x % (before.len() + 1);
                let op = &match op {
                    Op::Move(a, b) => Op::Move(fit(*a), fit(*b)),
                    Op::Remove(a) => Op::Remove(fit(*a)),
                    Op::Jump(a) => Op::Jump(fit(*a)),
                    op => op.clone(),
                };
                let cur = index.map(|i| before[i].clone());
                let mut keeps_current = true;
                match op {
                    Op::Insert { n, next } => {
                        let new: Vec<Item> = (0..*n).map(|k| track(format!("t{}", fresh + k))).collect();
                        fresh += n;
                        let want_at = match (index, next) {
                            (Some(i), true) => i + 1,
                            _ => before.len(),
                        };
                        let at = insert_tracks(&mut queue, index, new, *next);
                        prop_assert_eq!(at, want_at, "{op:?}");
                        // The daemon starts the first added track when nothing plays.
                        if index.is_none() {
                            index = Some(at);
                            keeps_current = false;
                        }
                        prop_assert!(queue[at..at + n].iter().all(|t| !t.selected), "{op:?}: inserted tracks keep `selected`");
                    }
                    Op::Extend(pool) => {
                        let batch: Vec<Item> = pool.iter().map(|k| track(format!("r{k}"))).collect();
                        let added = append_fresh(&mut queue, batch);
                        let after = ids(&queue);
                        prop_assert_eq!(&after[..before.len()], &before[..], "{op:?} changed queued tracks");
                        let tail = &after[before.len()..];
                        prop_assert_eq!(added, !tail.is_empty());
                        for (k, id) in tail.iter().enumerate() {
                            prop_assert!(!before.contains(id) && !tail[..k].contains(id), "{op:?}: radio queued {id} twice: {after:?}");
                        }
                        for k in pool {
                            let id = format!("r{k}");
                            prop_assert!(after.contains(&id), "{op:?}: dropped {id}");
                        }
                    }
                    Op::Move(from, to) => {
                        let moved = move_track(&mut queue, &mut index, *from, *to);
                        prop_assert_eq!(moved, *from < before.len() && *to < before.len() && from != to);
                        prop_assert_eq!(sorted(ids(&queue)), sorted(before.clone()), "{op:?} lost or duplicated tracks");
                        if moved {
                            prop_assert_eq!(&ids(&queue)[*to], &before[*from], "{op:?}");
                        }
                    }
                    Op::Remove(at) => {
                        let r = remove_track(&mut queue, &mut index, *at);
                        prop_assert_eq!(r.is_some(), *at < before.len());
                        prop_assert_eq!(queue.len(), before.len() - r.is_some() as usize);
                        match r {
                            Some(Removed::Current) => {
                                keeps_current = false;
                                prop_assert_eq!(index.map(|i| ids(&queue)[i].clone()), before.get(at + 1).cloned(), "{op:?}: the next track did not take over");
                            }
                            Some(Removed::Ended) => {
                                keeps_current = false;
                                prop_assert_eq!(index, None);
                            }
                            _ => {}
                        }
                    }
                    Op::Jump(j) => {
                        keeps_current = false;
                        if *j < queue.len() {
                            index = Some(*j);
                        }
                    }
                    Op::Clear => {
                        clear_queue(&mut queue, &mut index);
                        prop_assert_eq!(queue.len(), index.map_or(0, |_| 1));
                    }
                    Op::Shuffle(seed) => {
                        shuffle_upcoming(&mut queue, index, &mut rand::rngs::StdRng::seed_from_u64(*seed));
                        let after = ids(&queue);
                        let keep = index.map_or(0, |i| i + 1);
                        prop_assert_eq!(&after[..keep], &before[..keep], "{op:?} moved played tracks");
                        prop_assert_eq!(sorted(after), sorted(before.clone()));
                    }
                    Op::Stop => {
                        keeps_current = false;
                        index = None;
                    }
                    Op::Repeat(all) => repeat = if *all { Repeat::All } else { Repeat::Off },
                }
                prop_assert!(index.is_none_or(|i| i < queue.len()), "after {op:?}: index {index:?} past {} tracks", queue.len());
                if keeps_current {
                    prop_assert_eq!(index.map(|i| ids(&queue)[i].clone()), cur, "{op:?} changed the playing track");
                }
                let n = next_index(index, queue.len(), repeat);
                prop_assert!(n.is_none_or(|n| n < queue.len()));
                match (index, repeat) {
                    (Some(i), _) if i + 1 < queue.len() => prop_assert_eq!(n, Some(i + 1)),
                    (Some(_), Repeat::All) => prop_assert_eq!(n, Some(0)),
                    _ => prop_assert_eq!(n, None),
                }
            }
            cx.collect(format!("{} tracks at end", queue.len().min(5)));
        })
        .example(vec![Op::Extend(vec![0, 0])])
        .check();
    }
}

/// The real `Player` against a scripted mpv.
#[cfg(test)]
mod player_tests {
    use super::*;
    use interprocess::local_socket::GenericFilePath;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// mpv's playlist, reacting to the daemon's commands as mpv 0.41 does.
    #[derive(Default)]
    struct FakeMpv {
        list: Vec<(i64, String)>,
        cur: Option<usize>,
        last_id: i64,
        events: VecDeque<Value>,
    }

    impl FakeMpv {
        fn playing(&self) -> Option<String> {
            self.cur.map(|i| self.list[i].1.clone())
        }

        fn end(&mut self, reason: &str) {
            if let Some(i) = self.cur.take() {
                self.events.push_back(json!({ "event": "end-file", "reason": reason, "playlist_entry_id": self.list[i].0 }));
            }
        }

        fn play(&mut self, i: usize) {
            if let Some((id, _)) = self.list.get(i) {
                self.events.push_back(json!({ "event": "start-file", "playlist_entry_id": id }));
                self.cur = Some(i);
            }
        }

        /// The current track plays to its end.
        fn finish(&mut self) {
            if let Some(i) = self.cur {
                self.end("eof");
                self.play(i + 1);
            }
        }

        fn command(&mut self, c: &Value) -> Value {
            if c["name"] == "loadfile" {
                self.last_id += 1;
                let entry = (self.last_id, c["url"].as_str().expect("url").rsplit('/').next().expect("id").to_string());
                if c["flags"] == "replace" {
                    self.end("stop");
                    self.list = vec![entry];
                    self.play(0);
                } else {
                    self.list.push(entry);
                    if c["flags"] == "append-play" && self.cur.is_none() {
                        self.play(self.list.len() - 1);
                    }
                }
                return json!({ "playlist_entry_id": self.last_id });
            }
            match c[0].as_str() {
                Some("playlist-play-index") => {
                    self.end("stop");
                    self.play(c[1].as_u64().expect("index") as usize);
                }
                Some("playlist-clear") => {
                    let cur = self.cur.map(|i| self.list[i].clone());
                    self.cur = cur.as_ref().map(|_| 0);
                    self.list = cur.into_iter().collect();
                }
                Some("playlist-remove") => {
                    self.list.remove(0);
                    self.cur = self.cur.map(|i| i - 1);
                }
                Some("stop") => {
                    self.end("stop");
                    self.list.clear();
                }
                _ => {}
            }
            Value::Null
        }
    }

    struct Rig {
        p: Player,
        int: mpsc::UnboundedReceiver<Internal>,
        mpv: Arc<Mutex<FakeMpv>>,
    }

    fn tracks(ids: &[&str]) -> Vec<Item> {
        ids.iter().map(|id| Item { title: id.to_string(), video_id: Some(id.to_string()), ..Default::default() }).collect()
    }

    impl Rig {
        async fn new(autoplay: bool) -> Rig {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("ytmx-test-{}-{n}", std::process::id()));
            let name = || path.clone().to_fs_name::<GenericFilePath>().expect("socket name");
            let listener = ListenerOptions::new().name(name()).create_tokio().expect("listener");
            let mpv: Arc<Mutex<FakeMpv>> = Arc::default();
            let fake = mpv.clone();
            tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(listener.accept().await.expect("accept"));
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let v: Value = serde_json::from_str(&line).expect("JSON");
                    let data = fake.lock().unwrap().command(&v["command"]);
                    let _ = w.write_all(format!("{}\n", json!({ "request_id": v["request_id"], "error": "success", "data": data })).as_bytes()).await;
                }
            });
            let conn = LocalConn::connect(name()).await.expect("connect");
            let (tx, int) = mpsc::unbounded_channel();
            let p = Player {
                api: Api::offline(),
                res: Resolver::stub(),
                mpv: Mpv::fake(conn),
                int: tx,
                queue: Vec::new(),
                index: None,
                qver: 0,
                paused: false,
                loading: false,
                idle: false,
                position: 0.0,
                duration: 0.0,
                volume: 50.0,
                muted: false,
                mixer: None,
                repeat: Repeat::Off,
                autoplay,
                radio_cont: None,
                radio_id: 0,
                extending: false,
                advance_after_extend: false,
                epoch: 0,
                pepoch: 0,
                mpv_cur: None,
                mpv_next: None,
                failures: 0,
                retries: 0,
                error: None,
                toast: None,
                toast_id: 0,
                state_tx: watch::channel(State::default()).0,
                queue_tx: watch::channel((0, Arc::new(Vec::new()))).0,
            };
            Rig { p, int, mpv }
        }

        async fn request(&mut self, r: Request) {
            self.p.handle(r, oneshot::channel().0).await;
        }

        async fn add(&mut self, ids: &[&str], next: bool) {
            ids.iter().for_each(|id| self.p.res.put(id));
            self.request(Request::Add { items: tracks(ids), next }).await;
        }

        /// Deliver mpv events and resolved streams until nothing is outstanding.
        async fn settle(&mut self) {
            loop {
                for _ in 0..12 {
                    tokio::task::yield_now().await;
                }
                let ev = self.mpv.lock().unwrap().events.pop_front();
                if let Some(ev) = ev {
                    self.p.on_mpv(ev).await;
                    continue;
                }
                match self.int.try_recv() {
                    Ok(Internal::Resolved { epoch, video_id, res }) => self.p.on_resolved(epoch, video_id, res).await,
                    Ok(Internal::Prefetched { pepoch, video_id, res }) => self.p.on_prefetched(pepoch, video_id, res).await,
                    // Radio requests fail offline; tests answer them themselves.
                    Ok(_) => {}
                    Err(_) => return,
                }
            }
        }

        async fn finish(&mut self) {
            self.mpv.lock().unwrap().finish();
            self.settle().await;
        }

        fn heard(&self) -> Option<String> {
            self.mpv.lock().unwrap().playing()
        }

        fn shown(&self) -> Option<String> {
            self.p.index.and_then(|i| self.p.vid(i))
        }
    }

    #[tokio::test]
    async fn a_song_queued_twice_in_a_row_does_not_stall_the_queue() {
        let mut r = Rig::new(false).await;
        r.add(&["a", "a", "b"], false).await;
        r.settle().await;
        r.finish().await;
        assert_eq!((r.heard().as_deref(), r.p.index), (Some("a"), Some(1)));
        r.finish().await;
        assert_eq!((r.heard().as_deref(), r.p.index), (Some("b"), Some(2)));
    }

    #[tokio::test]
    async fn a_broken_stream_is_retried_twice() {
        let mut r = Rig::new(false).await;
        r.add(&["a"], false).await;
        r.settle().await;
        let first = r.p.epoch;
        for _ in 0..10 {
            let entry = r.mpv.lock().unwrap().last_id;
            r.p.on_mpv(json!({ "event": "end-file", "reason": "error", "playlist_entry_id": entry })).await;
            // yt-dlp keeps finding a URL; mpv keeps failing to open it.
            r.p.res.put("a");
            r.settle().await;
        }
        assert_eq!(r.p.epoch - first, 2);
        assert_eq!(r.p.toast.as_deref(), Some("Playback failed"));
    }

    #[tokio::test]
    async fn a_song_removed_while_loading_does_not_play() {
        let mut r = Rig::new(false).await;
        r.add(&["a"], false).await;
        r.request(Request::Remove { index: 0 }).await;
        r.settle().await;
        assert_eq!((r.heard(), r.shown(), r.p.loading), (None, None, false));
    }

    #[tokio::test]
    async fn a_song_added_after_the_queue_ended_starts() {
        for next in [false, true] {
            let mut r = Rig::new(false).await;
            r.add(&["a"], false).await;
            r.settle().await;
            r.finish().await;
            assert_eq!(r.heard(), None);
            r.add(&["b"], next).await;
            r.settle().await;
            assert_eq!((r.heard().as_deref(), r.shown().as_deref()), (Some("b"), Some("b")));
        }
    }

    #[tokio::test]
    async fn two_nexts_at_once_skip_two_songs() {
        let mut r = Rig::new(false).await;
        r.add(&["a", "b", "c"], false).await;
        r.settle().await;
        r.request(Request::Next).await;
        r.request(Request::Next).await;
        r.settle().await;
        assert_eq!((r.heard().as_deref(), r.shown().as_deref()), (Some("c"), Some("c")));
    }

    #[derive(Clone, Debug)]
    enum Op {
        Add { n: usize, next: bool },
        Remove(usize),
        Move(usize, usize),
        Jump(usize),
        Clear,
        Shuffle,
        Stop,
        Next,
        Prev,
        /// The song ends by itself.
        Finish,
        Repeat(Repeat),
    }

    fn op() -> tear_pbt::prelude::Gen<Op> {
        use tear_pbt::prelude::*;
        let i = || gens::usize_range(0..=3);
        gens::frequency([
            (4, gens::tuple((gens::usize_range(1..=3), gens::bool())).map(|(n, next)| Op::Add { n, next })),
            (3, i().map(Op::Remove)),
            (2, gens::tuple((i(), i())).map(|(a, b)| Op::Move(a, b))),
            (2, i().map(Op::Jump)),
            (1, gens::constant(Op::Clear)),
            (1, gens::constant(Op::Shuffle)),
            (1, gens::constant(Op::Stop)),
            (3, gens::constant(Op::Next)),
            (1, gens::constant(Op::Prev)),
            (3, gens::constant(Op::Finish)),
            (1, gens::constant_from([Repeat::Off, Repeat::All, Repeat::One]).map(Op::Repeat)),
        ])
    }

    /// Whatever overlaps, once things are quiet mpv plays the track ytmx shows.
    #[tear_pbt::test(runs = 300)]
    fn mpv_plays_the_track_shown() {
        use tear_pbt::prelude::*;
        // The flag: wait for everything to settle before the next request.
        property(gens::vec(gens::tuple((op(), gens::bool())), 1..=12), |_cx, ops| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(async {
                let mut r = Rig::new(false).await;
                let mut fresh = 0;
                for (op, settle) in &ops {
                    match *op {
                        Op::Add { n, next } => {
                            let ids: Vec<String> = (fresh..fresh + n).map(|k| format!("t{k}")).collect();
                            fresh += n;
                            r.add(&ids.iter().map(String::as_str).collect::<Vec<_>>(), next).await;
                        }
                        Op::Remove(index) => r.request(Request::Remove { index }).await,
                        Op::Move(from, to) => r.request(Request::Move { from, to }).await,
                        Op::Jump(index) => r.request(Request::Jump { index }).await,
                        Op::Clear => r.request(Request::Clear).await,
                        Op::Shuffle => r.request(Request::Shuffle).await,
                        Op::Stop => r.request(Request::Stop).await,
                        Op::Next => r.request(Request::Next).await,
                        Op::Prev => r.request(Request::Prev).await,
                        Op::Finish => r.mpv.lock().unwrap().finish(),
                        Op::Repeat(mode) => {
                            // Not through a request: that would save the user's settings.
                            r.p.repeat = mode;
                            r.p.invalidate_next().await;
                        }
                    }
                    if *settle {
                        r.settle().await;
                        prop_assert!(!r.p.loading, "after {op:?}: still loading");
                        match r.heard() {
                            Some(heard) => prop_assert_eq!(Some(heard), r.shown(), "after {op:?}: mpv plays the left, ytmx shows the right"),
                            None => prop_assert!(r.p.index.is_none() || r.p.idle, "after {op:?}: silent on {:?}", r.shown()),
                        }
                    }
                }
            });
        })
        // mpv moves on by itself, and the queue is cleared before it says so.
        .example(vec![(Op::Add { n: 2, next: false }, true), (Op::Finish, false), (Op::Clear, true)])
        .check();
    }

    /// What a radio request answers.
    fn radio(ids: &[&str]) -> Result<Loaded, String> {
        Ok(Loaded { items: tracks(ids), start: 0, cont: Some("more".into()) })
    }

    #[tokio::test]
    async fn a_radio_answer_for_a_replaced_queue_is_dropped() {
        let mut r = Rig::new(true).await;
        r.add(&["a"], false).await;
        r.settle().await;
        assert!(r.p.extending);
        let old = r.p.radio_id;
        r.p.res.put("b");
        r.p.on_queue_ready(None, Ok(Loaded { items: tracks(&["b"]), start: 0, cont: None }), Mode::Replace).await;
        r.settle().await;
        r.p.on_extended(old, radio(&["from-a"])).await;
        assert_eq!(r.p.queue.len(), 1);
        assert!(r.p.extending, "b's own radio request is still open");
        r.p.on_extended(r.p.radio_id, radio(&["from-b"])).await;
        assert_eq!(r.p.vid(1).as_deref(), Some("from-b"));
    }

    #[tokio::test]
    async fn a_next_waiting_for_radio_does_not_skip_a_later_song() {
        let mut r = Rig::new(true).await;
        r.add(&["a"], false).await;
        r.settle().await;
        r.request(Request::Next).await;
        // The added song is what next was waiting for.
        r.add(&["b"], false).await;
        r.settle().await;
        assert_eq!(r.heard().as_deref(), Some("b"));
        r.p.on_extended(r.p.radio_id, radio(&["c"])).await;
        r.settle().await;
        assert_eq!((r.heard().as_deref(), r.shown().as_deref()), (Some("b"), Some("b")));
    }

    #[tokio::test]
    async fn a_next_answered_by_an_empty_radio_is_spent() {
        let mut r = Rig::new(true).await;
        r.add(&["a"], false).await;
        r.settle().await;
        r.request(Request::Next).await;
        r.p.on_extended(r.p.radio_id, radio(&[])).await;
        r.p.res.put("c");
        r.p.on_extended(r.p.radio_id, radio(&["c"])).await;
        r.settle().await;
        assert_eq!(r.heard().as_deref(), Some("a"));
    }
}
