//! Fair arbitration of one resource that can serve a single holder at a time.
//!
//! The caller registers opaque identifiers with a positive integer share and
//! reports events. [`Arbiter::grant`] picks which identifier may use the
//! resource next and returns a [`Ticket`]; [`Arbiter::finish`] returns the
//! ticket and charges the time actually used, divided by the share. The next
//! grant goes to the eligible identifier with the least charged time.
//!
//! The arbiter never sees what the work is. Its inputs are identifiers,
//! shares, flags and times. It owns no clock: every time is supplied by the
//! caller, in integer ticks from one monotonic source. The same sequence of
//! calls therefore always produces the same sequence of grants.
//!
//! # Fairness
//!
//! While a fixed set of identifiers stays eligible, starts with equal charge,
//! and no single step costs more than `B` ticks per share, the charged times
//! of any two members differ by at most `B` after every step. Nothing is
//! promised about identifiers that are paused, rate limited or absent, and one
//! long step delays everyone: only schedule work with a known upper bound.
//!
//! # Exact arithmetic
//!
//! Charged time is a fraction with the share as denominator. It is stored as an
//! integer multiple of 1/L, where L is the least common multiple of all shares
//! ever registered, so comparisons are exact. Overflow is reported as
//! [`Error::Overflow`] and leaves the arbiter unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Upper bound for the least common multiple of all shares. Elapsed time fits
/// in 64 bits, so charged time stays below 2^120 and additions cannot wrap.
const MAX_SCALE: u128 = 1 << 56;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The identifier is not registered.
    Unknown,
    /// The identifier is already registered.
    Duplicate,
    /// A share is zero, or the shares have no usable common multiple.
    Share,
    /// A supplied time is earlier than one supplied before.
    ClockReversal,
    /// A ticket is outstanding, so nothing can be granted or removed.
    Occupied,
    /// The ticket is not the outstanding one.
    Stale,
    /// A counter would exceed its range.
    Overflow,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Unknown => "identifier is not registered",
            Error::Duplicate => "identifier is already registered",
            Error::Share => "share is zero or incompatible with the other shares",
            Error::ClockReversal => "time went backwards",
            Error::Occupied => "a ticket is outstanding",
            Error::Stale => "ticket is not the outstanding one",
            Error::Overflow => "counter out of range",
        })
    }
}

impl std::error::Error for Error {}

/// Permission to use the resource once. Unique for the life of the arbiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket<K> {
    pub id: K,
    pub serial: u64,
    pub start: u64,
}

/// Exact charged time, for tests and diagnostics: `units / scale` ticks per share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Charge {
    pub units: u128,
    pub scale: u128,
}

#[derive(Debug, Clone)]
struct Member {
    share: u64,
    /// Charged time in units of 1/scale. Read as `max(charge, floor)`.
    charge: u128,
    pending: bool,
    allowed: bool,
    /// No grant before this time.
    not_before: u64,
    /// A timer that turns into a request once.
    due: Option<u64>,
}

/// Chooses who uses the resource next. `K` orders ties, so use identifiers
/// whose order is stable across runs, such as ASCII strings.
#[derive(Debug, Clone)]
pub struct Arbiter<K: Ord + Clone> {
    members: BTreeMap<K, Member>,
    scale: u128,
    /// Progress every eligible member is credited with at least. Prevents a
    /// member that slept from claiming the time it did not ask for.
    floor: u128,
    now: u64,
    serial: u64,
    busy: Option<Ticket<K>>,

    // Indexes over `members`, so that a grant does not visit every member.
    /// Eligible members whose charge is at or below the floor. They tie.
    at_floor: BTreeSet<K>,
    /// Eligible members above the floor, by charge.
    above_floor: BTreeSet<(u128, K)>,
    /// Pending and allowed, but `not_before` lies in the future.
    delayed: BTreeSet<(u64, K)>,
    timers: BTreeSet<(u64, K)>,
}

impl<K: Ord + Clone> Default for Arbiter<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Clone> Arbiter<K> {
    pub fn new() -> Self {
        Arbiter {
            members: BTreeMap::new(),
            scale: 1,
            floor: 0,
            now: 0,
            serial: 0,
            busy: None,
            at_floor: BTreeSet::new(),
            above_floor: BTreeSet::new(),
            delayed: BTreeSet::new(),
            timers: BTreeSet::new(),
        }
    }

    /// Registers an identifier. A removed identifier must not be reused for a
    /// different holder; give the new holder a new identifier.
    pub fn register(&mut self, id: K, share: u64) -> Result<(), Error> {
        if self.members.contains_key(&id) {
            return Err(Error::Duplicate);
        }
        if share == 0 {
            return Err(Error::Share);
        }
        let factor = share as u128 / gcd(self.scale, share as u128);
        if factor != 1 {
            self.rescale(factor)?;
        }
        let member =
            Member { share, charge: 0, pending: false, allowed: true, not_before: 0, due: None };
        self.members.insert(id, member);
        Ok(())
    }

    /// Forgets an identifier with its requests and timer.
    pub fn remove(&mut self, id: &K) -> Result<(), Error> {
        if self.busy.as_ref().is_some_and(|t| t.id == *id) {
            return Err(Error::Occupied);
        }
        self.unindex(id)?;
        if let Some(due) = self.members.remove(id).and_then(|m| m.due) {
            self.timers.remove(&(due, id.clone()));
        }
        Ok(())
    }

    /// Asks for one use. Asking again before the grant has no effect; asking
    /// while holding the ticket is kept for the next grant.
    pub fn request(&mut self, id: &K) -> Result<(), Error> {
        self.change(id, |m| m.pending = true)
    }

    /// Permits or suspends new grants. A ticket already handed out stays valid.
    pub fn allow(&mut self, id: &K, allowed: bool) -> Result<(), Error> {
        self.change(id, |m| m.allowed = allowed)
    }

    /// Forbids grants before `until`. A request made earlier is kept.
    pub fn limit(&mut self, id: &K, until: u64) -> Result<(), Error> {
        self.change(id, |m| m.not_before = until)
    }

    /// Sets, replaces or cancels the timer. When it falls due it makes one
    /// request, however late the caller advances the clock.
    pub fn timer(&mut self, id: &K, due: Option<u64>) -> Result<(), Error> {
        let member = self.members.get_mut(id).ok_or(Error::Unknown)?;
        if let Some(old) = std::mem::replace(&mut member.due, due) {
            self.timers.remove(&(old, id.clone()));
        }
        if let Some(new) = due {
            self.timers.insert((new, id.clone()));
        }
        Ok(())
    }

    /// Moves the clock and turns every timer that is due into a request.
    pub fn advance(&mut self, now: u64) -> Result<(), Error> {
        if now < self.now {
            return Err(Error::ClockReversal);
        }
        self.now = now;
        while let Some((due, _)) = self.timers.first() {
            if *due > now {
                break;
            }
            let (_, id) = self.timers.pop_first().expect("checked above");
            self.change(&id, |m| {
                m.due = None;
                m.pending = true;
            })?;
        }
        while let Some((until, _)) = self.delayed.first() {
            if *until > now {
                break;
            }
            let (_, id) = self.delayed.pop_first().expect("checked above");
            self.index(&id);
        }
        Ok(())
    }

    /// Hands the resource to the eligible identifier with the least charged
    /// time, or returns `None` when nobody is eligible.
    pub fn grant(&mut self, now: u64) -> Result<Option<Ticket<K>>, Error> {
        if now < self.now {
            return Err(Error::ClockReversal);
        }
        if self.busy.is_some() {
            // The clock still moves, exactly as if `advance` had been called.
            self.advance(now)?;
            return Err(Error::Occupied);
        }
        let serial = self.serial.checked_add(1).ok_or(Error::Overflow)?;
        self.advance(now)?;
        let id = match (self.at_floor.first(), self.above_floor.first()) {
            (Some(id), _) => id.clone(),
            (None, Some((_, id))) => id.clone(),
            (None, None) => return Ok(None),
        };
        let floor = self.floor;
        self.change(&id, |m| {
            m.pending = false;
            m.charge = m.charge.max(floor);
        })?;
        self.serial = serial;
        let ticket = Ticket { id, serial, start: now };
        self.busy = Some(ticket.clone());
        Ok(Some(ticket))
    }

    /// Returns the ticket and charges `end - start` ticks, at least one.
    /// `again` requests another use without waiting for a new event.
    pub fn finish(&mut self, ticket: &Ticket<K>, end: u64, again: bool) -> Result<(), Error> {
        if self.busy.as_ref() != Some(ticket) {
            return Err(Error::Stale);
        }
        if end < self.now {
            return Err(Error::ClockReversal);
        }
        let member = self.members.get(&ticket.id).ok_or(Error::Unknown)?;
        let cost = u128::from((end - ticket.start).max(1));
        let units =
            cost.checked_mul(self.scale / u128::from(member.share)).ok_or(Error::Overflow)?;
        let charge = member.charge.checked_add(units).ok_or(Error::Overflow)?;

        self.advance(end)?;
        self.change(&ticket.id, |m| {
            m.charge = charge;
            m.pending |= again;
        })?;
        self.busy = None;
        let eligible = if !self.at_floor.is_empty() {
            Some(self.floor)
        } else {
            self.above_floor.first().map(|(charge, _)| *charge)
        };
        self.raise_floor(eligible.map_or(charge, |least| least.min(charge)));
        Ok(())
    }

    /// The earliest future time at which [`grant`](Self::grant) could succeed
    /// without another event, or `None` if only an event can help. Sleep until
    /// then instead of polling.
    pub fn next_change(&self) -> Option<u64> {
        let mut earliest = self.delayed.first().map(|(until, _)| *until);
        for (due, id) in &self.timers {
            if earliest.is_some_and(|e| *due >= e) {
                break;
            }
            let member = &self.members[id];
            if member.allowed {
                let at = member.not_before.max(*due);
                earliest = Some(earliest.map_or(at, |e| e.min(at)));
            }
        }
        earliest
    }

    /// Whether a grant at the current time would succeed.
    pub fn has_eligible(&self) -> bool {
        !(self.at_floor.is_empty() && self.above_floor.is_empty())
    }

    /// Eligible identifiers in identifier order.
    pub fn eligible(&self) -> Vec<K> {
        let above = self.above_floor.iter().map(|(_, id)| id.clone());
        let mut all: Vec<K> = self.at_floor.iter().cloned().chain(above).collect();
        all.sort();
        all
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    pub fn holder(&self) -> Option<&Ticket<K>> {
        self.busy.as_ref()
    }

    pub fn contains(&self, id: &K) -> bool {
        self.members.contains_key(id)
    }

    /// Time charged to an identifier so far.
    pub fn charge(&self, id: &K) -> Result<Charge, Error> {
        let member = self.members.get(id).ok_or(Error::Unknown)?;
        Ok(Charge { units: member.charge, scale: self.scale })
    }

    fn change(&mut self, id: &K, edit: impl FnOnce(&mut Member)) -> Result<(), Error> {
        self.unindex(id)?;
        edit(self.members.get_mut(id).expect("checked by unindex"));
        self.index(id);
        Ok(())
    }

    fn unindex(&mut self, id: &K) -> Result<(), Error> {
        let member = self.members.get(id).ok_or(Error::Unknown)?;
        if member.pending && member.allowed {
            self.at_floor.remove(id);
            self.above_floor.remove(&(member.charge, id.clone()));
            self.delayed.remove(&(member.not_before, id.clone()));
        }
        Ok(())
    }

    fn index(&mut self, id: &K) {
        let member = &self.members[id];
        if !(member.pending && member.allowed) {
            return;
        }
        if member.not_before > self.now {
            self.delayed.insert((member.not_before, id.clone()));
        } else if member.charge <= self.floor {
            self.at_floor.insert(id.clone());
        } else {
            self.above_floor.insert((member.charge, id.clone()));
        }
    }

    fn raise_floor(&mut self, to: u128) {
        if to <= self.floor {
            return;
        }
        self.floor = to;
        while let Some((charge, _)) = self.above_floor.first() {
            if *charge > to {
                break;
            }
            let (_, id) = self.above_floor.pop_first().expect("checked above");
            self.at_floor.insert(id);
        }
    }

    fn rescale(&mut self, factor: u128) -> Result<(), Error> {
        let scale =
            self.scale.checked_mul(factor).filter(|s| *s <= MAX_SCALE).ok_or(Error::Share)?;
        let floor = self.floor.checked_mul(factor).ok_or(Error::Overflow)?;
        let largest = self.members.values().map(|m| m.charge).max().unwrap_or(0);
        largest.checked_mul(factor).ok_or(Error::Overflow)?;
        for member in self.members.values_mut() {
            member.charge *= factor;
        }
        self.above_floor = std::mem::take(&mut self.above_floor)
            .into_iter()
            .map(|(c, id)| (c * factor, id))
            .collect();
        self.scale = scale;
        self.floor = floor;
        Ok(())
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}
