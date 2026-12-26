//! What has changed, for those who watch.
//!
//! Every change of anything visible gets a number. Whoever knows the number of
//! the last change it has seen asks for those after it. If they are not known
//! any more, it has to look at everything again.

use dolly_host::new_id;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::watch;

/// Removed instances are remembered until there are more than this.
const REMOVED: usize = 256;

pub struct Changes {
    /// Differs for every manager: numbers of an earlier one mean nothing.
    run: String,
    state: Mutex<State>,
    number: watch::Sender<u64>,
}

#[derive(Default)]
struct State {
    /// By identity: what was seen last, and the number of that change.
    instances: BTreeMap<String, (Value, u64)>,
    removed: VecDeque<(String, u64)>,
    /// Everything after this number is known.
    known_after: u64,
}

/// Changes after a certain number.
#[derive(Debug, PartialEq)]
pub struct News {
    pub cursor: String,
    pub changed: Vec<Value>,
    /// Identities.
    pub removed: Vec<String>,
}

impl Changes {
    pub fn new() -> Changes {
        Changes { run: new_id("w"), state: Mutex::default(), number: watch::channel(0).0 }
    }

    fn change(&self, f: impl FnOnce(&mut State, u64) -> bool) {
        let mut state = self.state.lock().expect("no panic while held");
        let next = *self.number.borrow() + 1;
        if f(&mut state, next) {
            self.number.send_replace(next);
        }
    }

    /// Notes what an instance looks like now.
    pub fn note(&self, iid: &str, now: Value) {
        self.change(|state, number| {
            if state.instances.get(iid).is_some_and(|(before, _)| *before == now) {
                return false;
            }
            // Registering the same directory again supersedes its removal.
            state.removed.retain(|(gone, _)| gone != iid);
            state.instances.insert(iid.into(), (now, number));
            true
        });
    }

    pub fn remove(&self, iid: &str) {
        self.change(|state, number| {
            state.instances.remove(iid);
            state.removed.push_back((iid.into(), number));
            if state.removed.len() > REMOVED
                && let Some((_, forgotten)) = state.removed.pop_front()
            {
                state.known_after = forgotten;
            }
            true
        });
    }

    pub fn cursor(&self) -> String {
        format!("{}-{}", self.run, *self.number.borrow())
    }

    /// Waits until something has changed after `cursor`, but not longer than
    /// `limit`. `None` if the changes after it are not known.
    pub async fn after(&self, cursor: &str, limit: Duration) -> Option<News> {
        let (run, number) = cursor.rsplit_once('-')?;
        let number: u64 = number.parse().ok()?;
        let mut latest = self.number.subscribe();
        if run != self.run || number > *latest.borrow() {
            return None;
        }
        let _ = tokio::time::timeout(limit, latest.wait_for(|n| *n > number)).await;
        let state = self.state.lock().expect("no panic while held");
        if number < state.known_after {
            return None;
        }
        let changed = state.instances.values().filter(|(_, n)| *n > number);
        let removed = state.removed.iter().filter(|(_, n)| *n > number);
        Some(News {
            cursor: self.cursor(),
            changed: changed.map(|(v, _)| v.clone()).collect(),
            removed: removed.map(|(iid, _)| iid.clone()).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(start_paused = true)]
    async fn changes_are_reported_once_and_in_time() {
        let c = Changes::new();
        c.note("a", json!(1));
        let start = c.cursor();
        c.note("a", json!(1));
        assert_eq!(c.cursor(), start, "nothing has changed");
        let limit = Duration::from_secs(5);
        let waited = c.after(&start, limit).await.unwrap();
        assert_eq!((waited.changed.len(), &waited.cursor), (0, &start));

        // A change while somebody waits.
        let later = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            c.note("a", json!(2));
        };
        let begin = tokio::time::Instant::now();
        let news = tokio::join!(c.after(&start, limit), later).0.unwrap();
        assert!(begin.elapsed() < Duration::from_secs(2));
        assert_eq!(news.changed, [json!(2)]);

        // Several changes between two questions.
        c.note("b", json!(1));
        c.note("b", json!(2));
        c.remove("a");
        let next = c.after(&news.cursor, limit).await.unwrap();
        assert_eq!((next.changed, next.removed), (vec![json!(2)], vec!["a".to_string()]));
    }

    #[tokio::test]
    async fn a_registered_instance_is_not_also_reported_as_removed() {
        let c = Changes::new();
        c.note("a", json!("before"));
        let cursor = c.cursor();
        c.remove("a");
        c.note("a", json!("after"));
        let news = c.after(&cursor, Duration::ZERO).await.unwrap();
        assert_eq!(news.changed, [json!("after")]);
        assert!(news.removed.is_empty());
    }

    #[tokio::test]
    async fn a_cursor_that_is_too_old_is_refused() {
        let c = Changes::new();
        c.note("a", json!(1));
        let old = c.cursor();
        for i in 0..REMOVED + 2 {
            c.remove(&format!("x{i}"));
        }
        assert_eq!(c.after(&old, Duration::ZERO).await, None);
        assert!(c.after(&c.cursor(), Duration::ZERO).await.is_some());
        for wrong in ["", "x", "x-1", &format!("{}-999999", c.run), &Changes::new().cursor()] {
            assert_eq!(c.after(wrong, Duration::ZERO).await, None, "{wrong}");
        }
    }
}
