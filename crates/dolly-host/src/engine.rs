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
//! Chunks of attachments are stored and read in the same turns as commits, so
//! a large attachment cannot hold up other modules. Nobody relies on a chunk
//! before a commit refers to it, so chunks need no flush of their own.
//!
//! What a module may see is copied into a [`View`] when results are released.
//! The first delivery of a timed action and the first peek on an input with
//! several sources need the writer to save the choice before showing it.

use crate::activity::Formats;
use dolly_graph::{Graph, split_address};
use dolly_schedule::{Arbiter, Ticket};
use dolly_store::{
    Arrival, Commit, Committed, Exchange, Limits, MessageStatus, PendingAction, Store, StoreError,
};
use dolly_wire::protocol::ReplyPorts;
use dolly_wire::{ErrorCode, Rejection};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, RwLock};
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
/// Pause after a failure in work that nobody waits for.
const TIDY_BACKOFF: Duration = Duration::from_secs(1);

/// Everything one module can observe, as of one moment.
#[derive(Debug, Clone)]
pub struct View {
    /// Moves whenever something visible through `get` changes.
    pub clock: u64,
    pub generation: u64,
    pub version: u64,
    pub state: Arc<str>,
    /// Per input, the clock of the last change and all visible values at that clock.
    pub current: BTreeMap<String, (u64, Arc<[dolly_store::Current]>)>,
    pub ready: Vec<String>,
    pub writable: Vec<String>,
    pub reply: ReplyPorts,
    /// First waiting message by local input name.
    pub heads: BTreeMap<String, Arc<Arrival>>,
    /// Inputs whose first message was shown to the module.
    peeked: BTreeSet<String>,
    /// Inputs with several sources whose next peek needs the writer.
    unsaved_heads: BTreeSet<String>,
    /// What an operator asked the module to do next.
    pub action: Option<Arc<PendingAction>>,
    /// Handles of the attachments the module holds.
    pub held: Vec<String>,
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
    /// Requests since the module last saved a step or had to wait.
    pub fruitless: u32,
}

/// The shared part of one module: written by the engine and its session.
pub struct Seat {
    pub name: String,
    pub view: watch::Sender<View>,
    pub activity: Mutex<Activity>,
    /// What the program said about its ports, once it has introduced itself.
    pub formats: Mutex<Option<Arc<Formats>>>,
}

impl Seat {
    fn new(name: &str, store: &Store) -> Result<Arc<Seat>, StoreError> {
        let s = store.snapshot(name)?;
        let view = View {
            clock: 0,
            generation: s.generation,
            version: s.version,
            state: s.state,
            current: BTreeMap::new(),
            ready: s.ready,
            writable: s.writable,
            reply: ReplyPorts::default(),
            heads: BTreeMap::new(),
            peeked: BTreeSet::new(),
            unsaved_heads: BTreeSet::new(),
            action: None,
            held: Vec::new(),
            due: None,
            alarm: 0,
            stopping: false,
        };
        let view = watch::channel(view).0;
        Ok(Arc::new(Seat {
            name: name.to_string(),
            view,
            activity: Mutex::default(),
            formats: Mutex::default(),
        }))
    }

    /// What a request of the module is answered from.
    pub fn read(&self) -> View {
        self.view.borrow().clone()
    }

    /// Answer directly unless the choice has to be saved first.
    pub(crate) fn peek(&self, input: &str) -> Option<(Option<Arc<Arrival>>, u64)> {
        let mut answer = None;
        self.view.send_if_modified(|v| {
            if !v.unsaved_heads.contains(input) {
                let head = v.heads.get(input).cloned();
                if head.is_some() {
                    // A second source might be connected while this process runs.
                    v.peeked.insert(input.to_string());
                }
                answer = Some((head, v.clock));
            }
            false
        });
        answer
    }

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
    /// Steps that stored or read a part of an attachment.
    pub attachment_steps: u64,
    /// Grants that found nothing to do because another module was faster.
    pub idle: u64,
    /// Steps undone by a temporary storage failure.
    pub failed: u64,
    pub slow: u64,
    pub longest_step_ms: u64,
    /// The longest time that a module had something to do and waited for its
    /// turn, because others were served. Pauses after failures count as well.
    pub longest_wait_ms: u64,
    pub flushes: u64,
    pub flushing_micros: u64,
    pub longest_flush_ms: u64,
    /// Wake-ups that only the safety check noticed. Expected to be 0.
    pub missed: u64,
}

enum Command {
    Work { module: String, work: Work },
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
    /// Value changes must not become observable until their publications are durable.
    readers: BTreeSet<String>,
    /// A downstream consumption may let another module initiate a message.
    recheck: BTreeSet<String>,
    answers: Vec<(oneshot::Sender<Answer>, Answer)>,
    events: Vec<Event>,
}

type Answer = Result<Committed, Rejection>;

/// What a module may ask this thread to do in its turn.
enum Work {
    Commit {
        commit: Box<Commit>,
        reply: oneshot::Sender<Answer>,
    },
    /// Answers by itself. An error means that the store cannot be used.
    Attachment(Box<dyn FnOnce(&mut Store) -> Result<(), StoreError> + Send>),
    ReleaseUploads {
        seat: Arc<Seat>,
        generation: u64,
        done: oneshot::Sender<()>,
    },
}

pub struct Engine {
    store: Store,
    private: Arbiter<String>,
    exchange: Arbiter<String>,
    /// Without empty queues.
    pending: BTreeMap<String, VecDeque<Work>>,
    held_back: Held,
    /// Which arbiter goes first while both have work.
    private_first: bool,
    /// No exchange for anyone, because the instance is stopping.
    held: bool,
    /// Whether the database size prevented sending at the last update.
    full: bool,
    /// Consecutive temporary failures, for the length of the pause.
    failures: u32,
    tidy_after: Option<Instant>,
    /// A temporary storage error must not restart a process that said goodbye.
    retry_upload_release: BTreeMap<String, u64>,
    /// Since when modules wait for a turn: for a step, and for an exchange.
    waiting: [BTreeMap<String, u64>; 2],
    seats: BTreeMap<String, Arc<Seat>>,
    /// The same, for other threads.
    shared: Seats,
    counters: Counters,
    observer: Option<Observer>,
    origin: Instant,
    progress: Arc<Notify>,
}

type Seats = Arc<RwLock<BTreeMap<String, Arc<Seat>>>>;

/// Access to the engine from other threads and tasks.
#[derive(Clone)]
pub struct Handle {
    commands: mpsc::Sender<Command>,
    seats: Seats,
    pub origin: Instant,
    /// Signalled when a module starts to wait or the engine runs out of work.
    pub progress: Arc<Notify>,
}

#[derive(Debug)]
pub struct Stopped;

impl Handle {
    /// The seat of a module that is part of the instance now.
    pub fn seat(&self, module: &str) -> Arc<Seat> {
        self.seats.read().expect("no panic while held")[module].clone()
    }

    /// Submits a commit at once and returns its result later. What a module
    /// submits is carried out in order.
    pub fn commit(&self, module: &str, commit: Commit) -> impl Future<Output = Answer> + use<> {
        let (reply, answer) = oneshot::channel();
        self.submit(module, Work::Commit { commit: Box::new(commit), reply }, answer)
    }

    /// Lets `f` store or read a part of an attachment when it is the module's
    /// turn. Submitted at once, like a commit.
    pub fn attachment<T: Send + 'static, F>(
        &self,
        module: &str,
        f: F,
    ) -> impl Future<Output = Result<T, Rejection>> + use<T, F>
    where
        F: FnOnce(&mut Store) -> Result<T, StoreError> + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let work = Work::Attachment(Box::new(move |store| {
            let (answer, outcome) = match f(store) {
                Ok(value) => (Ok(value), Ok(())),
                Err(StoreError::Rejected(r)) => (Err(r), Ok(())),
                Err(e) if e.is_temporary() => (Err(unavailable(&e)), Ok(())),
                Err(e) => (Err(unavailable(&e)), Err(e)),
            };
            let _ = reply.send(answer);
            outcome
        }));
        self.submit(module, work, answer)
    }

    fn submit<T>(
        &self,
        module: &str,
        work: Work,
        answer: oneshot::Receiver<Result<T, Rejection>>,
    ) -> impl Future<Output = Result<T, Rejection>> + use<T> {
        // If nobody takes it, the sender of the answer is dropped with it.
        let _ = self.commands.send(Command::Work { module: module.into(), work });
        async {
            let gone = |_| Err(Rejection::new(ErrorCode::Busy, "the host is stopping"));
            answer.await.unwrap_or_else(gone)
        }
    }

    pub fn notify(&self, module: &str) {
        let _ = self.commands.send(Command::Notify(module.into()));
    }

    /// A direct call could overtake the module's last upload or commit.
    pub(crate) fn release_uploads(
        &self,
        seat: Arc<Seat>,
        generation: u64,
    ) -> oneshot::Receiver<()> {
        let (done, answer) = oneshot::channel();
        let module = seat.name.clone();
        let work = Work::ReleaseUploads { seat, generation, done };
        let _ = self.commands.send(Command::Work { module, work });
        answer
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

fn unavailable(e: &StoreError) -> Rejection {
    Rejection::new(ErrorCode::Busy, format!("storage is unavailable: {e}"))
}

/// Starts the writer thread. The receiver yields the store after a stop, or
/// the error that ended the thread.
pub fn start(
    mut store: Store,
    observer: Option<Observer>,
) -> Result<(Handle, oneshot::Receiver<Result<Store, StoreError>>), StoreError> {
    // A previous worker may have stopped before the connection closed.
    // On-demand modules might never start another process.
    store.release_abandoned_uploads()?;
    store.start_pacing();
    store.defer_flush();
    let names: Vec<String> = store.modules().map(String::from).collect();
    let mut seats = BTreeMap::new();
    for name in &names {
        seats.insert(name.clone(), Seat::new(name, &store)?);
    }
    let origin = Instant::now();
    let shared = Seats::new(RwLock::new(seats.clone()));
    let progress = Arc::new(Notify::new());
    let mut engine = Engine {
        full: store.is_full()?,
        store,
        private: Arbiter::new(),
        exchange: Arbiter::new(),
        pending: BTreeMap::new(),
        held_back: Held::default(),
        private_first: true,
        waiting: Default::default(),
        held: false,
        failures: 0,
        tidy_after: None,
        retry_upload_release: BTreeMap::new(),
        seats,
        shared: shared.clone(),
        counters: Counters::default(),
        observer,
        origin,
        progress: progress.clone(),
    };
    for name in &names {
        engine.private.register(name.clone(), 1).expect("names are distinct");
        engine.exchange.register(name.clone(), 1).expect("names are distinct");
        engine.refresh(name)?;
        engine.refresh_values(name)?;
        engine.offer(name);
    }
    let (commands, inbox) = mpsc::channel();
    let (done, result) = oneshot::channel();
    std::thread::Builder::new()
        .name("dolly-writer".into())
        .spawn(move || {
            let outcome = engine.run(&inbox).and_then(|()| engine.store.settle_pacing());
            drop(inbox);
            let _ = done.send(outcome.map(|()| engine.store));
        })
        .map_err(|e| StoreError::Refused(format!("cannot start the writer thread: {e}")))?;
    Ok((Handle { commands, seats: shared, origin, progress }, result))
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
        // Status queries release results between turns. They must not reset
        // the count of turns until the next chance to clean up.
        let mut turns = 0;
        loop {
            for _ in 0..COMMANDS_PER_TURN {
                match inbox.try_recv() {
                    Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return self.release(),
                    Ok(command) => self.accept(command)?,
                    Err(TryRecvError::Empty) => break,
                }
            }
            // Deadlines must also be noticed under continuous unrelated load.
            if turns == 0 {
                self.offer_paced();
            }
            if self.turn()? {
                turns += 1;
                let held = &self.held_back;
                let long = held.since.is_some_and(|t| t.elapsed() >= MAX_HELD_TIME);
                if long || turns >= MAX_HELD_STEPS {
                    self.release()?;
                    self.tidy()?;
                    turns = 0;
                }
                continue;
            }
            if self.held_back.steps > 0 {
                // New requests may have arrived during the flush.
                self.release()?;
                continue;
            }
            turns = 0;
            if self.tidy()? {
                continue;
            }
            // Inspect future deadlines before ready senders. A token earned
            // between these reads will be noticed by the second one. No
            // timer survives a pause, a topology change or shutdown.
            let pacing = (!self.held).then(|| self.store.next_paced_exchange()).flatten();
            let ready = self.offer_paced();
            if self.exchange.has_eligible() {
                continue;
            }
            // An idle query itself wakes this thread. Avoid a notification
            // loop while waiting for a token or a storage retry.
            if !self.cleanup_pending() && pacing.is_none() && !ready {
                self.progress.notify_waiters();
            }
            let now = self.now();
            let next =
                self.private.next_change().into_iter().chain(self.exchange.next_change()).min();
            let pause = next.map_or(SAFETY_CHECK, |t| Duration::from_nanos(t.saturating_sub(now)));
            let expiry = self.store.next_expiry().unwrap_or(SAFETY_CHECK).max(TIDY_BACKOFF);
            let retry = self
                .tidy_after
                .map_or(SAFETY_CHECK, |t| t.saturating_duration_since(Instant::now()));
            let timeout = pause.min(expiry).min(retry).min(pacing.unwrap_or(SAFETY_CHECK));
            match inbox.recv_timeout(timeout) {
                Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(command) => self.accept(command)?,
                Err(RecvTimeoutError::Timeout) if timeout == SAFETY_CHECK && next.is_none() => {
                    self.offer_paced();
                    self.look_for_missed_work();
                }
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
        for reader in &held.readers {
            self.refresh_values(reader)?;
        }
        for module in held.recheck.difference(&held.changed) {
            self.refresh_writable(module)?;
        }
        if held.steps > 0 {
            self.check_storage_limit()?;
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
            // Otherwise the module was removed, and nobody waits for the answer.
            Command::Work { module, work } if self.seats.contains_key(&module) => {
                self.private.request(&module).expect("known module");
                self.begin_to_wait(0, &module);
                self.pending.entry(module).or_default().push_back(work);
            }
            Command::Work { .. } => {}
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
            self.begin_to_wait(1, module);
        }
    }

    fn offer_paced(&mut self) -> bool {
        if self.held {
            return false;
        }
        let ready = self.store.ready_paced_modules();
        for module in &ready {
            self.offer(module);
        }
        !ready.is_empty()
    }

    fn recheck_senders(&mut self, hub: &str) {
        let plan = self.store.plan();
        if let Some(&index) = plan.loop_of_hub.get(hub)
            && matches!(plan.loops[index].policy, dolly_graph::LoopPolicy::Pace(_))
        {
            for port in &self.store.graph().hubs[hub].from {
                self.held_back.recheck.insert(split_address(port).0.to_string());
            }
        }
    }

    fn begin_to_wait(&mut self, kind: usize, module: &str) {
        if !self.waiting[kind].contains_key(module) {
            let now = self.now();
            self.waiting[kind].insert(module.into(), now);
        }
    }

    fn end_wait(&mut self, kind: usize, module: &str, now: u64) {
        if let Some(since) = self.waiting[kind].remove(module) {
            let waited = Duration::from_nanos(now.saturating_sub(since)).as_millis() as u64;
            self.counters.longest_wait_ms = self.counters.longest_wait_ms.max(waited);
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
            self.end_wait(0, &ticket.id, now);
            let result = self.work(&ticket.id);
            let end = self.finish(&ticket, true);
            return result.map(|kind| self.observe(ticket, end, kind)).map(|()| true);
        }
        if exchange {
            self.private_first = true;
            let ticket =
                self.exchange.grant(now).expect("nobody holds the thread").expect("eligible");
            self.end_wait(1, &ticket.id, now);
            let result = self.move_one(&ticket.id);
            let end = self.finish(&ticket, false);
            return result.map(|kind| self.observe(ticket, end, kind)).map(|()| true);
        }
        Ok(false)
    }

    fn finish(&mut self, ticket: &Ticket<String>, private: bool) -> u64 {
        let end = self.now();
        let more = private && self.pending.contains_key(&ticket.id);
        let arbiter = if private { &mut self.private } else { &mut self.exchange };
        arbiter.finish(ticket, end, more).expect("the ticket is current");
        if more {
            self.begin_to_wait(0, &ticket.id);
        }
        let took = Duration::from_nanos(end - ticket.start);
        self.counters.slow += u64::from(took > SLOW_STEP);
        self.counters.longest_step_ms = self.counters.longest_step_ms.max(took.as_millis() as u64);
        end
    }

    fn observe(&mut self, ticket: Ticket<String>, end: u64, kind: Option<EventKind>) {
        // Attachment chunks also count. They can fill the database even
        // without a commit or an exchange.
        self.held_back.steps += 1;
        self.held_back.since.get_or_insert_with(Instant::now);
        if self.observer.is_some()
            && let Some(kind) = kind
        {
            let event = Event { module: ticket.id, start: ticket.start, end, released: 0, kind };
            self.held_back.events.push(event);
        }
    }

    /// Carries out the oldest work of a module. Yields a result that has to be
    /// held back until it is durable, if there is one.
    fn work(&mut self, module: &String) -> Result<Option<EventKind>, StoreError> {
        // A replaced process may have left a request without any work.
        let Some(queue) = self.pending.get_mut(module) else { return Ok(None) };
        let work = queue.pop_front().expect("queues are not empty");
        if queue.is_empty() {
            self.pending.remove(module);
        }
        match work {
            Work::Commit { commit, reply } => self.commit(module, &commit, reply).map(Some),
            Work::Attachment(f) => {
                self.counters.attachment_steps += 1;
                f(&mut self.store).map(|()| None)
            }
            Work::ReleaseUploads { seat, generation, done } => {
                // A removed module's name and generation can both be reused.
                if Arc::ptr_eq(&seat, &self.seats[module]) {
                    match self.store.release_uploads(module, generation) {
                        Ok(()) => {}
                        Err(e) if e.is_temporary() => {
                            self.retry_upload_release.insert(module.clone(), generation);
                            self.counters.failed += 1;
                            self.tidy_after = Some(Instant::now() + TIDY_BACKOFF);
                        }
                        Err(e) => return Err(e),
                    }
                }
                let _ = done.send(());
                Ok(None)
            }
        }
    }

    fn commit(
        &mut self,
        module: &str,
        commit: &Commit,
        reply: oneshot::Sender<Answer>,
    ) -> Result<EventKind, StoreError> {
        let (answer, kind) = match self.store.commit(module, commit) {
            Ok(done) => {
                self.failures = 0;
                self.counters.commits += u64::from(!done.repeated);
                self.counters.repeated += u64::from(done.repeated);
                if !done.repeated {
                    if let Some((hub, _, _)) = &done.consumed {
                        self.recheck_senders(hub);
                    }
                    if let Some((output, _)) = &commit.send
                        && !self.store.plan().loops.is_empty()
                    {
                        let port = format!("{module}.{output}");
                        for hub in self.store.plan().routes[&port].clone() {
                            if self.store.graph().hubs[&hub].from.len() > 1 {
                                self.recheck_senders(&hub);
                            }
                        }
                    }
                    self.held_back.changed.insert(module.to_string());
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
                (Err(unavailable(&e)), EventKind::Rejected(ErrorCode::Busy))
            }
            Err(e) => return Err(e),
        };
        self.held_back.answers.push((reply, answer));
        Ok(kind)
    }

    fn move_one(&mut self, module: &str) -> Result<Option<EventKind>, StoreError> {
        self.exchange_one(module).map(Some)
    }

    fn exchange_one(&mut self, module: &str) -> Result<EventKind, StoreError> {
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
                self.begin_to_wait(1, module);
                return Ok(EventKind::Rejected(ErrorCode::Busy));
            }
            Err(e) => return Err(e),
        };
        match &done {
            Exchange::Paused | Exchange::Idle => {
                self.counters.idle += 1;
                return Ok(EventKind::Exchange(done));
            }
            Exchange::Updated { port, .. } => {
                self.counters.published += 1;
                for hub in &self.store.plan().routes[port] {
                    for target in &self.store.graph().hubs[hub].to {
                        self.held_back.readers.insert(split_address(target).0.to_owned());
                    }
                }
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

    fn refresh_values(&self, module: &str) -> Result<(), StoreError> {
        let seat = &self.seats[module];
        let mut values = BTreeMap::new();
        for input in &self.store.graph().ports[module].inputs {
            let rows = self.store.current(module, input)?;
            if !rows.is_empty() {
                values.insert(input.clone(), Arc::<[dolly_store::Current]>::from(rows));
            }
        }
        // Publish each reader's complete set at once, including withdrawals.
        // A change to one input cannot make unrelated handlers run again.
        seat.view.send_if_modified(|v| {
            let mut changed = values.len() != v.current.len();
            let mut next = BTreeMap::new();
            for (input, rows) in values {
                let previous = v.current.get(&input).filter(|(_, old)| *old == rows);
                let pair = if let Some(old) = previous {
                    old.clone()
                } else {
                    changed = true;
                    (v.clock + 1, rows)
                };
                next.insert(input, pair);
            }
            if changed {
                v.current = next;
                v.clock += 1;
            }
            changed
        });
        Ok(())
    }

    /// Copies the current contents into the view of a module.
    fn refresh(&mut self, module: &str) -> Result<(), StoreError> {
        let s = self.store.snapshot(module)?;
        let mut heads = BTreeMap::new();
        let mut unsaved_heads = BTreeSet::new();
        for input in &s.ready {
            if let Some(head) = self.store.peeked_head(module, input)? {
                heads.insert(input.clone(), head);
            } else if let Some(head) = self.store.head(module, input)? {
                if self.store.plan().sources[&format!("{module}.{input}")].len() > 1 {
                    unsaved_heads.insert(input.clone());
                }
                heads.insert(input.clone(), head);
            }
        }
        let (action, held) = (self.store.action(module), self.store.held(module));
        // A module may have been removed since its last step.
        let Some(seat) = self.seats.get(module) else { return Ok(()) };
        seat.update(|v| {
            // A new arrival on an earlier hub must not displace a message
            // already shown by peek, unless it was consumed or discarded.
            v.peeked.retain(|input| {
                let shown = &v.heads[input];
                let Some(next) = heads.get_mut(input) else { return false };
                if next.token != shown.token {
                    if !self.store.has_head(module, input, &shown.token) {
                        return false;
                    }
                    *next = shown.clone();
                }
                true
            });
            v.action = action;
            v.held = held;
            if v.generation != s.generation {
                v.due = None;
            }
            v.generation = s.generation;
            v.version = s.version;
            v.state = s.state;
            v.ready = s.ready;
            v.writable = s.writable;
            let mut inputs = Vec::new();
            if let Some(output) = s.reply_outputs.first() {
                for (input, head) in &heads {
                    if self.store.can_reply(module, output, input, &head.token) {
                        inputs.push(input.clone());
                    }
                }
            }
            v.reply = ReplyPorts { inputs, outputs: s.reply_outputs };
            v.heads = heads;
            v.unsaved_heads = unsaved_heads;
        });
        Ok(())
    }

    /// Does a little work that nobody waits for: gives up late actions and
    /// deletes parts of attachments. Returns whether there was any.
    fn tidy(&mut self) -> Result<bool, StoreError> {
        if self.tidy_after.is_some_and(|t| t > Instant::now()) {
            return Ok(false);
        }
        self.tidy_after = None;
        let late = self.store.next_expiry() == Some(Duration::ZERO);
        let result = if late {
            self.expire()
        } else if let Some((module, &generation)) = self.retry_upload_release.first_key_value() {
            self.store.release_uploads(module, generation).map(|()| {
                self.retry_upload_release.pop_first();
                true
            })
        } else {
            self.store.collect_garbage()
        };
        match result {
            Ok(true) => {
                self.check_storage_limit()?;
                Ok(true)
            }
            Err(e) if e.is_temporary() => {
                self.counters.failed += 1;
                self.tidy_after = Some(Instant::now() + TIDY_BACKOFF);
                Ok(false)
            }
            other => other,
        }
    }

    fn expire(&mut self) -> Result<bool, StoreError> {
        self.release()?;
        for module in self.store.expire_actions(&BTreeSet::new())? {
            self.refresh(&module)?;
        }
        Ok(true)
    }

    /// Only the writer can save the source before another arrival changes it.
    pub(crate) fn peek(
        &mut self,
        module: &str,
        generation: u64,
        input: &str,
    ) -> Result<(Option<Arc<Arrival>>, u64), Rejection> {
        let seat = self.seats.get(module).filter(|s| s.view.borrow().generation == generation);
        let Some(seat) = seat.cloned() else {
            return Err(Rejection::new(ErrorCode::Fenced, "this process has been replaced"));
        };
        if let Some(answer) = seat.peek(input) {
            return Ok(answer);
        }
        let token = seat.view.borrow().heads[input].token.clone();
        self.store.remember_head(module, input, &token).map_err(|e| unavailable(&e))?;
        seat.view.send_if_modified(|v| {
            v.unsaved_heads.remove(input);
            false
        });
        self.check_storage_limit().map_err(|e| unavailable(&e))?;
        Ok(seat.peek(input).expect("the choice was saved"))
    }

    /// The writer decides which came first, delivery or expiry. Once the
    /// action has been given out, even a worker restart cannot undo that.
    pub(crate) fn give_action(&mut self, module: &str, generation: u64) -> Result<View, Rejection> {
        if self.store.next_expiry() == Some(Duration::ZERO) {
            self.expire().map_err(|e| unavailable(&e))?;
        }
        let seat = self.seats.get(module).filter(|s| s.view.borrow().generation == generation);
        let Some(seat) = seat else {
            return Err(Rejection::new(ErrorCode::Fenced, "this process has been replaced"));
        };
        let view = seat.read();
        if let Some(action) = view.action.as_ref().filter(|a| a.can_expire()) {
            let saved = self.store.acknowledge_action(module, &action.token);
            if !saved.map_err(|e| unavailable(&e))? {
                return Err(Rejection::new(ErrorCode::Busy, "the action has changed"));
            }
            // Its deadline is not visible to the module. Leave the clock alone.
            seat.view.send_if_modified(|v| {
                v.action = self.store.action(module);
                false
            });
        }
        Ok(view)
    }

    fn look_for_missed_work(&mut self) {
        let modules: Vec<String> = self.seats.keys().cloned().collect();
        for module in modules {
            if !self.held
                && !self.waiting[1].contains_key(&module)
                && self.store.can_exchange(&module)
            {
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
        self.retry_upload_release.remove(module);
        self.refresh(module)?;
        self.check_storage_limit()?;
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
        match change {
            dolly_store::Change::Reconnect { .. } => self.reseat()?,
            dolly_store::Change::Pause { .. } => {
                for name in self.seats.keys() {
                    self.refresh_values(name)?;
                }
            }
            dolly_store::Change::Configure { .. } => self.show_writable()?,
            dolly_store::Change::Request { module, .. } => self.refresh(module)?,
            _ => {}
        }
        self.check_storage_limit()?;
        self.offer_exchanges();
        Ok(outcome)
    }

    fn offer_exchanges(&mut self) {
        let modules: Vec<String> = self.seats.keys().cloned().collect();
        for module in modules {
            self.offer(&module);
        }
    }

    /// Follows a change of the connections: modules appear and disappear, and
    /// the others may see other messages.
    fn reseat(&mut self) -> Result<(), StoreError> {
        let names: BTreeSet<String> = self.store.modules().map(String::from).collect();
        let gone: Vec<String> =
            self.seats.keys().filter(|n| !names.contains(*n)).cloned().collect();
        for name in gone {
            self.private.remove(&name).expect("no ticket is out between two steps");
            self.exchange.remove(&name).expect("no ticket is out between two steps");
            self.pending.remove(&name);
            self.retry_upload_release.remove(&name);
            // No process has generation zero. Invalidate even a connection
            // that outlives its module and sees its name used again.
            if let Some(seat) = self.seats.remove(&name) {
                seat.update(|v| v.generation = 0);
            }
            for waiting in &mut self.waiting {
                waiting.remove(&name);
            }
        }
        for name in &names {
            if !self.seats.contains_key(name) {
                self.private.register(name.clone(), 1).expect("is new");
                self.exchange.register(name.clone(), 1).expect("is new");
                self.exchange.allow(name, !self.held).expect("just registered");
                self.seats.insert(name.clone(), Seat::new(name, &self.store)?);
            }
            self.refresh_values(name)?;
            self.refresh(name)?;
        }
        *self.shared.write().expect("no panic while held") = self.seats.clone();
        Ok(())
    }

    /// Prepares a change of the connections, see [`Store::drain`]. Returns what
    /// is still in the way.
    pub fn drain(&mut self, graph: &Graph) -> Result<Vec<String>, StoreError> {
        self.prepare_change(graph, &self.store.limits().clone(), false)
    }

    pub(crate) fn prepare_change(
        &mut self,
        graph: &Graph,
        limits: &Limits,
        discard: bool,
    ) -> Result<Vec<String>, StoreError> {
        let left = self.store.prepare_change(graph, limits, discard)?;
        self.show_writable()?;
        Ok(left)
    }

    /// Gives up a change that was prepared.
    pub fn unseal(&mut self) -> Result<(), StoreError> {
        self.store.unseal();
        self.offer_exchanges();
        self.show_writable()
    }

    /// A change to one module's state can block or unblock every sender.
    fn check_storage_limit(&mut self) -> Result<(), StoreError> {
        let full = self.store.is_full()?;
        if full != self.full {
            self.show_writable()?;
            self.full = full;
        }
        Ok(())
    }

    fn show_writable(&mut self) -> Result<(), StoreError> {
        let modules: Vec<String> = self.seats.keys().cloned().collect();
        for module in modules {
            self.refresh_writable(&module)?;
        }
        Ok(())
    }

    fn refresh_writable(&mut self, module: &str) -> Result<(), StoreError> {
        let snapshot = self.store.snapshot(module)?;
        let changed = {
            let v = self.seats[module].view.borrow();
            v.writable != snapshot.writable || v.reply.outputs != snapshot.reply_outputs
        };
        if changed {
            self.refresh(module)?;
        }
        Ok(())
    }

    /// Stops all further exchanges. Commits are still accepted.
    pub fn hold(&mut self) {
        self.held = true;
        self.waiting[1].clear();
        for module in self.seats.keys() {
            self.exchange.allow(module, false).expect("known module");
        }
    }

    pub fn status(&self, module: &str, reference: &str) -> Result<MessageStatus, StoreError> {
        self.store.status(module, reference)
    }

    fn cleanup_pending(&self) -> bool {
        !self.retry_upload_release.is_empty() || self.store.has_garbage()
    }

    /// Cleanup may still make a waiting output writable.
    pub fn is_quiet(&self) -> bool {
        self.pending.is_empty()
            && !self.cleanup_pending()
            && (self.held
                || (self.store.next_paced_exchange().is_none()
                    && !self.seats.keys().any(|m| self.store.can_exchange(m))))
    }
}
