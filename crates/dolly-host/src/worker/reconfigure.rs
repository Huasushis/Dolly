//! Changing the configuration while the instance runs.
//!
//! 1. *Check.* The new configuration is compiled, packages are verified and
//!    everything new that modules need, such as listeners, is prepared. All
//!    that can be refused is refused here.
//! 2. *Drain.* If connections change, outputs that would send messages the old
//!    way accept nothing for a moment, until the messages already on that way
//!    are consumed.
//! 3. *Suspend.* Processes that have to know about the change are ended.
//!    Everybody else continues.
//! 4. *Commit.* One transaction makes the whole change effective.
//! 5. *Continue.* Processes are started again with their new assignment.
//!
//! Until the commit the change can be given up, and then everything is as it
//! was. The main loop calls [`Worker::advance`] again and again, so that the
//! worker keeps answering in the meantime.

use super::{Worker, connected, status_of};
use crate::control::{Configure, Refusal, refuse};
use crate::grants;
use crate::instance::{self, Configuration, Proposal};
use crate::supervisor::{Assignment, Directive, STOP_GRACE};
use dolly_config::{Deployment, Template};
use dolly_store::Operation;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

type Answer = std::result::Result<Value, Refusal>;

/// Time for draining if the request does not say otherwise, in seconds.
const DRAIN_SECONDS: u64 = 10;
const LONGEST_DRAIN: u64 = 600;
/// The main loop looks this often whether a step is finished.
pub(super) const LOOK_AGAIN: Duration = Duration::from_millis(10);

pub(super) struct Reconfiguration {
    operation: Operation,
    proposal: Box<Proposal>,
    /// Modules whose process ends, because it is replaced or removed.
    suspended: Vec<String>,
    assignments: BTreeMap<String, Assignment>,
    deployment: Deployment,
    discard: bool,
    prepared: Option<dolly_store::Change>,
    /// Of the current step.
    deadline: Instant,
    seconds: u64,
    pub(super) reply: Option<oneshot::Sender<Answer>>,
}

impl Worker {
    /// Compares a template with the current configuration.
    pub(super) async fn propose(
        &self,
        base: u64,
        template: Value,
        deployment: &Deployment,
    ) -> Result<Proposal, Refusal> {
        let template: Template = crate::control::parse(template)?;
        // Packages may have been installed since this process started.
        let library = self.library.reopen().or_else(|e| refuse("REFUSED", e.0))?;
        let proposed = self.engine.call(move |e| instance::propose(e.store(), &template, &library));
        let mut proposal = match proposed.await {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return refuse("REFUSED", e.0),
            Err(_) => return refuse("STOPPING", "the writer thread has stopped"),
        };
        if base != proposal.base {
            return refuse("STALE", format!("the configuration is at version {}", proposal.base));
        }
        self.assign(&mut proposal, deployment).or_else(|e| refuse("REFUSED", e.0))?;
        Ok(proposal)
    }

    /// Works out what every module gets. Adds modules to the proposal that are
    /// given something else by the deployment file.
    fn assign(
        &self,
        proposal: &mut Proposal,
        deployment: &Deployment,
    ) -> crate::Result<BTreeMap<String, Assignment>> {
        let library = self.library.reopen()?;
        let bindings = deployment.bind(&proposal.plan, &library)?;
        grants::check_services(&bindings, self.method.confine.is_some())?;
        let protected = [self.instance.root.as_path(), library.root()];
        let groups = self.method.groups.as_ref();
        let mut given = grants::prepare(bindings, &protected, groups, &self.given)?;
        let before = self.given.iter().map(|(name, g)| (name.clone(), g.grants.clone())).collect();
        let after = given.iter().map(|(name, g)| (name.clone(), g.grants.clone())).collect();
        proposal.grants = instance::changed_grants(&before, &after);
        let mut assignments = BTreeMap::new();
        for (name, module) in &proposal.plan.modules {
            let package = library.find(&module.package, Some(&module.release))?.clone();
            if package.digest != module.digest {
                return crate::fail(format!(
                    "installed package for module {name} changed during planning"
                ));
            }
            let given = given.remove(name).expect("one for each module");
            let before = self.given.get(name);
            if before.is_some_and(|g| g.grants != given.grants) && !proposal.replaced.contains(name)
            {
                proposal.replaced.push(name.clone());
            }
            if proposal.releases.contains(name) || proposal.added.contains(name) {
                library.verify(&package)?;
            }
            let assignment = Assignment {
                package,
                module: module.clone(),
                cfg: proposal.base + 1,
                rev: proposal.plan.graph.rev,
                connected: connected(&proposal.plan.graph, name),
                given,
            };
            assignments.insert(name.clone(), assignment);
        }
        proposal.replaced.sort();
        Ok(assignments)
    }

    /// Checks a change and starts to carry it out.
    pub(super) async fn reconfigure(
        &mut self,
        operation: Operation,
        c: Configure,
    ) -> Result<(), Refusal> {
        let deployment = c.deployment.unwrap_or_else(|| self.deployment.clone());
        let mut proposal = self.propose(c.base, c.template, &deployment).await?;
        if c.packages.as_ref().is_some_and(|p| p != &proposal.packages) {
            return refuse("STALE", "the installed packages have changed since the plan was made");
        }
        if let Some(difference) = &proposal.connections
            && !c.connections
        {
            let text = format!(
                "this changes the connections (added {}, removed {}); review and confirm it",
                difference.added.len(),
                difference.removed.len()
            );
            return refuse("NEEDS_CONFIRMATION", text);
        }
        let seconds = c.within.unwrap_or(DRAIN_SECONDS);
        if seconds > LONGEST_DRAIN {
            return refuse("BAD_FIELDS", format!("\"within\" is limited to {LONGEST_DRAIN}"));
        }
        let assignments =
            self.assign(&mut proposal, &deployment).or_else(|e| refuse("REFUSED", e.0))?;
        self.reconfiguration = Some(Reconfiguration {
            operation,
            suspended: proposal.replaced.iter().chain(&proposal.removed).cloned().collect(),
            proposal: Box::new(proposal),
            assignments,
            deployment,
            discard: c.discard,
            prepared: None,
            deadline: Instant::now() + Duration::from_secs(seconds),
            seconds,
            reply: None,
        });
        Ok(())
    }

    /// Carries out what is possible now of a change in progress.
    pub(super) async fn advance(&mut self) {
        let Some(mut r) = self.reconfiguration.take() else { return };
        match self.is_prepared(&mut r).await {
            Ok(false) => self.reconfiguration = Some(r),
            Ok(true) => {
                let reply = r.reply.take();
                let suspended = r.suspended.clone();
                let answer = self.make_effective(r).await;
                if answer.is_err() {
                    self.give_up(&suspended).await;
                }
                reply.map(|r| r.send(answer));
            }
            Err(refusal) => self.abandon(r, refusal).await,
        }
    }

    /// Gives up a change in progress. Nothing has changed.
    pub(super) async fn abandon(&mut self, r: Reconfiguration, refusal: Refusal) {
        self.give_up(&r.suspended).await;
        r.reply.map(|reply| reply.send(Err(refusal)));
    }

    async fn give_up(&self, suspended: &[String]) {
        let _ = self.on_store(|e| e.unseal()).await;
        for name in suspended {
            self.supervised[name].resume(false);
        }
    }

    /// Whether nothing is in the way of the commit any more.
    async fn is_prepared(&self, r: &mut Reconfiguration) -> Result<bool, Refusal> {
        if r.prepared.is_none() {
            let graph = r.proposal.plan.graph.clone();
            let limits = r.proposal.plan.limits.clone();
            let discard = r.discard;
            let left = self.on_store(move |e| e.prepare_change(&graph, &limits, discard)).await?;
            if !left.is_empty() && Instant::now() < r.deadline {
                return Ok(false);
            }
            if !left.is_empty() {
                let text = format!(
                    "these messages were not consumed in {} s: {}",
                    r.seconds,
                    left.join("; ")
                );
                return refuse("NOT_DRAINED", text);
            }
            // Create data and cache directories before suspending anybody.
            // After commit, installing the new supervisors cannot fail on I/O.
            let root = self.instance.root.clone();
            let proposal = r.proposal.clone();
            let prepared = self
                .engine
                .call(move |e| instance::change_for(&root, e.store(), &proposal, discard))
                .await;
            r.prepared = Some(match prepared {
                Ok(Ok(change)) => change,
                Ok(Err(e)) => return refuse("REFUSED", e.0),
                Err(_) => return refuse("STOPPING", "the writer thread has stopped"),
            });
            for name in &r.suspended {
                let _ = self.supervised[name].directives.send(Directive::Suspend);
            }
            r.deadline = Instant::now() + STOP_GRACE * 3;
        }
        let running = |name: &&String| !status_of(&self.supervised[*name]).suspended;
        match r.suspended.iter().find(running) {
            None => Ok(true),
            Some(_) if Instant::now() < r.deadline => Ok(false),
            Some(name) => refuse("FAILED", format!("the process of module {name} did not end")),
        }
    }

    async fn make_effective(&mut self, r: Reconfiguration) -> Answer {
        let Reconfiguration { operation, proposal, mut assignments, deployment, prepared, .. } = r;
        let change = prepared.expect("prepared before suspending");
        let result = json!({
            "cfg": proposal.base + 1, "rev": proposal.plan.graph.rev, "added": proposal.added,
            "removed": proposal.removed, "replaced": proposal.replaced,
        });
        let summary = proposal;
        let changed = self.engine.call(move |e| -> crate::Result<(Value, Configuration)> {
            let done = e.control(Some(&operation), &change, result)?;
            Ok((done.result, Configuration::read(e.store())?))
        });
        let (result, configuration) = match changed.await {
            Ok(Ok(changed)) => changed,
            Ok(Err(e)) => return refuse("REFUSED", e.0),
            Err(_) => return refuse("STOPPING", "the writer thread has stopped"),
        };
        let old = std::mem::replace(&mut self.configuration, configuration);
        self.deployment = deployment;
        self.cfg = summary.base + 1;
        self.rev = summary.plan.graph.rev;
        for name in &summary.removed {
            // Its supervisor notices that nobody can give it directives.
            self.supervised.remove(name);
            self.given.remove(name);
        }
        for name in self.configuration.modules.keys().cloned().collect::<Vec<_>>() {
            let assignment = assignments.remove(&name).expect("one for each module");
            let given = assignment.given.clone();
            let before = self.given.insert(name.clone(), given.clone());
            let Some(s) = self.supervised.get_mut(&name) else {
                self.supervise(&name, assignment);
                continue;
            };
            s.reach = given.reach;
            s.on_demand = assignment.is_on_demand();
            // A reason why a module that has failed may work now.
            let revive = old.modules.get(&name) != Some(&assignment.module)
                || before.is_some_and(|g| g.grants != given.grants);
            let _ = s.directives.send(Directive::Assign(Box::new(assignment)));
            if summary.replaced.contains(&name) {
                s.resume(revive);
            }
        }
        if let Ok(library) = self.library.reopen() {
            self.library = library;
        }
        Ok(result)
    }
}
