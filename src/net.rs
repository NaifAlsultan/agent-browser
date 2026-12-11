//! A tab's network-quiet signal for the snapshot's settle (`Cdp::network_quiet`), as browse's extension gives it: from
//! each main-frame commit, for 5 s or until the settle says it's done, count the requests a page waits on before it
//! shows content. A waiter sleeps until the earliest moment the tab can be quiet and is woken by finished requests and
//! commits, never by a polling tick.
//!
//! Unlike the extension's listeners, Network stays enabled for the tab's whole life (on it and its out-of-process
//! iframes, buffering no bodies): enabled once a navigation has started, Chrome doesn't report the new document's own
//! requests. The pipe's reader hands every event of the tab to `NetWatch` first, and Network events go on to the tab's
//! stream only while a `network` capture listens there.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use browse_cdp::CdpEvent;
use browse_core::{NetQuiet, NetQuietDisarm};
use serde_json::{Value, json};
use tokio::sync::watch;

/// How long after a main-frame commit a tab's requests are counted.
const ARM: Duration = Duration::from_secs(5);
/// Requests in flight longer than this (long polls, streams, beacons) no longer keep the tab busy.
const STALE: Duration = Duration::from_secs(1);
/// What a page waits on before it shows content; images, styles, fonts and media don't hold it.
const COUNTED: &[&str] = &["Document", "Script", "XHR", "Fetch", "EventSource", "Other"];

/// Writes a command for a session at once, ahead of any sent after it; the reply isn't awaited.
pub type Post = Arc<dyn Fn(&'static str, Value, &str) + Send + Sync>;

struct Activity {
    inflight: HashMap<String, Instant>,
    /// When a counted request last started or finished, or the document committed.
    last: Instant,
}

impl Activity {
    fn started(&mut self, id: String, kind: &str, now: Instant) {
        if COUNTED.contains(&kind) {
            self.inflight.insert(id, now);
            self.last = now;
        }
    }

    /// Whether it was counted: only then can a waiter be quiet sooner.
    fn finished(&mut self, id: &str, now: Instant) -> bool {
        if self.inflight.remove(id).is_none() {
            return false;
        }
        self.last = now;
        true
    }

    /// A new document: the old one's requests no longer count.
    fn committed(&mut self, now: Instant) {
        self.inflight.clear();
        self.last = now;
    }

    /// The tab's state at `now` for a `quiet` window, and the earliest moment it can be quiet if nothing else happens.
    fn status(&mut self, now: Instant, quiet: Duration) -> (NetQuiet, Instant) {
        self.inflight.retain(|_, started| now.saturating_duration_since(*started) < STALE * 30);
        let young = self.inflight.values().filter(|started| now.saturating_duration_since(**started) < STALE);
        let (count, youngest) = young.fold((0u32, None::<Instant>), |(count, youngest), started| (count + 1, youngest.max(Some(*started))));
        let since_last = now.saturating_duration_since(self.last);
        let mut next = self.last + quiet;
        if let Some(youngest) = youngest {
            next = next.max(youngest + STALE);
        }
        (NetQuiet { quiet: count == 0 && since_last >= quiet, inflight: count, since_last }, next)
    }
}

struct State {
    activity: Activity,
    /// Requests are counted until then: ARM after the main frame's commit, unless the settle said it's done first.
    armed_until: Option<Instant>,
    /// A `network` capture enabled Network itself and reads its events from the tab's stream.
    capturing: bool,
}

pub struct NetWatch {
    post: Post,
    /// The tab's own session, known once it's attached.
    session: OnceLock<String>,
    state: Mutex<State>,
    wake: watch::Sender<u64>,
}

impl NetWatch {
    pub fn new(post: Post) -> Arc<NetWatch> {
        Arc::new(NetWatch {
            post,
            session: OnceLock::new(),
            state: Mutex::new(State { activity: Activity { inflight: HashMap::new(), last: Instant::now() }, armed_until: None, capturing: false }),
            wake: watch::channel(0).0,
        })
    }

    /// The tab is attached on `session`: enable Network there before anything else is sent to it.
    pub fn attached(&self, session: &str) {
        let _ = self.session.set(session.to_string());
        self.enable(session);
    }

    fn enable(&self, session: &str) {
        (self.post)("Network.enable", json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0, "maxPostDataSize": 0 }), session);
    }

    /// A `network` capture enabled Network with its own settings (bodies buffered) and listens on the tab's stream.
    pub fn capture_started(&self) {
        self.state.lock().unwrap().capturing = true;
    }

    /// A `network` capture asked to disable Network: it stops listening, and Network goes back to buffering nothing.
    pub fn capture_ended(&self) {
        self.state.lock().unwrap().capturing = false;
        if let Some(session) = self.session.get() {
            self.enable(session);
        }
    }

    /// Reads one of the tab's events, on the pipe's reader thread. Whether the tab's stream gets it too.
    pub fn seen(&self, event: &CdpEvent) -> bool {
        let params = &event.params;
        let child = event.session_id.as_deref();
        let now = Instant::now();
        match event.method.as_str() {
            "Page.frameNavigated" if child.is_none() && params["frame"].get("parentId").is_none() => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.activity.committed(now);
                    st.armed_until = Some(now + ARM);
                }
                self.notify();
            }
            "Target.attachedToTarget" if params["targetInfo"]["type"] == "iframe" => {
                self.enable(params["sessionId"].as_str().unwrap_or_default());
            }
            method if method.starts_with("Network.") => {
                let (counted, capturing) = {
                    let mut st = self.state.lock().unwrap();
                    let armed = st.armed_until.is_some_and(|until| now < until);
                    let counted = match method {
                        "Network.requestWillBeSent" if armed => {
                            st.activity.started(key(child, params), params["type"].as_str().unwrap_or("Other"), now);
                            false
                        }
                        "Network.loadingFinished" | "Network.loadingFailed" if armed => st.activity.finished(&key(child, params), now),
                        _ => false,
                    };
                    (counted, st.capturing)
                };
                if counted {
                    self.notify();
                }
                return capturing;
            }
            _ => {}
        }
        true
    }

    fn notify(&self) {
        self.wake.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Waits up to `max` for the tab to be quiet for `quiet` (`TabDriver::network_quiet`). None when its requests aren't
    /// counted: no document committed in the last 5 s, or the settle already finished with it.
    pub async fn quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> Option<NetQuiet> {
        let deadline = Instant::now() + max;
        let mut wake = self.wake.subscribe();
        let answer = loop {
            wake.mark_unchanged();
            let (answer, next) = {
                let mut st = self.state.lock().unwrap();
                let now = Instant::now();
                let until = st.armed_until.filter(|until| now < *until)?;
                let (answer, next) = st.activity.status(now, quiet);
                (answer, next.min(until))
            };
            if answer.quiet || Instant::now() >= deadline {
                break answer;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next.min(deadline).into()) => {}
                _ = wake.changed() => {}
            }
        };
        crate::debug!("net.quiet", quiet = answer.quiet, inflight = answer.inflight, since_ms = answer.since_last.as_millis());
        let done = match disarm {
            NetQuietDisarm::Never => false,
            NetQuietDisarm::IfIdle => answer.inflight == 0,
            NetQuietDisarm::Always => true,
        };
        if done {
            self.state.lock().unwrap().armed_until = None;
        }
        Some(answer)
    }
}

/// A request's id, which only one session's renderer guarantees unique.
fn key(session: Option<&str>, params: &Value) -> String {
    format!("{}/{}", session.unwrap_or_default(), params["requestId"].as_str().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const NOW: Duration = Duration::ZERO;

    fn activity(last: Instant) -> Activity {
        Activity { inflight: HashMap::new(), last }
    }

    #[test]
    fn quiet_after_the_window_with_nothing_counted_in_flight() {
        let t0 = Instant::now();
        let mut net = activity(t0);
        net.started("a".into(), "Fetch", t0);
        net.started("img".into(), "Image", t0 + 10 * MS);
        let (answer, next) = net.status(t0 + 50 * MS, 120 * MS);
        assert_eq!((answer.quiet, answer.inflight, answer.since_last), (false, 1, 50 * MS));
        assert_eq!(next, t0 + STALE);
        assert!(net.finished("a", t0 + 100 * MS));
        assert!(!net.finished("img", t0 + 110 * MS));
        let (answer, next) = net.status(t0 + 150 * MS, 120 * MS);
        assert_eq!((answer.quiet, answer.inflight), (false, 0));
        assert_eq!(next, t0 + 220 * MS);
        assert!(net.status(t0 + 220 * MS, 120 * MS).0.quiet);
    }

    #[test]
    fn requests_older_than_a_second_are_ignored_and_a_commit_forgets_the_old_ones() {
        let t0 = Instant::now();
        let mut net = activity(t0);
        net.started("poll".into(), "XHR", t0);
        assert_eq!(net.status(t0 + 999 * MS, 120 * MS).0.inflight, 1);
        assert!(net.status(t0 + STALE, 120 * MS).0.quiet);
        net.started("script".into(), "Script", t0 + STALE);
        net.committed(t0 + STALE + 10 * MS);
        let (answer, next) = net.status(t0 + STALE + 20 * MS, 120 * MS);
        assert_eq!((answer.quiet, answer.inflight), (false, 0));
        assert_eq!(next, t0 + STALE + 130 * MS);
    }

    fn event(method: &str, params: Value, session: Option<&str>) -> CdpEvent {
        CdpEvent { method: method.into(), params, session_id: session.map(str::to_string) }
    }

    fn watch() -> (Arc<NetWatch>, Arc<Mutex<Vec<String>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = sent.clone();
        let post: Post = Arc::new(move |method, params, session| log.lock().unwrap().push(format!("{method} {session} {params}")));
        let watch = NetWatch::new(post);
        watch.attached("S");
        (watch, sent)
    }

    fn commit(watch: &NetWatch) {
        assert!(watch.seen(&event("Page.frameNavigated", json!({ "frame": { "id": "T" } }), None)));
    }

    const ENABLE: &str = r#"{"maxTotalBufferSize":0,"maxResourceBufferSize":0,"maxPostDataSize":0}"#;

    #[tokio::test]
    async fn counts_from_a_commit_and_wakes_when_the_last_request_finishes() {
        let (watch, sent) = watch();
        assert_eq!(*sent.lock().unwrap(), [format!("Network.enable S {ENABLE}")], "enabled before the first navigation");
        assert!(watch.quiet(120 * MS, 120 * MS, NetQuietDisarm::Never).await.is_none(), "nothing committed yet");
        commit(&watch);
        assert!(!watch.seen(&event("Network.requestWillBeSent", json!({ "requestId": "1", "type": "Fetch" }), None)));
        watch.seen(&event("Network.requestWillBeSent", json!({ "requestId": "2", "type": "Image" }), None));
        let busy = watch.quiet(50 * MS, 80 * MS, NetQuietDisarm::Never).await.unwrap();
        assert_eq!((busy.quiet, busy.inflight), (false, 1));

        let waiting = tokio::spawn({
            let watch = watch.clone();
            async move { watch.quiet(50 * MS, Duration::from_secs(3), NetQuietDisarm::IfIdle).await }
        });
        tokio::time::sleep(30 * MS).await;
        let started = Instant::now();
        watch.seen(&event("Network.loadingFinished", json!({ "requestId": "1" }), None));
        let answer = waiting.await.unwrap().unwrap();
        assert!(answer.quiet && answer.inflight == 0, "{answer:?}");
        assert!(started.elapsed() < 500 * MS, "woken by the finish, not the 1 s staleness");
        assert!(watch.quiet(NOW, NOW, NetQuietDisarm::Never).await.is_none(), "an idle answer disarms");
        assert_eq!(sent.lock().unwrap().len(), 1, "Network stays enabled");
    }

    #[tokio::test]
    async fn covers_iframes_and_stays_armed_while_busy_unless_told_to_stop() {
        let (watch, sent) = watch();
        watch.seen(&event("Target.attachedToTarget", json!({ "sessionId": "C1", "targetInfo": { "type": "iframe" } }), None));
        watch.seen(&event("Target.attachedToTarget", json!({ "sessionId": "W1", "targetInfo": { "type": "worker" } }), None));
        watch.seen(&event("Target.attachedToTarget", json!({ "sessionId": "C2", "targetInfo": { "type": "iframe" } }), Some("C1")));
        let sessions: Vec<String> = sent.lock().unwrap().iter().map(|line| line.split(' ').nth(1).unwrap().to_string()).collect();
        assert_eq!(sessions, ["S", "C1", "C2"]);
        commit(&watch);
        watch.seen(&event("Network.requestWillBeSent", json!({ "requestId": "1", "type": "Script" }), Some("C2")));
        watch.seen(&event("Network.loadingFinished", json!({ "requestId": "1" }), None));
        let busy = watch.quiet(NOW, NOW, NetQuietDisarm::IfIdle).await.unwrap();
        assert_eq!(busy.inflight, 1, "the same id on another session is another request");
        assert!(watch.quiet(NOW, NOW, NetQuietDisarm::Always).await.is_some(), "a busy answer doesn't disarm on IfIdle");
        assert!(watch.quiet(NOW, NOW, NetQuietDisarm::Never).await.is_none());
        commit(&watch);
        assert_eq!(watch.quiet(NOW, NOW, NetQuietDisarm::Never).await.unwrap().inflight, 0, "the next document counts afresh");
    }

    #[tokio::test]
    async fn stops_counting_five_seconds_after_the_commit() {
        let (watch, _) = watch();
        commit(&watch);
        watch.state.lock().unwrap().armed_until = Some(Instant::now() + 20 * MS);
        assert!(watch.quiet(NOW, NOW, NetQuietDisarm::Never).await.is_some());
        tokio::time::sleep(30 * MS).await;
        assert!(watch.quiet(NOW, NOW, NetQuietDisarm::Never).await.is_none());
    }

    #[tokio::test]
    async fn a_capture_gets_network_events_and_leaves_network_enabled_when_it_ends() {
        let (watch, sent) = watch();
        let request = event("Network.requestWillBeSent", json!({ "requestId": "1", "type": "Fetch" }), None);
        assert!(!watch.seen(&request), "kept off the tab's stream");
        assert!(watch.seen(&event("Page.loadEventFired", json!({}), None)));
        watch.capture_started();
        assert!(watch.seen(&request), "a capture reads them there");
        watch.capture_ended();
        assert!(!watch.seen(&request));
        assert_eq!(*sent.lock().unwrap(), [format!("Network.enable S {ENABLE}"), format!("Network.enable S {ENABLE}")]);
    }
}
