//! Replays a list of arbiter calls read from standard input and prints every
//! result. `conformance/check_schedule.py` compares the output with the reference
//! model.
//!
//! One call per line: `register ID SHARE`, `request ID`, `allow ID 0|1`,
//! `limit ID TIME`, `timer ID TIME|-`, `grant TIME`, `finish TIME 0|1`, `reset`.

use dolly_schedule::{Arbiter, Ticket};
use std::io::{BufRead, BufWriter, Write};

fn main() {
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut arbiter: Arbiter<String> = Arbiter::new();
    let mut ticket: Option<Ticket<String>> = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("readable input");
        let part: Vec<&str> = line.split(' ').collect();
        let id = || part[1].to_string();
        let number = |i: usize| part[i].parse::<u64>().expect("integer");
        match part[0] {
            "reset" => (arbiter, ticket) = (Arbiter::new(), None),
            "register" => arbiter.register(id(), number(2)).expect("register"),
            "request" => arbiter.request(&id()).expect("request"),
            "allow" => arbiter.allow(&id(), part[2] == "1").expect("allow"),
            "limit" => arbiter.limit(&id(), number(2)).expect("limit"),
            "timer" => {
                let due = (part[2] != "-").then(|| number(2));
                arbiter.timer(&id(), due).expect("timer");
            }
            "grant" => {
                ticket = arbiter.grant(number(1)).expect("grant");
                match &ticket {
                    Some(t) => writeln!(out, "{} {} {}", t.id, t.serial, t.start),
                    None => writeln!(out, "none"),
                }
                .expect("writable output");
            }
            "finish" => {
                let held = ticket.take().expect("a ticket");
                arbiter.finish(&held, number(1), part[2] == "1").expect("finish");
                let charge = arbiter.charge(&held.id).expect("charge");
                writeln!(out, "{}/{}", charge.units, charge.scale).expect("writable output");
            }
            other => panic!("unknown call {other}"),
        }
    }
}
