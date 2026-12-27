//! A token bucket per paced loop. Only the balance, fraction of one period,
//! publication count and place in the rotation survive a worker restart.

use crate::{Flush, Result, Store, StoreError, Writer};
use dolly_graph::{LoopPolicy, Pace, Plan, split_address};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// What the operator can see about a loop that earns one publication per period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PacedLoop {
    pub members: Vec<String>,
    pub burst: u64,
    pub period_ms: u64,
    pub available: u64,
    /// Time to the next token, rounded up. Zero while tokens remain.
    pub retry_ms: u64,
    /// Successful publications since this group began using pacing.
    pub published: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Balance {
    Budget(u64),
    Pace(Bucket),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bucket {
    version: u64,
    pace: Pace,
    available: u64,
    carry_ns: u64,
    published: u64,
    last_output: String,
}

fn period_ns(pace: Pace) -> u64 {
    pace.period_ms * 1_000_000
}

impl Bucket {
    pub(crate) fn new(pace: Pace) -> Self {
        Self {
            version: 1,
            pace,
            available: pace.burst,
            carry_ns: 0,
            published: 0,
            last_output: String::new(),
        }
    }

    pub(crate) fn decode(text: &str, pace: Pace, members: &[String]) -> Result<Self> {
        let bucket: Self = serde_json::from_str(text)
            .map_err(|e| StoreError::Corrupt(format!("invalid loop balance: {e}")))?;
        // Rewiring may remove an output while keeping its loop intact.
        // Its saved name still marks the correct place in the order.
        let (module, output) = split_address(&bucket.last_output);
        let valid_turn = if bucket.published == 0 {
            bucket.last_output.is_empty()
        } else {
            dolly_graph::is_name(output)
                && members.binary_search_by(|m| m.as_str().cmp(module)).is_ok()
        };
        if !valid_turn
            || bucket.version != 1
            || bucket.pace != pace
            || bucket.available > pace.burst
            || bucket.carry_ns >= period_ns(pace)
            || (bucket.available == pace.burst && bucket.carry_ns != 0)
        {
            return Err(StoreError::Corrupt("invalid loop balance or period".into()));
        }
        Ok(bucket)
    }

    pub(crate) fn encode(&self) -> String {
        serde_json::to_string(self).expect("a bucket serializes")
    }

    fn save(&self, w: &Writer, members: &str) -> Result<()> {
        w.one("UPDATE meta SET value = ?2 WHERE key = 'pace/' || ?1", (members, self.encode()))
    }

    // Use integers even after very long idle times. At capacity the bucket
    // stops earning credit, including fractions of the next token.
    fn credit(&self, elapsed: Duration) -> (u64, u64) {
        let time = elapsed.as_nanos() + u128::from(self.carry_ns);
        let period = u128::from(period_ns(self.pace));
        let total = u128::from(self.available) + time / period;
        if total >= u128::from(self.pace.burst) {
            (self.pace.burst, 0)
        } else {
            (total as u64, (time % period) as u64)
        }
    }

    fn wait(&self, elapsed: Duration) -> Duration {
        match self.credit(elapsed) {
            (0, carry) => Duration::from_nanos(period_ns(self.pace) - carry),
            _ => Duration::ZERO,
        }
    }

    fn settled(&self, elapsed: Duration) -> Self {
        let (available, carry_ns) = self.credit(elapsed);
        Self { available, carry_ns, ..self.clone() }
    }

    /// A different period preserves the fraction of a token already earned.
    fn change_rate(&mut self, pace: Pace) {
        self.available = self.available.min(pace.burst);
        self.carry_ns = if self.available == pace.burst {
            0
        } else {
            let scaled = u128::from(self.carry_ns) * u128::from(period_ns(pace));
            (scaled / u128::from(period_ns(self.pace))) as u64
        };
        self.pace = pace;
    }
}

/// The sorted output names and the last instant accounted for. Neither
/// belongs in the database. Queue membership is always checked afresh.
struct Rotation {
    outputs: Vec<String>,
    since: Duration,
}

#[derive(Clone, Copy)]
pub(crate) enum Clock {
    Stopped,
    Monotonic(Instant),
    #[cfg(feature = "fault-injection")]
    Virtual(Duration),
}

impl Clock {
    pub(crate) fn now(self) -> Duration {
        match self {
            Clock::Stopped => Duration::ZERO,
            Clock::Monotonic(origin) => origin.elapsed(),
            #[cfg(feature = "fault-injection")]
            Clock::Virtual(time) => time,
        }
    }
}

pub(crate) struct Pacing {
    pub(crate) clock: Clock,
    groups: BTreeMap<usize, Rotation>,
}

impl Pacing {
    pub(crate) fn new(plan: &Plan) -> Self {
        let mut groups = BTreeMap::new();
        for (port, &index) in &plan.loop_of_output {
            if matches!(plan.loops[index].policy, LoopPolicy::Pace(_)) {
                let group = groups
                    .entry(index)
                    .or_insert_with(|| Rotation { outputs: Vec::new(), since: Duration::ZERO });
                group.outputs.push(port.clone());
            }
        }
        Self { clock: Clock::Monotonic(Instant::now()), groups }
    }

    pub(crate) fn reconnect(&mut self, plan: &Plan, now: Duration) {
        self.groups = Self::new(plan).groups;
        for group in self.groups.values_mut() {
            group.since = now;
        }
    }

    pub(crate) fn now(&self) -> Duration {
        if self.groups.is_empty() { Duration::ZERO } else { self.clock.now() }
    }

    pub(crate) fn since(&self, index: usize) -> Option<Duration> {
        self.groups.get(&index).map(|g| g.since)
    }

    fn elapsed(&self, index: usize, now: Duration) -> Duration {
        now.saturating_sub(self.groups[&index].since)
    }

    pub(crate) fn settled(&mut self, index: usize, now: Duration) {
        if let Some(group) = self.groups.get_mut(&index) {
            group.since = now.max(group.since);
        }
    }
}

pub(crate) fn milliseconds(duration: Duration) -> u64 {
    duration.as_nanos().div_ceil(1_000_000) as u64
}

impl Store {
    /// Inspection and offline configuration must not give a stopped loop
    /// credit for time spent checking packages or waiting for a disk.
    pub fn open_offline(path: &std::path::Path) -> Result<Self> {
        let mut store = Store::open(path)?;
        store.pacing.clock = Clock::Stopped;
        Ok(store)
    }

    /// Start measuring elapsed time when a worker takes over an offline store.
    pub fn start_pacing(&mut self) {
        if matches!(self.pacing.clock, Clock::Stopped) {
            self.pacing.clock = Clock::Monotonic(Instant::now());
        }
    }

    /// Freeze or advance the monotonic clock in a test. Time cannot run backwards.
    #[cfg(feature = "fault-injection")]
    pub fn set_pacing_time(&mut self, now: Duration) {
        self.pacing.clock = Clock::Virtual(match self.pacing.clock {
            Clock::Stopped | Clock::Monotonic(_) => now,
            Clock::Virtual(then) => now.max(then),
        });
    }

    fn bucket(&self, index: usize) -> &Bucket {
        let Balance::Pace(bucket) = &self.mirror.balances[index] else {
            unreachable!("only paced loops have a rotation")
        };
        bucket
    }

    pub(crate) fn paced_levels(&self) -> Vec<PacedLoop> {
        let now = self.pacing.now();
        self.pacing
            .groups
            .keys()
            .map(|&index| {
                let b = self.bucket(index);
                let elapsed = self.pacing.elapsed(index, now);
                PacedLoop {
                    members: self.plan.loops[index].members.clone(),
                    burst: b.pace.burst,
                    period_ms: b.pace.period_ms,
                    available: b.credit(elapsed).0,
                    retry_ms: milliseconds(b.wait(elapsed)),
                    published: b.published,
                }
            })
            .collect()
    }

    pub(crate) fn pace_wait(&self, index: usize, now: Duration) -> Duration {
        self.bucket(index).wait(self.pacing.elapsed(index, now))
    }

    /// Only the next runnable output competes for the group's token. Skip
    /// paused senders and full routes so they cannot hold the other senders up.
    pub(crate) fn next_output(&self, index: usize) -> Option<&str> {
        let last = &self.bucket(index).last_output;
        let ports = &self.pacing.groups[&index].outputs;
        let start = ports.partition_point(|port| port <= last);
        ports[start..]
            .iter()
            .chain(&ports[..start])
            .find(|p| {
                !self.mirror.modules[split_address(p).0].paused && self.can_publish_to_hubs(p)
            })
            .map(String::as_str)
    }

    /// Shortest positive wait for an otherwise possible publication. Empty, paused,
    /// sealed and capacity-blocked queues require no timer.
    pub fn next_paced_exchange(&self) -> Option<Duration> {
        let now = self.pacing.now();
        self.pacing
            .groups
            .keys()
            .filter_map(|&index| {
                let wait = self.pace_wait(index, now);
                (!wait.is_zero() && self.next_output(index).is_some()).then_some(wait)
            })
            .min()
    }

    /// At most one sender per group, in the group's own publication order.
    pub fn ready_paced_modules(&self) -> Vec<String> {
        let now = self.pacing.now();
        self.pacing
            .groups
            .keys()
            .filter(|&&index| self.pace_wait(index, now).is_zero())
            .filter_map(|&index| self.next_output(index))
            .map(|port| split_address(port).0.to_string())
            .collect()
    }

    /// Save earnings at orderly shutdown, without charging a publication.
    /// Abnormal termination can only lose time since the last settlement.
    pub fn settle_pacing(&mut self) -> Result<()> {
        let now = self.pacing.now();
        let mut changes = Vec::new();
        for &index in self.pacing.groups.keys() {
            let old = self.bucket(index);
            let next = old.settled(self.pacing.elapsed(index, now));
            if next != *old {
                changes.push((index, self.plan.loops[index].members.join(","), next));
            }
        }
        if !changes.is_empty() {
            self.transact(Flush::Now, |w, _| {
                for (_, members, balance) in &changes {
                    balance.save(w, members)?;
                }
                Ok(())
            })?;
            for (index, _, b) in changes {
                self.mirror.balances[index] = Balance::Pace(b);
                self.pacing.settled(index, now);
            }
        }
        Ok(())
    }

    /// Matching members keep their allowance only when both policies are paced.
    pub(crate) fn prior_pace(&self, members: &[String]) -> Option<(usize, Duration)> {
        let index = self.plan.loops.binary_search_by(|l| l.members.as_slice().cmp(members)).ok()?;
        Some((index, self.pacing.since(index)?))
    }
}

impl Balance {
    pub(crate) fn with_rate(&self, pace: Pace, elapsed: Duration) -> Bucket {
        let Self::Pace(old) = self else { unreachable!("only paced loops have a clock") };
        let mut next = old.settled(elapsed);
        next.change_rate(pace);
        next
    }

    pub(crate) fn charge(&self, port: &str, elapsed: Duration) -> Balance {
        match self {
            Balance::Budget(left) => Balance::Budget(left - 1),
            Balance::Pace(bucket) => {
                let mut b = bucket.settled(elapsed);
                b.available -= 1;
                b.published = b.published.saturating_add(1);
                b.last_output = port.to_string();
                Balance::Pace(b)
            }
        }
    }

    pub(crate) fn save_charge(&self, w: &Writer, members: &str) -> Result<()> {
        match self {
            Balance::Budget(_) => w.one(
                "UPDATE loop SET remaining = remaining - 1 WHERE members = ?1 AND remaining > 0",
                [members],
            ),
            Balance::Pace(bucket) => bucket.save(w, members),
        }
    }
}
