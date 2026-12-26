//! The writer thread.
//!
//! One thread owns the [`Store`] and performs one short transaction at a time.
//! Two arbiters decide what is next: one among modules that submitted a
//! private commit, one among modules that can publish or receive. While both
//! have work the thread alternates between them, so neither a flood of commits
//! nor busy hubs can hold up the other side. The thread never waits for a
//! module, a socket or a person; when there is nothing to do it sleeps until
//! the next command.
//!
//! Every step is a transaction of its own, but flushing to the storage device
//! takes far longer than the transaction. Consecutive steps therefore share
//! one flush: their results are held back until it is done. A lone commit is
//! flushed at once, so nobody waits in the hope of company.
//!
//! What a module may see is copied into a [`View`] when results are released.
//! Reads are answered from there and do not involve this thread.

use dolly_graph::split_address;
use dolly_schedule::{Arbiter, Ticket};
use dolly_store::{Arrival, Commit, Committed, Exchange, MessageStatus, Store, StoreError};
use dolly_wire::{ErrorCode, Rejection};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot, watch};

/// Commands taken from the queue before the next grant, so that commands
/// cannot hold up module data either.
const COMMANDS_PER_TURN: usize = 32;
/// An idle engine checks this often whether a wake-up was missed. Finding one
/// is a bug; the counter `missed` makes it visible.
const SAFETY_CHECK: Duration = Duration::from_secs(60);
/// Results are released after this many steps or this much time, even if more
/// steps are possible.
const MAX_HELD_STEPS: usize = 64;
const MAX_HELD_TIME: Duration = Duration::from_millis(5);
/// A single transaction taking longer than this is counted as slow.
const SLOW_STEP: Duration = Duration::from_millis(250);
const LONGEST_BACKOFF: Duration = Duration::from_secs(5);

/// Everything one module can observe, as of one moment.
#[derive(Debug, Clone)]
pub struct View {
    /// Moves whenever anything else in here changes, except `due`.
    pub clock: u64,
    pub generation: u64,
    pub version: u64,
    pub state: Arc<str>,
    pub ready: Vec<String>,
    pub writable: Vec<String>,
    /// First waiting message by local input name.
    pub heads: BTreeMap<String, Arc<Arrival>>,
    /// Pending alarm: its number and the time in milliseconds since `origin`.
    pub due: Option<(u64, u64)>,
    /// Number of the alarm that rang last, or 0.
    pub alarm: u64,
    /// The host is about to end this process.
    pub stopping: bool,
}

/// What a connected module is doing, to detect that nothing will happen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Activity {
    pub in_flight: usize,
    /// The counter that an unanswered `wait` was called with.
    pub waiting_since: Option<u64>,
}

/// The shared part of one module: written by the engine and its session.
pub struct Seat {
    pub name: String,
    pub view: watch::Sender<View>,
    pub activity: Mutex<Activity>,
}

impl Seat {
    /// Changes the view and moves its clock.
    pub fn update(&self, change: impl FnOnce(&mut View)) {
        self.view.send_modify(|v| {
            change(v);
            v.clock += 1;
        });
    }

    /// Whether the module is only waiting for a change, with no alarm set.
    pub fn is_waiting(&self) -> bool {
        let activity = *self.activity.lock().expect("no panic while held");
        let view = self.view.borrow();
        activity.in_flight == 1 && activity.waiting_since == Some(view.clock) && view.due.is_none()
    }
}

/// One finished step of the engine, for measurements and tests.
#[derive(Debug, Clone)]
pub struct Event {
    pub module: String,
    /// Nanoseconds since the engine started.
    pub start: u64,
    pub end: u64,
    /// When modules could see the result.
    pub released: u64,
    pub kind: EventKind,
}

#[derive(Debug, Clone)]
pub enum EventKind {
    Commit(Committed),
    Rejected(ErrorCode),
    Exchange(Exchange),
}

pub type Observer = Box<dyn FnMut(Event) + Send>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counters {
    pub commits: u64,
    pub repeated: u64,
    pub rejected: u64,
    pub published: u64,
    pub received: u64,
    /// Grants that found nothing to do because another module was faster.
    pub idle: u64,
    /// Steps undone by a temporary storage failure.
    pub failed: u64,
    pub slow: u64,
    pub longest_step_ms: u64,
    pub flushes: u64,
    pub flushing_micros: u64,
    pub longest_flush_ms: u64,
    /// Wake-ups that only the safety check noticed. Expected to be 0.
    pub missed: u64,
}

enum Command {
    Commit { module: String, commit: Box<Commit>, reply: oneshot::Sender<Answer> },
    Notify(String),
    Call(Box<dyn FnOnce(&mut Engine) + Send>),
    Stop,
}

/// Results of steps that modules must not see yet.
#[derive(Default)]
struct Held {
    steps: usize,
    since: Option<Instant>,
    changed: BTreeSet<String>,
    answers: Vec<(oneshot::Sender<Answer>, Answer)>,
    events: Vec<Event>,
}

type Answer = Result<Committed, Rejection>;

struct Pending {
    commit: Box<Commit>,
    reply: oneshot::Sender<Answer>,
}

pub struct Engine {
    store: Store,
    private: Arbiter<String>,
    exchange: Arbiter<String>,
    pending: BTreeMap<String, Pending>,
    held_back: Held,
    /// Which arbiter goes first while both have work.
    private_first: bool,
    /// No exchange for anyone, because the instance is stopping.
    held: bool,
    /// Consecutive temporary failures, for the length of the pause.
    failures: u32,
    seats: BTreeMap<String, Arc<Seat>>,
    counters: Counters,
    observer: Option<Observer>,
    origin: Instant,
    progress: Arc<Notify>,
}

/// Access to the engine from other threads and tasks.
#[derive(Clone)]
pub struct Handle {
    commands: mpsc::Sender<Command>,
    pub seats: Arc<BTreeMap<String, Arc<Seat>>>,
    pub origin: Instant,
    pub rev: u64,
    /// Signalled when a module starts to wait or the engine runs out of work.
    pub progress: Arc<Notify>,
}

#[derive(Debug)]
pub struct Stopped;

impl Handle {
    pub fn seat(&self, module: &str) -> &Arc<Seat> {
        &self.seats[module]
    }

    pub async fn commit(&self, module: &str, commit: Commit) -> Result<Committed, Rejection> {
        let (reply, answer) = oneshot::channel();
        let command = Command::Commit { module: module.into(), commit: Box::new(commit), reply };
        let gone = || Rejection::new(ErrorCode::Busy, "the host is stopping");
        self.commands.send(command).map_err(|_| gone())?;
        answer.await.unwrap_or_else(|_| Err(gone()))
    }

    pub fn notify(&self, module: &str) {
        let _ = self.commands.send(Command::Notify(module.into()));
    }

    /// Runs `f` between two transactions and returns its result.
    pub async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Engine) -> T + Send + 'static,
    ) -> Result<T, Stopped> {
        let (reply, answer) = oneshot::channel();
        let call = Command::Call(Box::new(move |engine| {
            let _ = reply.send(f(engine));
        }));
        self.commands.send(call).map_err(|_| Stopped)?;
        answer.await.map_err(|_| Stopped)
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

/// Starts the writer thread. The receiver yields the store after a stop, or
/// the error that ended the thread.
pub fn start(
    mut store: Store,
    observer: Option<Observer>,
) -> Result<(Handle, oneshot::Receiver<Result<Store, StoreError>>), StoreError> {
    store.defer_flush();
    let names: Vec<String> = store.modules().map(String::from).collect();
    let mut seats = BTreeMap::new();
    for name in &names {
        let s = store.snapshot(name)?;
        let view = View {
            clock: 0,
            generation: s.generation,
            version: s.version,
            state: s.state,
            ready: s.ready,
            writable: s.writable,
            heads: BTreeMap::new(),
            due: None,
            alarm: 0,
            stopping: false,
        };
        let seat =
            Seat { name: name.clone(), view: watch::channel(view).0, activity: Mutex::default() };
        seats.insert(name.clone(), Arc::new(seat));
    }
    let origin = Instant::now();
    let rev = store.graph().rev;
    let progress = Arc::new(Notify::new());
    let mut engine = Engine {
        store,
        private: Arbiter::new(),
        exchange: Arbiter::new(),
        pending: BTreeMap::new(),
        held_back: Held::default(),
        private_first: true,
        held: false,
        failures: 0,
        seats: seats.clone(),
        counters: Counters::default(),
        observer,
        origin,
        progress: progress.clone(),
    };
    for name in &names {
        engine.private.register(name.clone(), 1).expect("names are distinct");
        engine.exchange.register(name.clone(), 1).expect("names are distinct");
        engine.refresh(name)?;
        engine.offer(name);
    }
    let (commands, inbox) = mpsc::channel();
    let (done, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("dolly-writer".into())
        .spawn(move || {
            let outcome = engine.run(&inbox);
            drop(inbox);
            let _ = done.send(outcome.map(|()| engine.store));
        })
        .map_err(|e| StoreError::Refused(format!("cannot start the writer thread: {e}")))?;
    Ok((Handle { commands, seats: Arc::new(seats), origin, rev, progress }, result))
}

impl Engine {
    pub fn store(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    fn now(&self) -> u64 {
        self.origin.elapsed().as_nanos() as u64
    }

    fn run(&mut self, inbox: &mpsc::Receiver<Command>) -> Result<(), StoreError> {
        loop {
            for _ in 0..COMMANDS_PER_TURN {
                match inbox.try_recv() {
                    Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return self.release(),
                    Ok(command) => self.accept(command)?,
                    Err(TryRecvError::Empty) => break,
                }
            }
            if self.turn()? {
                let held = &self.held_back;
                let long = held.since.is_some_and(|t| t.elapsed() >= MAX_HELD_TIME);
                if long || held.steps >= MAX_HELD_STEPS {
                    self.release()?;
                }
                continue;
            }
            if self.held_back.steps > 0 {
                // New requests may have arrived during the flush.
                self.release()?;
                continue;
            }
            self.progress.notify_waiters();
            let now = self.now();
            let next =
                self.private.next_change().into_iter().chain(self.exchange.next_change()).min();
            let pause = next.map_or(SAFETY_CHECK, |t| Duration::from_nanos(t.saturating_sub(now)));
            match inbox.recv_timeout(pause.min(SAFETY_CHECK)) {
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(command) => self.accept(command)?,
                Err(RecvTimeoutError::Timeout) if next.is_none() => self.look_for_missed_work(),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Makes the results of all steps so far durable and then visible.
    fn release(&mut self) -> Result<(), StoreError> {
        if self.store.is_unflushed() {
            let started = Instant::now();
            self.store.flush()?;
            let took = started.elapsed();
            let longest = self.counters.longest_flush_ms.max(took.as_millis() as u64);
            self.counters.flushes += 1;
            self.counters.flushing_micros += took.as_micros() as u64;
            self.counters.longest_flush_ms = longest;
        }
        let held = std::mem::take(&mut self.held_back);
        for module in &held.changed {
            self.refresh(module)?;
        }
        for (reply, answer) in held.answers {
            let _ = reply.send(answer);
        }
        let released = self.now();
        if let Some(observer) = &mut self.observer {
            held.events.into_iter().for_each(|e| observer(Event { released, ..e }));
        }
        Ok(())
    }

    fn accept(&mut self, command: Command) -> Result<(), StoreError> {
        match command {
            Command::Commit { module, commit, reply } => {
                // A replaced process may leave one behind; its sender is gone.
                self.private.request(&module).expect("sessions exist for known modules");
                self.pending.insert(module, Pending { commit, reply });
            }
            Command::Notify(module) => self.offer(&module),
            Command::Call(f) => {
                // It may show stored data to somebody.
                self.release()?;
                f(self);
            }
            Command::Stop => unreachable!("handled by the caller"),
        }
        Ok(())
    }

    /// Requests an exchange turn if there is something to exchange.
    fn offer(&mut self, module: &str) {
        if !self.held && self.store.can_exchange(module) {
            self.exchange.request(&module.to_string()).expect("known module");
        }
    }

    /// Performs one transaction. Returns `false` if nobody is eligible.
    fn turn(&mut self) -> Result<bool, StoreError> {
        let now = self.now();
        self.private.advance(now).expect("one clock");
        self.exchange.advance(now).expect("one clock");
        let (private, exchange) = (self.private.has_eligible(), self.exchange.has_eligible());
        if private && (self.private_first || !exchange) {
            self.private_first = false;
            let ticket =
                self.private.grant(now).expect("nobody holds the thread").expect("eligible");
            let result = self.commit(&ticket);
            let end = self.finish(&ticket, true);
            return result.map(|kind| self.observe(ticket, end, kind)).map(|()| true);
        }
        if exchange {
            self.private_first = true;
            let ticket =
                self.exchange.grant(now).expect("nobody holds the thread").expect("eligible");
            let result = self.move_one(&ticket.id);
            let end = self.finish(&ticket, false);
            return result.map(|kind| self.observe(ticket, end, kind)).map(|()| true);
        }
        Ok(false)
    }

    fn finish(&mut self, ticket: &Ticket<String>, private: bool) -> u64 {
        let end = self.now();
        let arbiter = if private { &mut self.private } else { &mut self.exchange };
        arbiter.finish(ticket, end, false).expect("the ticket is current");
        let took = Duration::from_nanos(end - ticket.start);
        self.counters.slow += u64::from(took > SLOW_STEP);
        self.counters.longest_step_ms = self.counters.longest_step_ms.max(took.as_millis() as u64);
        end
    }

    fn observe(&mut self, ticket: Ticket<String>, end: u64, kind: EventKind) {
        self.held_back.steps += 1;
        self.held_back.since.get_or_insert_with(Instant::now);
        if self.observer.is_some() {
            let event = Event { module: ticket.id, start: ticket.start, end, released: 0, kind };
            self.held_back.events.push(event);
        }
    }

    fn commit(&mut self, ticket: &Ticket<String>) -> Result<EventKind, StoreError> {
        let module = &ticket.id;
        let Some(Pending { commit, reply }) = self.pending.remove(module) else {
            return Ok(EventKind::Exchange(Exchange::Idle));
        };
        let (answer, kind) = match self.store.commit(module, &commit) {
            Ok(done) => {
                self.failures = 0;
                self.counters.commits += u64::from(!done.repeated);
                self.counters.repeated += u64::from(done.repeated);
                if !done.repeated {
                    self.held_back.changed.insert(module.clone());
                    self.offer(module);
                }
                (Ok(done.clone()), EventKind::Commit(done))
            }
            Err(StoreError::Rejected(r)) => {
                self.counters.rejected += 1;
                let code = r.code;
                (Err(r), EventKind::Rejected(code))
            }
            Err(e) if e.is_temporary() => {
                self.counters.failed += 1;
                let r = Rejection::new(ErrorCode::Busy, format!("storage is unavailable: {e}"));
                (Err(r), EventKind::Rejected(ErrorCode::Busy))
            }
            Err(e) => return Err(e),
        };
        self.held_back.answers.push((reply, answer));
        Ok(kind)
    }

    fn move_one(&mut self, module: &str) -> Result<EventKind, StoreError> {
        let generation = self.store.snapshot(module)?.generation;
        let done = match self.store.exchange(module, generation) {
            Ok(done) => done,
            Err(e) if e.is_temporary() => {
                self.counters.failed += 1;
                self.failures = (self.failures + 1).min(16);
                let pause = Duration::from_millis(10 << self.failures).min(LONGEST_BACKOFF);
                let id = module.to_string();
                let until = self.now() + pause.as_nanos() as u64;
                self.exchange.limit(&id, until).expect("known module");
                self.exchange.request(&id).expect("known module");
                return Ok(EventKind::Rejected(ErrorCode::Busy));
            }
            Err(e) => return Err(e),
        };
        match &done {
            Exchange::Paused | Exchange::Idle => {
                self.counters.idle += 1;
                return Ok(EventKind::Exchange(done));
            }
            Exchange::Published { hubs, .. } => {
                self.counters.published += 1;
                for (hub, _) in hubs {
                    self.offer_all(hub, |h| &h.to);
                }
            }
            Exchange::Received { hub, freed, .. } => {
                self.counters.received += 1;
                if *freed {
                    self.offer_all(hub, |h| &h.from);
                }
            }
        }
        self.failures = 0;
        self.held_back.changed.insert(module.to_string());
        self.offer(module);
        Ok(EventKind::Exchange(done))
    }

    fn offer_all(&mut self, hub: &str, side: impl Fn(&dolly_graph::Hub) -> &Vec<String>) {
        let ports = side(&self.store.graph().hubs[hub]);
        let modules: Vec<String> = ports.iter().map(|p| split_address(p).0.to_string()).collect();
        modules.iter().for_each(|m| self.offer(m));
    }

    /// Copies the current contents into the view of a module.
    fn refresh(&mut self, module: &str) -> Result<(), StoreError> {
        let s = self.store.snapshot(module)?;
        let mut heads = BTreeMap::new();
        for input in &s.ready {
            if let Some(head) = self.store.head(module, input)? {
                heads.insert(input.clone(), head);
            }
        }
        self.seats[module].update(|v| {
            v.generation = s.generation;
            v.version = s.version;
            v.state = s.state;
            v.ready = s.ready;
            v.writable = s.writable;
            v.heads = heads;
        });
        Ok(())
    }

    fn look_for_missed_work(&mut self) {
        let modules: Vec<String> = self.seats.keys().cloned().collect();
        for module in modules {
            if !self.held && self.store.can_exchange(&module) {
                self.counters.missed += 1;
                self.offer(&module);
            }
        }
    }

    // ----- called through `Handle::call` -----

    /// Counts a new process of a module and forgets what the old one asked.
    pub fn start_generation(&mut self, module: &str) -> Result<u64, StoreError> {
        let generation = self.store.start_generation(module)?;
        self.pending.remove(module);
        self.refresh(module)?;
        Ok(generation)
    }

    /// Applies an operator's change and reacts to what it makes possible.
    pub fn control(
        &mut self,
        operation: Option<&dolly_store::Operation>,
        change: &dolly_store::Change,
        result: serde_json::Value,
    ) -> Result<dolly_store::Outcome, StoreError> {
        let outcome = self.store.control(operation, change, result)?;
        let modules: Vec<String> = self.seats.keys().cloned().collect();
        for module in modules {
            self.offer(&module);
        }
        Ok(outcome)
    }

    /// Stops all further exchanges. Commits are still accepted.
    pub fn hold(&mut self) {
        self.held = true;
        for module in self.seats.keys() {
            self.exchange.allow(module, false).expect("known module");
        }
    }

    pub fn status(&self, module: &str, reference: &str) -> Result<MessageStatus, StoreError> {
        self.store.status(module, reference)
    }

    /// Whether nothing is queued for this thread and no exchange is possible.
    pub fn is_quiet(&self) -> bool {
        self.pending.is_empty()
            && (self.held || !self.seats.keys().any(|m| self.store.can_exchange(m)))
    }
}
