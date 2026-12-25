use dolly_schedule::{Arbiter, Error, Ticket};
use std::collections::BTreeMap;

fn arbiter(shares: &[(&'static str, u64)]) -> Arbiter<&'static str> {
    let mut a = Arbiter::new();
    for (id, share) in shares {
        a.register(*id, *share).unwrap();
    }
    a
}

#[test]
fn a_request_made_while_running_is_kept() {
    let mut a = arbiter(&[("a", 1)]);
    a.request(&"a").unwrap();
    let t = a.grant(0).unwrap().unwrap();
    a.request(&"a").unwrap();
    a.finish(&t, 2, false).unwrap();
    assert_eq!(a.eligible(), ["a"]);
}

#[test]
fn pausing_and_limiting_never_lose_a_request() {
    let mut a = arbiter(&[("a", 1)]);
    a.request(&"a").unwrap();
    a.allow(&"a", false).unwrap();
    a.timer(&"a", Some(4)).unwrap();
    assert_eq!(a.grant(10).unwrap(), None);
    a.allow(&"a", true).unwrap();
    a.limit(&"a", 12).unwrap();
    assert_eq!(a.next_change(), Some(12));
    assert_eq!(a.grant(11).unwrap(), None);
    assert_eq!(a.grant(12).unwrap().unwrap().id, "a");
}

#[test]
fn a_late_timer_makes_one_request() {
    let mut a = arbiter(&[("a", 1)]);
    a.timer(&"a", Some(20)).unwrap();
    a.request(&"a").unwrap();
    let t = a.grant(14).unwrap().unwrap();
    a.finish(&t, 15, false).unwrap();
    assert_eq!(a.next_change(), Some(20));
    assert_eq!(a.grant(19).unwrap(), None);
    let t = a.grant(2000).unwrap().unwrap();
    a.finish(&t, 2001, false).unwrap();
    assert!(!a.has_eligible());
    assert_eq!(a.next_change(), None);
}

#[test]
fn invalid_calls_are_rejected_and_change_nothing() {
    let mut a = arbiter(&[("a", 1), ("b", 1)]);
    assert_eq!(a.register("a", 1), Err(Error::Duplicate));
    assert_eq!(a.register("c", 0), Err(Error::Share));
    assert_eq!(a.request(&"z"), Err(Error::Unknown));
    a.request(&"a").unwrap();
    a.request(&"b").unwrap();
    let t = a.grant(5).unwrap().unwrap();
    assert_eq!(a.grant(5), Err(Error::Occupied));
    assert_eq!(a.remove(&"a"), Err(Error::Occupied));
    assert_eq!(a.advance(4), Err(Error::ClockReversal));
    assert_eq!(a.finish(&t, 4, false), Err(Error::ClockReversal));
    let forged = Ticket { serial: t.serial + 1, ..t.clone() };
    assert_eq!(a.finish(&forged, 6, false), Err(Error::Stale));
    a.finish(&t, 6, false).unwrap();
    assert_eq!(a.finish(&t, 6, false), Err(Error::Stale));
    assert_eq!(a.grant(6).unwrap().unwrap().id, "b");
}

#[test]
fn charge_difference_stays_within_the_bound() {
    let choices = [1u64, 2, 7];
    for n in 0..81 {
        let pick = |place: u32| choices[(n / 3usize.pow(place)) % 3];
        let (s, t, c, d) = (pick(0), pick(1), pick(2), pick(3));
        let mut a = arbiter(&[("a", s), ("b", t)]);
        a.request(&"a").unwrap();
        a.request(&"b").unwrap();
        for _ in 0..200 {
            let ticket = a.grant(a.now()).unwrap().unwrap();
            let cost = if ticket.id == "a" { c } else { d };
            a.finish(&ticket, a.now() + cost, true).unwrap();
            let (x, y) = (a.charge(&"a").unwrap(), a.charge(&"b").unwrap());
            // |x - y| <= max(c/s, d/t), all in units of 1/scale.
            let bound = (u128::from(c) * x.scale / u128::from(s))
                .max(u128::from(d) * x.scale / u128::from(t));
            assert!(x.units.abs_diff(y.units) <= bound, "{s} {t} {c} {d}");
        }
    }
}

#[test]
fn extreme_times_and_shares_are_exact_or_refused() {
    let mut a = arbiter(&[("a", 1), ("b", 3)]);
    a.request(&"a").unwrap();
    let t = a.grant(0).unwrap().unwrap();
    a.finish(&t, u64::MAX, true).unwrap();
    assert_eq!(a.charge(&"a").unwrap().units, u128::from(u64::MAX) * 3);
    a.timer(&"b", Some(u64::MAX)).unwrap();
    // Time cannot move any more, but the arbiter keeps working.
    let t = a.grant(u64::MAX).unwrap().unwrap();
    a.finish(&t, u64::MAX, false).unwrap();

    let mut a = arbiter(&[("a", (1 << 31) - 1)]);
    a.request(&"a").unwrap();
    assert_eq!(a.register("b", (1 << 61) - 1), Err(Error::Share));
    assert!(!a.contains(&"b"));
    assert_eq!(a.eligible(), ["a"]);
}

#[test]
fn frequent_removal_leaves_nothing_behind() {
    let mut a = Arbiter::new();
    for n in 0u64..10_000 {
        a.register(n, 1 + n % 5).unwrap();
        a.request(&n).unwrap();
        a.timer(&n, Some(n + 50)).unwrap();
        if n >= 8 {
            a.remove(&(n - 8)).unwrap();
        }
        if let Some(t) = a.grant(n).unwrap() {
            a.finish(&t, n, n % 3 == 0).unwrap();
        }
    }
    for n in 9_992..10_000 {
        a.remove(&n).unwrap();
    }
    assert!(!a.has_eligible());
    assert_eq!(a.next_change(), None);
}

/// Straightforward model: visits every member and uses reduced fractions.
#[derive(Default)]
struct Model {
    q: BTreeMap<u8, ModelMember>,
    time: u64,
    floor: (u128, u128),
    busy: Option<(u8, u64, u64)>,
    serial: u64,
}

struct ModelMember {
    share: u128,
    v: (u128, u128),
    pending: bool,
    allowed: bool,
    after: u64,
    due: Option<u64>,
}

fn less(a: (u128, u128), b: (u128, u128)) -> bool {
    a.0 * b.1 < b.0 * a.1
}

fn larger(a: (u128, u128), b: (u128, u128)) -> (u128, u128) {
    if less(a, b) { b } else { a }
}

fn add(a: (u128, u128), n: u128, d: u128) -> (u128, u128) {
    let (top, bottom) = (a.0 * d + n * a.1, a.1 * d);
    let (mut x, mut y) = (top, bottom);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    (top / x, bottom / x)
}

impl Model {
    fn advance(&mut self, now: u64) {
        self.time = now;
        for m in self.q.values_mut() {
            if m.due.is_some_and(|d| d <= now) {
                m.due = None;
                m.pending = true;
            }
        }
    }
    fn ready(&self) -> Vec<u8> {
        let ok = |m: &ModelMember| m.pending && m.allowed && self.time >= m.after;
        self.q.iter().filter(|(_, m)| ok(m)).map(|(k, _)| *k).collect()
    }
    fn grant(&mut self, now: u64) -> Option<(u8, u64, u64)> {
        self.advance(now);
        let ready = self.ready();
        for k in &ready {
            let m = self.q.get_mut(k).unwrap();
            m.v = larger(m.v, self.floor);
        }
        let mut best = *ready.first()?;
        for k in ready {
            if less(self.q[&k].v, self.q[&best].v) {
                best = k;
            }
        }
        self.q.get_mut(&best).unwrap().pending = false;
        self.serial += 1;
        self.busy = Some((best, self.serial, now));
        self.busy
    }
    fn finish(&mut self, end: u64, again: bool) {
        let (k, _, start) = self.busy.take().unwrap();
        self.advance(end);
        let m = self.q.get_mut(&k).unwrap();
        m.v = add(m.v, u128::from((end - start).max(1)), m.share);
        m.pending |= again;
        let mut least = m.v;
        for j in self.ready() {
            let v = larger(self.floor, self.q[&j].v);
            if less(v, least) {
                least = v;
            }
        }
        self.floor = larger(self.floor, least);
    }
}

/// xorshift, so that failures are reproducible from the printed seed.
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[test]
fn matches_the_model_on_random_traces() {
    for seed in 1..=400u64 {
        let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut a = Arbiter::new();
        let mut m = Model { floor: (0, 1), ..Model::default() };
        let members = 1 + r.below(7) as u8;
        for k in 0..members {
            let share = 1 + r.below(9);
            a.register(k, share).unwrap();
            let member = ModelMember {
                share: u128::from(share),
                v: (0, 1),
                pending: false,
                allowed: true,
                after: 0,
                due: None,
            };
            m.q.insert(k, member);
        }
        let mut now = 0;
        let mut ticket: Option<Ticket<u8>> = None;
        for step in 0..600 {
            let k = r.below(u64::from(members)) as u8;
            match r.below(12) {
                0..=3 => {
                    a.request(&k).unwrap();
                    m.q.get_mut(&k).unwrap().pending = true;
                }
                4 => {
                    let on = r.below(3) != 0;
                    a.allow(&k, on).unwrap();
                    m.q.get_mut(&k).unwrap().allowed = on;
                }
                5 => {
                    let until = now + r.below(20);
                    a.limit(&k, until).unwrap();
                    m.q.get_mut(&k).unwrap().after = until;
                }
                6 => {
                    let due = (r.below(4) != 0).then(|| now + r.below(30));
                    a.timer(&k, due).unwrap();
                    m.q.get_mut(&k).unwrap().due = due;
                }
                _ => {
                    now += r.below(6);
                    if let Some(t) = ticket.take() {
                        let again = r.below(3) == 0;
                        a.finish(&t, now, again).unwrap();
                        m.finish(now, again);
                    } else {
                        ticket = a.grant(now).unwrap();
                        let expected = m.grant(now);
                        let got = ticket.as_ref().map(|t| (t.id, t.serial, t.start));
                        assert_eq!(got, expected, "seed {seed} step {step}");
                        if got.is_none() {
                            check_next_change(&a, now, seed);
                        }
                    }
                    assert_eq!(a.eligible(), m.ready(), "seed {seed} step {step}");
                }
            }
        }
    }
}

/// Sleeping until `next_change` must neither miss a grant nor wake for nothing.
fn check_next_change(a: &Arbiter<u8>, now: u64, seed: u64) {
    let grant_at = |t: u64| a.clone().grant(t).unwrap().is_some();
    match a.next_change() {
        None => assert!(!grant_at(now + 1_000), "seed {seed}"),
        Some(at) => {
            assert!(at > now && grant_at(at), "seed {seed}");
            assert!(!grant_at(at - 1), "seed {seed}");
        }
    }
}

#[test]
fn the_crate_has_no_dependencies() {
    let manifest = include_str!("../Cargo.toml");
    let after = manifest.split("[dependencies]").nth(1).unwrap();
    assert_eq!(after.trim_start().lines().next(), Some("[lints]"));
    assert!(!manifest.contains("dev-dependencies"));
}
