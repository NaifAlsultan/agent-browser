//! A tab's network-quiet signal for the snapshot's settle (`Cdp::network_quiet`), as browse's extension gives it: from
//! each main-frame commit, for 5 s or until the settle says it's done, count the requests a page waits on before it
//! shows content. A waiter sleeps until the earliest moment the tab can be quiet and is woken by finished requests and
//! commits, never by a polling tick.
//!
//! Unlike the extension's listeners, Network stays enabled for the tab's whole life (on it and its out-of-process
//! iframes, buffering no bodies): enabled once a navigation has started, Chrome doesn't report the new document's own
//! requests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use browse_cdp::CdpEvent;
use browse_core::{NetQuiet, NetQuietDisarm, TabId};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

/// How long after a main-frame commit a tab's requests are counted.
const ARM: Duration = Duration::from_secs(5);
/// Requests in flight longer than this (long polls, streams, beacons) no longer keep the tab busy.
const STALE: Duration = Duration::from_secs(1);
/// What a page waits on before it shows content; images, styles, fonts and media don't hold it.
const COUNTED: &[&str] = &["Document", "Script", "XHR", "Fetch", "EventSource", "Other"];

/// Writes a command for a session at once, ahead of any sent after it; the reply isn't awaited.
pub type Post = Arc<dyn Fn(&'static str, Value, &str) + Send + Sync>;

fn enable(post: &Post, session: &str) {
    post("Network.enable", json!({ "maxTotalBufferSize": 0, "maxResourceBufferSize": 0, "maxPostDataSize": 0 }), session);
}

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
    /// Requests are counted: the main frame committed under ARM ago, and the settle hasn't said it's done.
    armed: bool,
    /// Bumped by each commit, so an older window's expiry leaves a newer one alone.
    commits: u64,
}

pub struct NetWatch {
    tab: TabId,
    post: Post,
    state: Mutex<State>,
    wake: watch::Sender<u64>,
}

impl NetWatch {
    /// Enables Network on the tab's `session` before anything else is sent to it.
    pub fn new(tab: TabId, session: &str, post: Post) -> Arc<NetWatch> {
        enable(&post, session);
        Arc::new(NetWatch {
            tab,
            post,
            state: Mutex::new(State { activity: Activity { inflight: HashMap::new(), last: Instant::now() }, armed: false, commits: 0 }),
            wake: watch::channel(0).0,
        })
    }

    /// Follows the tab's events until its stream closes.
    pub async fn follow(self: Arc<Self>, mut events: broadcast::Receiver<CdpEvent>) {
        loop {
            match events.recv().await {
                Ok(event) => self.handle(&event),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
        self.disarm();
    }

    fn handle(self: &Arc<Self>, event: &CdpEvent) {
        let params = &event.params;
        let child = event.session_id.as_deref();
        match event.method.as_str() {
            "Page.frameNavigated" if child.is_none() && params["frame"].get("parentId").is_none() => self.arm(),
            "Target.attachedToTarget" if params["targetInfo"]["type"] == "iframe" => {
                enable(&self.post, params["sessionId"].as_str().unwrap_or_default());
            }
            "Network.requestWillBeSent" => {
                let mut st = self.state.lock().unwrap();
                if st.armed {
                    let kind = params["type"].as_str().unwrap_or("Other");
                    st.activity.started(key(child, params), kind, Instant::now());
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                let counted = {
                    let mut st = self.state.lock().unwrap();
                    st.armed && st.activity.finished(&key(child, params), Instant::now())
                };
                if counted {
                    self.notify();
                }
            }
            _ => {}
        }
    }

    fn notify(&self) {
        self.wake.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The main frame committed: count the new document's requests for the next ARM.
    fn arm(self: &Arc<Self>) {
        let commit = {
            let mut st = self.state.lock().unwrap();
            st.activity.committed(Instant::now());
            st.armed = true;
            st.commits += 1;
            st.commits
        };
        self.notify();
        let watch = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(ARM).await;
            if let Some(watch) = watch.upgrade()
                && watch.state.lock().unwrap().commits == commit
            {
                watch.disarm();
            }
        });
    }

    fn disarm(&self) {
        self.state.lock().unwrap().armed = false;
        self.notify();
    }

    /// Waits up to `max` for the tab to be quiet for `quiet` (`TabDriver::network_quiet`). None when its requests aren't
    /// counted: no document committed in the last 5 s, the settle already finished with it, or the tab closed.
    pub async fn quiet(&self, quiet: Duration, max: Duration, disarm: NetQuietDisarm) -> Option<NetQuiet> {
        let deadline = Instant::now() + max;
        let mut wake = self.wake.subscribe();
        let answer = loop {
            wake.mark_unchanged();
            let (answer, next) = {
                let mut st = self.state.lock().unwrap();
                if !st.armed {
                    return None;
                }
                st.activity.status(Instant::now(), quiet)
            };
            if answer.quiet || Instant::now() >= deadline {
                break answer;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next.min(deadline).into()) => {}
                _ = wake.changed() => {}
            }
        };
        crate::debug!("net.quiet", tab = self.tab, quiet = answer.quiet, inflight = answer.inflight, since_ms = answer.since_last.as_millis());
        let done = match disarm {
            NetQuietDisarm::Never => false,
            NetQuietDisarm::IfIdle => answer.inflight == 0,
            NetQuietDisarm::Always => true,
        };
        if done {
            self.disarm();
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
        let post: Post = Arc::new(move |method, _, session| log.lock().unwrap().push(format!("{method} {session}")));
        (NetWatch::new(1, "S", post), sent)
    }

    fn commit(watch: &Arc<NetWatch>) {
        watch.handle(&event("Page.frameNavigated", json!({ "frame": { "id": "T" } }), None));
    }

    #[tokio::test]
    async fn counts_from_a_commit_and_wakes_when_the_last_request_finishes() {
        let (watch, sent) = watch();
        assert_eq!(*sent.lock().unwrap(), ["Network.enable S"], "enabled before the first navigation");
        assert!(watch.quiet(120 * MS, 120 * MS, NetQuietDisarm::Never).await.is_none(), "nothing committed yet");
        commit(&watch);
        watch.handle(&event("Network.requestWillBeSent", json!({ "requestId": "1", "type": "Fetch" }), None));
        watch.handle(&event("Network.requestWillBeSent", json!({ "requestId": "2", "type": "Image" }), None));
        let busy = watch.quiet(50 * MS, 80 * MS, NetQuietDisarm::Never).await.unwrap();
        assert_eq!((busy.quiet, busy.inflight), (false, 1));

        let waiting = tokio::spawn({
            let watch = watch.clone();
            async move { watch.quiet(50 * MS, Duration::from_secs(3), NetQuietDisarm::IfIdle).await }
        });
        tokio::time::sleep(30 * MS).await;
        let started = Instant::now();
        watch.handle(&event("Network.loadingFinished", json!({ "requestId": "1" }), None));
        let answer = waiting.await.unwrap().unwrap();
        assert!(answer.quiet && answer.inflight == 0, "{answer:?}");
        assert!(started.elapsed() < 500 * MS, "woken by the finish, not the 1 s staleness");
        assert!(watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Never).await.is_none(), "an idle answer disarms");
        assert_eq!(sent.lock().unwrap().len(), 1, "Network stays enabled");
    }

    #[tokio::test]
    async fn covers_iframes_and_stays_armed_while_busy_unless_told_to_stop() {
        let (watch, sent) = watch();
        watch.handle(&event("Target.attachedToTarget", json!({ "sessionId": "C1", "targetInfo": { "type": "iframe" } }), None));
        watch.handle(&event("Target.attachedToTarget", json!({ "sessionId": "W1", "targetInfo": { "type": "worker" } }), None));
        watch.handle(&event("Target.attachedToTarget", json!({ "sessionId": "C2", "targetInfo": { "type": "iframe" } }), Some("C1")));
        assert_eq!(*sent.lock().unwrap(), ["Network.enable S", "Network.enable C1", "Network.enable C2"]);
        commit(&watch);
        watch.handle(&event("Network.requestWillBeSent", json!({ "requestId": "1", "type": "Script" }), Some("C2")));
        watch.handle(&event("Network.loadingFinished", json!({ "requestId": "1" }), None));
        let busy = watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::IfIdle).await.unwrap();
        assert_eq!(busy.inflight, 1, "the same id on another session is another request");
        assert!(watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Always).await.is_some(), "a busy answer doesn't disarm on IfIdle");
        assert!(watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Never).await.is_none());
        commit(&watch);
        assert_eq!(watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Never).await.unwrap().inflight, 0, "the next document counts afresh");
    }

    #[tokio::test(start_paused = true)]
    async fn stops_counting_five_seconds_after_the_commit() {
        let (watch, _) = watch();
        commit(&watch);
        tokio::time::sleep(ARM - MS).await;
        commit(&watch);
        tokio::time::sleep(2 * MS).await;
        assert!(watch.state.lock().unwrap().armed, "the first window's expiry leaves the second alone");
        tokio::time::sleep(ARM).await;
        assert!(watch.quiet(Duration::ZERO, Duration::ZERO, NetQuietDisarm::Never).await.is_none());
    }
}
