//! Calls for one tab run one at a time, in the order they arrived, as in browse's `mcp_order`. Clients often send
//! several calls at once, and each runs in its own task: without this, a snapshot could reach the page before the
//! click sent ahead of it. Calls for other tabs or sessions, and calls without a tab, stay parallel.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::Notify;

#[derive(Default)]
pub struct TabOrder {
    state: Mutex<State>,
    turn: Notify,
}

#[derive(Default)]
struct State {
    next: u64,
    queues: HashMap<String, VecDeque<u64>>,
}

/// A call's place in its tab's queue. Dropping it, when the call finishes or is cancelled, lets the next one go.
pub struct Ticket {
    order: Arc<TabOrder>,
    place: Option<(String, u64)>,
}

/// The queue a call joins, or None: no tab, or `dialog`, which answers a dialog that can be what keeps an earlier
/// call from finishing.
fn queue(session: &str, tool: &str, arguments: &Value) -> Option<String> {
    if tool == "dialog" {
        return None;
    }
    let tab = match arguments.get("tab")? {
        Value::Number(number) => number.as_i64()?,
        Value::String(text) => text.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    Some(format!("{session}\n{tab}"))
}

impl TabOrder {
    /// Takes the call's place now, while calls are read in order.
    pub fn enqueue(self: &Arc<Self>, session: &str, tool: &str, arguments: &Value) -> Ticket {
        let place = queue(session, tool, arguments).map(|key| {
            let mut state = self.state.lock().unwrap();
            state.next += 1;
            let seq = state.next;
            state.queues.entry(key.clone()).or_default().push_back(seq);
            (key, seq)
        });
        Ticket { order: self.clone(), place }
    }
}

impl Ticket {
    /// Waits until every call before this one for its tab has finished.
    pub async fn wait(&self) {
        let Some((key, seq)) = &self.place else { return };
        loop {
            let notified = self.order.turn.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.order.state.lock().unwrap().queues.get(key).and_then(VecDeque::front) == Some(seq) {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let Some((key, seq)) = self.place.take() else { return };
        let mut state = self.order.state.lock().unwrap();
        if let Some(queue) = state.queues.get_mut(&key) {
            queue.retain(|other| *other != seq);
            if queue.is_empty() {
                state.queues.remove(&key);
            }
        }
        drop(state);
        self.order.turn.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn calls_queue_by_session_and_tab() {
        assert_eq!(queue("s", "click", &json!({ "tab": 3 })), queue("s", "snapshot", &json!({ "tab": "3" })));
        assert_ne!(queue("s", "click", &json!({ "tab": 3 })), queue("t", "click", &json!({ "tab": 3 })));
        assert_eq!(queue("s", "navigate", &json!({ "url": "a.test" })), None);
        assert_eq!(queue("s", "dialog", &json!({ "tab": 3 })), None);
    }

    async fn turn_taken(ticket: &Ticket) -> bool {
        tokio::time::timeout(Duration::from_millis(50), ticket.wait()).await.is_ok()
    }

    #[tokio::test]
    async fn a_call_waits_for_the_ones_before_it_even_when_a_middle_one_is_cancelled() {
        let order = Arc::new(TabOrder::default());
        let first = order.enqueue("s", "click", &json!({ "tab": 1 }));
        let second = order.enqueue("s", "fill", &json!({ "tab": 1 }));
        let third = order.enqueue("s", "snapshot", &json!({ "tab": 1 }));
        let other = order.enqueue("s", "snapshot", &json!({ "tab": 2 }));
        assert!(turn_taken(&first).await && turn_taken(&other).await);
        assert!(!turn_taken(&second).await && !turn_taken(&third).await);
        drop(second);
        assert!(!turn_taken(&third).await, "still behind the first call");
        drop(first);
        assert!(turn_taken(&third).await);
        drop(third);
        assert!(order.state.lock().unwrap().queues.keys().all(|key| key.ends_with('2')));
    }
}
