//! How one step of a flow is run, and a driver that runs a whole flow without
//! a window.
//!
//! Two layers. The step layer — when a step needs approval, what it proposes,
//! which steps Settings leaves nothing to run with, how a step's result lands
//! in the run — is shared by every driver: the window's `drive`, and `Run`
//! below. The window keeps its own loop around these, because it waits on
//! buttons, streams logs into signals and races each step against Skip; none
//! of that has a meaning without a window.
//!
//! `Run` is the other layer: a flow driven a call at a time, stopping at each
//! approval and carried on only by `decide`. It is what `gitagent mcp` and
//! `gitagent run` both drive, so the two cannot drift apart on what a step
//! does or what a trusted run lets through.

use super::flow::{self, StepFailure, StepOutcome};
use super::flowdef::FlowBook;
use super::graph::{
    Graph, NodeKind, NodeSpec, NodeStatus, ProposalItem, Remedy, RunState, Step, LATER, LOOK_AGAIN,
    REVIEW_AGAIN,
};
use super::llm::LlmConfig;
use super::{busy, forge, git, live, probe, release, store, trusted};
use crate::telemetry;

// ── One step ──────────────────────────────────────────────────────────────

/// Whether this step stops for a person before it runs. A gated step with
/// nothing to act on — no notes written, a first commit with no PR to open —
/// runs straight through.
pub fn needs_approval(node: &NodeSpec, state: &RunState) -> bool {
    node.requires_approval && !flow::nothing_to_approve(node, &state.resolved_for(node))
}

/// What a gated step will do, read before the run stops on it.
pub struct Proposal {
    pub proposal: String,
    pub items: Vec<ProposalItem>,
    pub preview_diff: String,
}

impl Proposal {
    /// Read from the state the step itself will see — otherwise the proposal
    /// quotes one node's `commit_subject` and the commit uses another's.
    pub async fn read(node: &NodeSpec, repo: &str, resolved: &RunState) -> Self {
        Proposal {
            proposal: flow::proposal(node, resolved),
            items: flow::proposal_items(node, resolved),
            preview_diff: flow::diff_preview(node, repo, resolved)
                .await
                .unwrap_or_default(),
        }
    }

    /// Puts the proposal on the node and parks the run there.
    pub fn post(self, state: &mut RunState, node: &str) {
        let entry = state.runs.entry(node.into()).or_default();
        entry.proposal = self.proposal;
        entry.items = self.items;
        entry.preview_diff = self.preview_diff;
        entry.posted_at = Some(std::time::SystemTime::now());
        state.set_status(node, NodeStatus::AwaitingApproval);
    }
}

/// Settles a step that has nothing to do, and says whether it did: one that
/// Settings leaves nothing to run with, or one that commits made outside
/// GitAgent leave without a job. Such a step is bypassed rather than failed:
/// the steps behind it wait on it, and a step with nothing to do must not
/// stop them.
pub fn bypass_unneeded(state: &mut RunState, node: &NodeSpec, cfg: &LlmConfig) -> bool {
    let bypass = |state: &mut RunState, summary: String, log: String| {
        state.set_status(&node.id, NodeStatus::Bypassed);
        let entry = state.runs.entry(node.id.clone()).or_default();
        entry.summary = summary;
        entry.log = log;
    };
    // Committed in a terminal: the message is the one written there, and the
    // tests guard history that is already written. CI runs them on the pull
    // request, so nothing is lost by not running them a second time here.
    if node.step == Step::DraftCommit && flow::only_push_left(state) {
        bypass(
            state,
            "skipped \u{2014} already committed".into(),
            "The commits on this branch were made outside GitAgent, so their \
             messages are already written. Nothing was drafted."
                .into(),
        );
        return true;
    }
    if node.step == Step::RunTests && flow::committed_by_hand(state) {
        bypass(
            state,
            "skipped \u{2014} already committed".into(),
            "The commits on this branch were made outside GitAgent, so there is no \
             commit left for the tests to hold back. CI runs them on the pull request."
                .into(),
        );
        return true;
    }
    // A model step on an install with no model never calls one: it writes
    // what can be derived from the diff and is marked skipped.
    if node.kind == NodeKind::Model && !cfg.uses_model() {
        let stand_in = flow::without_model(node, state);
        for (k, v) in stand_in.artifacts {
            state
                .artifacts
                .insert(super::graph::qualified(&node.id, &k), v.clone());
            state.artifacts.insert(k, v);
        }
        bypass(state, stand_in.summary, stand_in.log);
        return true;
    }
    if node.step == Step::Lenses && !cfg.lenses.any() {
        bypass(
            state,
            "skipped \u{2014} no focused review turned on".into(),
            "No focused review is turned on in Settings, so none ran. Turn on \
             alignment, security or architecture under Model provider \u{2192} \
             Focused reviews to have every pull request checked for it."
                .into(),
        );
        return true;
    }
    if node.step == Step::SecondOpinion && !cfg.second_config().uses_model() {
        bypass(
            state,
            "skipped \u{2014} no second reviewer chosen".into(),
            "No second reviewer is chosen in Settings, so nothing gave a second \
             opinion. Pick one under Model provider \u{2192} Second reviewer to have \
             every pull request reviewed twice."
                .into(),
        );
        return true;
    }
    false
}

/// Writes a finished step's result into the run.
pub fn settle(
    state: &mut RunState,
    graph: &Graph,
    node: &str,
    result: Result<StepOutcome, StepFailure>,
) {
    state.clear_later(node);
    match result {
        // The pull request moved on under the merge: round again, on what it
        // is now.
        Ok(outcome) if outcome.artifacts.iter().any(|(k, _)| k == LOOK_AGAIN) => {
            state.artifacts.extend(outcome.artifacts);
            state.artifacts.remove(LOOK_AGAIN);
            state.look_again(node, graph);
            let entry = state.runs.entry(node.into()).or_default();
            entry.summary = outcome.summary;
            entry.log = outcome.log;
        }
        // It stood aside: back in the queue, behind the steps that can go.
        Ok(outcome) if outcome.artifacts.iter().any(|(k, _)| k == LATER) => {
            state.artifacts.extend(outcome.artifacts);
            state.artifacts.insert(LATER.into(), node.into());
            if state.artifacts.remove(REVIEW_AGAIN).is_some() {
                state.review_again(graph);
            }
            state.set_status(node, NodeStatus::Pending);
            let entry = state.runs.entry(node.into()).or_default();
            entry.summary = outcome.summary;
            entry.log = outcome.log;
            // The steps after it may be dead already, and with them the wait.
            state.propagate_block(graph);
        }
        Ok(outcome) => {
            let nothing = outcome.nothing_to_do;
            for (k, v) in outcome.artifacts {
                state.artifacts.insert(k, v);
            }
            state.set_status(
                node,
                if nothing {
                    NodeStatus::Skipped
                } else {
                    NodeStatus::Done
                },
            );
            let entry = state.runs.entry(node.into()).or_default();
            entry.summary = outcome.summary;
            entry.log = outcome.log;
            entry.remedies = outcome.remedies;
            // A step may offer files for deselection (scan does), and a
            // re-run must not silently restore ones already dropped.
            if !outcome.items.is_empty() {
                entry.items = outcome.items;
            }
            // Nothing to do is still nothing downstream can build on.
            if nothing {
                state.propagate_block(graph);
            }
        }
        Err(failure) => {
            state.set_status(node, NodeStatus::Failed);
            let entry = state.runs.entry(node.into()).or_default();
            entry.summary = flow::failure_summary(&failure.message);
            entry.log = failure.message;
            entry.remedies = failure.remedies;
            // A failure stays local: only what depends on this node is blocked.
            state.propagate_block(graph);
        }
    }
}

/// The way on a trusted run presses itself on `node`, now settled green with
/// nothing to do — see `Remedy::trusted_presses` — with its place among the
/// step's buttons. `None` once pressed, or when there is none.
pub fn trusted_press(state: &RunState, node: &str) -> Option<(usize, Remedy)> {
    if state.status(node) != NodeStatus::Skipped {
        return None;
    }
    state
        .runs
        .get(node)?
        .remedies
        .iter()
        .enumerate()
        .find(|(_, r)| r.trusted_presses && !r.done && !r.running && !r.failed)
        .map(|(i, r)| (i, r.clone()))
}

/// Runs `remedy` in `repo`: whether it worked, and what it printed.
pub async fn press(repo: &str, remedy: &Remedy) -> (bool, String) {
    let args: Vec<&str> = remedy.args.iter().map(String::as_str).collect();
    match git::run(repo, &remedy.program, &args).await {
        Ok(out) => (
            true,
            if out.trim().is_empty() {
                "done".into()
            } else {
                out
            },
        ),
        Err(e) => (false, e),
    }
}

/// Writes what pressing `node`'s button `index` gave into the run, saying
/// who pressed it, as an approval answered by trust says it.
pub fn pressed(
    state: &mut RunState,
    node: &str,
    index: usize,
    (ok, output): (bool, String),
    by: &str,
) {
    let Some(run) = state.runs.get_mut(node) else {
        return;
    };
    if let Some(r) = run.remedies.get_mut(index) {
        r.running = false;
        r.done = ok;
        r.failed = !ok;
        r.output = output;
        if ok {
            run.log = format!("{}\n\n{}: pressed by {by}.", run.log, r.label);
            run.summary = format!("{} \u{2014} done by {by}", r.label);
        }
    }
}

/// Tells the usage statistics how a run ended, if it ended — a run that
/// stopped with work still pending has not produced an outcome yet.
///
/// Gated on `telemetry::active()` before doing anything, including the git
/// call that names the forge: with statistics off this costs nothing.
pub async fn report_finished(repo: &str, flow: &str, graph: &Graph, state: &RunState) {
    if !telemetry::active() || !state.is_finished(graph) {
        return;
    }
    let statuses: Vec<NodeStatus> = graph.nodes.iter().map(|n| state.status(&n.id)).collect();
    let forge = match git::remote_url(repo).await {
        Some(url) => forge::detect(&url),
        None => forge::Forge::None,
    };
    telemetry::record(telemetry::Event::flow_finished(
        flow,
        telemetry::outcome_of(&statuses),
        &forge,
        store::load_settings_for(Some(repo)).kind,
    ));
    // A finished run is the moment worth getting to the server promptly;
    // detached so the run never waits on the network.
    tokio::spawn(telemetry::flush());
}

// ── A flow, without a window ──────────────────────────────────────────────

/// What a driver without a window hears while a run moves, for a terminal to
/// show it as it happens — and for `gitagent mcp` to pass on as progress
/// notifications, when the client asked for them with its call.
pub enum Progress<'a> {
    /// A step has started.
    Step(&'a NodeSpec),
    /// A line of a running step's output.
    Line(&'a str),
    /// A step has settled, one way or another.
    Settled(&'a NodeSpec, &'a RunState),
    /// A trusted run approved this step itself.
    Trusted(&'a NodeSpec),
}

/// One flow being run for one repository.
pub struct Run {
    pub repo: String,
    pub flow: String,
    pub graph: Graph,
    pub state: RunState,
    /// Started as a trusted run: approvals it would let through are answered
    /// here, by the same rules as the window's. Cleared at the first hold,
    /// as there — from then on the run is the person's again.
    pub trusted: bool,
    /// Steps approved on the strength of trust, not a person — said in the
    /// report, so the driver can tell its user what went through.
    pub approved_by_trust: Vec<String>,
    /// Why a trusted run stopped where it did.
    pub held: Option<String>,
    /// Driven from a terminal: an open window says to answer it there.
    pub terminal: bool,
    pub progress: fn(Progress<'_>),
    /// This repository, held for as long as the run is going — see
    /// `services::busy`. Let go the moment the run ends.
    pub claim: Option<busy::Claim>,
    /// The flow and pull request to go back to once this flow finishes
    /// cleanly, trusted or not: set when this run is the fix a failed run
    /// offered — Commit → PR for a merge refused over uncommitted changes.
    pub then: Option<(String, String)>,
}

/// Where a trusted run goes after a flow it finished.
pub enum Next {
    /// On into this flow, scoped to this pull request (empty for none).
    Flow(String, String),
    /// Nowhere, and why when there is something to say.
    Stop(Option<String>),
}

/// The path as the app keys repositories, so a run here is the same
/// repository the window shows.
pub fn repo_path(raw: &str) -> Result<String, String> {
    let path = dunce::canonicalize(raw).map_err(|e| format!("{raw}: {} ({e})", io_reason(&e)))?;
    if !path.join(".git").exists() {
        return Err(format!("{} is not a git repository", path.display()));
    }
    Ok(path.to_string_lossy().into_owned())
}

/// Why a path could not be opened, in English. The OS text that follows it
/// in brackets comes in the system's display language — French on a French
/// Windows — and the model reading the reply should not have to translate.
fn io_reason(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match e.kind() {
        NotFound => "path not found",
        PermissionDenied => "permission denied",
        NotADirectory => "not a folder",
        InvalidFilename => "not a valid path",
        _ => "could not open",
    }
}

/// The flow in `repo` that answers `need`, as a trusted run would pick it:
/// what a fix that is a flow of its own runs.
pub fn flow_for(repo: &str, need: probe::Need) -> Option<String> {
    let hidden = store::load_repo_flows().hidden_for(repo);
    FlowBook::load()
        .runnable_for(&hidden)
        .into_iter()
        .find(|f| f.answers(need))
        .map(|f| f.id.clone())
}

/// How the run view names the flow a run goes on to: its label, and the pull
/// request when there is one — "Review → Merge #145".
pub fn then_label(book: &FlowBook, flow: &str, pr: &str) -> String {
    let label = book
        .get(flow)
        .map(|f| f.label.clone())
        .unwrap_or_else(|| flow.to_string());
    match pr {
        "" => label,
        pr => format!("{label} #{pr}"),
    }
}

/// What a run started as a fix says of the flow it goes on to, in the run
/// view's head and in the MCP report alike.
#[derive(Clone, PartialEq, Debug)]
pub struct ThenNote {
    /// "then Review → Merge #145", "went on to …", "… did not start" or
    /// "… will not follow".
    pub text: String,
    /// The sentence behind it: what happened, and what is left to the person.
    pub why: String,
    /// The flow is not coming: the person starts it themselves.
    pub off: bool,
}

/// The note for `state`, or `None` when it was not started as a fix.
/// `finished` is the caller's: the run view does not call a run finished
/// while a step that may still run is pending.
pub fn then_note(state: &RunState, graph: &Graph, finished: bool) -> Option<ThenNote> {
    let then = state.then();
    if then.is_empty() {
        return None;
    }
    let note = |text: String, why: String, off: bool| ThenNote { text, why, off };
    // Checked first: a rejection leaves the later steps unrun, so such a run
    // is never called finished, and the flow after it is off all the same.
    Some(if !trusted::may_continue(state, graph) {
        note(
            format!("{then} will not follow"),
            format!(
                "This flow stopped before finishing, so {then} was not started. \
                 Start it yourself once this is sorted out."
            ),
            true,
        )
    } else if !finished {
        note(
            format!("then {then}"),
            format!("Started as a fix: once this flow finishes, {then} starts on its own."),
            false,
        )
    } else {
        match state.then_outcome() {
            // Finished, and the next flow is a moment from starting.
            "" => note(
                format!("then {then}"),
                format!("This flow finished; {then} is starting."),
                false,
            ),
            super::graph::THEN_STARTED => note(
                format!("went on to {then}"),
                format!("This flow finished, so {then} started after it."),
                false,
            ),
            why => note(
                format!("{then} did not start"),
                format!(
                    "This flow finished, but {then} could not start: {why}. Start it yourself."
                ),
                true,
            ),
        }
    })
}

impl Run {
    pub fn new(repo: String, flow: String, graph: Graph, state: RunState, trusted: bool) -> Self {
        Run {
            repo,
            flow,
            graph,
            state,
            trusted,
            approved_by_trust: vec![],
            held: None,
            terminal: false,
            progress: |_| {},
            claim: None,
            then: None,
        }
    }

    /// The flow `flow_id`, set up for `repo` (as `repo_path` gives it) and
    /// not yet started, with the repository claimed for it — refused while
    /// another run, in any GitAgent process, has it.
    pub fn prepare(
        repo: &str,
        flow_id: &str,
        pr: &str,
        trusted: bool,
        by: busy::By,
    ) -> Result<Self, String> {
        let book = FlowBook::load();
        let hidden = store::load_repo_flows().hidden_for(repo);
        let def = book
            .runnable_for(&hidden)
            .into_iter()
            .find(|f| f.id == flow_id)
            .cloned()
            .ok_or(format!("no flow {flow_id} for this repository"))?;
        let graph = def.to_graph();
        let mut state = RunState::fresh(&graph);
        state.started = true;
        if !pr.is_empty() {
            state
                .artifacts
                .insert("selected_pr_number".into(), pr.into());
        }
        let claim = busy::claim(repo, &def.label, by)?;
        let mut run = Run::new(repo.into(), def.id, graph, state, trusted);
        run.claim = Some(claim);
        Ok(run)
    }

    /// Answered by trust: asked for when the run started, or "Trust all"
    /// turned on in the window, re-read at every step so turning it off there
    /// takes effect here too. A hold ends a trusted run's trust, but not
    /// Trust all's: that one is not to ask again after the one answer it
    /// could not give itself.
    pub fn trusting(&self) -> bool {
        self.trusting_with(store::trust_all())
    }

    /// `trusting`, with Trust all given rather than read from disk.
    pub fn trusting_with(&self, trust_all: bool) -> bool {
        trust_all || (self.held.is_none() && self.trusted)
    }

    /// The step stopped at an approval, if one is.
    pub fn waiting(&self) -> Option<NodeSpec> {
        self.graph
            .nodes
            .iter()
            .find(|n| self.state.status(&n.id) == NodeStatus::AwaitingApproval)
            .cloned()
    }

    pub fn is_finished(&self) -> bool {
        self.state.is_finished(&self.graph)
    }

    /// Where a trusted run that just finished this flow goes next.
    pub async fn next(&self) -> Next {
        // A fix goes back to the run it fixed whether or not it is trusted:
        // that is what running it as the fix asked for. Not after a failure
        // or a rejection — what that run was waiting on did not happen.
        if let Some((flow, pr)) = &self.then {
            return if self.is_finished() && trusted::may_continue(&self.state, &self.graph) {
                Next::Flow(flow.clone(), pr.clone())
            } else {
                Next::Stop(None)
            };
        }
        if !self.trusting()
            || !self.is_finished()
            || !trusted::may_continue(&self.state, &self.graph)
        {
            return Next::Stop(None);
        }
        let status = probe::probe(&self.repo).await;
        let hidden = store::load_repo_flows().hidden_for(&self.repo);
        let book = FlowBook::load();
        match trusted::next_flow(&book, &status, &hidden) {
            // The same flow on the same pull request again means this one did
            // not move the repository on; what is left needs a person.
            Some((flow, pr))
                if flow == self.flow && pr == self.state.artifact("selected_pr_number") =>
            {
                Next::Stop(None)
            }
            Some((flow, pr)) => Next::Flow(flow, pr),
            None => Next::Stop(trusted::why_stopped(&book, &status, &hidden)),
        }
    }

    /// The person's answer to the step the run is waiting on, then on to the
    /// next stop. `exclude` leaves offered files out of what is approved.
    pub async fn decide(&mut self, approved: bool, exclude: &[String]) -> Result<(), String> {
        let node = self
            .waiting()
            .ok_or("this run is not waiting on an approval")?;
        // An exclusion that matches nothing on offer is refused rather than
        // dropped: the user unchecked that file, and approving anyway would
        // commit it. Scan is where this bites — its files are only offered at
        // the commit step, once scan has found them.
        let offered: Vec<String> = self
            .state
            .runs
            .get(&node.id)
            .map(|r| r.items.iter().map(|i| i.key.clone()).collect())
            .unwrap_or_default();
        let unknown: Vec<&String> = exclude.iter().filter(|p| !offered.contains(p)).collect();
        if approved && !unknown.is_empty() {
            return Err(if offered.is_empty() {
                format!(
                    "{} offers no files to leave out; nothing was approved. Approve without \
                     `exclude`, and leave files out at the commit step, which lists them.",
                    node.title
                )
            } else {
                format!(
                    "not offered here: {}; nothing was approved. The files are: {}",
                    unknown
                        .iter()
                        .map(|p| p.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    offered.join(", ")
                )
            });
        }
        telemetry::record(telemetry::Event::ApprovalDecided {
            approved,
            trusted: false,
        });
        if !approved {
            self.state.reject(&node.id, &self.graph);
            self.advance().await;
            return Ok(());
        }

        // Unchecking a file here is unchecking it in the window: the commit
        // step stages what is still included on its own node.
        if let Some(entry) = self.state.runs.get_mut(&node.id) {
            for item in entry.items.iter_mut() {
                if exclude.iter().any(|path| path == &item.key) {
                    item.included = false;
                }
            }
            if entry.has_nothing_selected() {
                return Err(
                    "every file is excluded, so there is nothing to commit; reject instead".into(),
                );
            }
        }
        self.state.decisions.insert(node.id.clone(), true);
        self.run_node(&node).await;
        self.advance().await;
        Ok(())
    }

    /// Records what became of the flow this run was to go on to, for the
    /// window's run view: `THEN_STARTED`, or why it did not start.
    pub fn then_went(&mut self, outcome: &str) {
        if self.then.is_none() {
            return;
        }
        self.state.artifacts.insert(
            crate::services::graph::THEN_OUTCOME.into(),
            outcome.to_string(),
        );
        self.publish();
    }

    /// Tells an open window where this run stands — see `services::live`.
    fn publish(&self) {
        let label = FlowBook::load()
            .get(&self.flow)
            .map(|f| f.label.clone())
            .unwrap_or_else(|| self.flow.clone());
        let mut live = live::snapshot(
            self.state.run,
            &self.repo,
            &self.flow,
            &label,
            &self.graph,
            &self.state,
            self.trusting(),
        );
        live.terminal = self.terminal;
        live::publish(live);
    }

    /// Runs ready steps until the run ends or one stops for approval.
    pub async fn advance(&mut self) {
        loop {
            if self.waiting().is_some() {
                return;
            }
            let Some(node) = self.state.next_ready(&self.graph) else {
                break;
            };
            if needs_approval(&node, &self.state) {
                let resolved = self.state.resolved_for(&node);
                Proposal::read(&node, &self.repo, &resolved)
                    .await
                    .post(&mut self.state, &node.id);
                // Trusted: the window's rules decide, not this driver's leniency.
                if self.trusting() {
                    match trusted::verdict(&node, &resolved) {
                        trusted::Verdict::Approve => {
                            telemetry::record(telemetry::Event::ApprovalDecided {
                                approved: true,
                                trusted: true,
                            });
                            self.state.decisions.insert(node.id.clone(), true);
                            self.state
                                .runs
                                .entry(node.id.clone())
                                .or_default()
                                .approved_by = trusted::approver(store::trust_all()).to_string();
                            self.approved_by_trust.push(node.title.clone());
                            (self.progress)(Progress::Trusted(&node));
                            self.publish();
                            self.run_node(&node).await;
                            continue;
                        }
                        trusted::Verdict::Hold(why) => {
                            if let Some(entry) = self.state.runs.get_mut(&node.id) {
                                entry.held = why.clone();
                            }
                            self.held = Some(why);
                        }
                    }
                }
                self.publish();
                return;
            }
            self.run_node(&node).await;
        }
        self.claim = None;
        self.publish();
        release::record_shipped(&self.repo, &self.flow, &self.graph, &self.state).await;
        report_finished(&self.repo, &self.flow, &self.graph, &self.state).await;
    }

    /// One step, start to settled.
    async fn run_node(&mut self, node: &NodeSpec) {
        // Read each time: Settings may change in the window while a run is
        // held open, and the next step should use what is set now. Scoped to
        // the repository, so a run here uses the model chosen for the folder
        // it sits in rather than a different window's.
        let cfg: LlmConfig = store::load_settings_for(Some(&self.repo));
        self.state.set_status(&node.id, NodeStatus::Running);
        (self.progress)(Progress::Step(node));
        self.publish();

        if !bypass_unneeded(&mut self.state, node, &cfg) {
            let resolved = self.state.resolved_for(node);
            let progress = self.progress;
            let by_run = self.trusted && self.held.is_none();
            let trust = || trusted::Trust::now(by_run);
            let result = flow::execute(node, &self.repo, &cfg, &resolved, &trust, &mut |line| {
                progress(Progress::Line(line))
            })
            .await;
            settle(&mut self.state, &self.graph, &node.id, result);
            if self.trusted || store::trust_all() {
                if let Some((index, remedy)) = trusted_press(&self.state, &node.id) {
                    let by = trusted::approver(store::trust_all());
                    let result = press(&self.repo, &remedy).await;
                    pressed(&mut self.state, &node.id, index, result, by);
                    self.approved_by_trust.push(remedy.label.clone());
                }
            }
        }
        (self.progress)(Progress::Settled(node, &self.state));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Settles `node` green, standing aside when `later`.
    fn done(state: &mut RunState, graph: &Graph, node: &str, later: bool) {
        let mut outcome = StepOutcome::default();
        if later {
            outcome.artifacts.push((LATER.into(), String::new()));
        }
        settle(state, graph, node, Ok(outcome));
    }

    fn review_flow() -> Graph {
        FlowBook::defaults()
            .flows
            .iter()
            .find(|f| f.id == "review_and_merge")
            .expect("shipped")
            .to_graph()
    }

    #[test]
    fn the_change_is_analysed_while_the_checks_run() {
        let graph = review_flow();
        let mut s = RunState::default();
        let mut order = vec![];
        while let Some(node) = s.next_ready(&graph) {
            let first = !order.contains(&node.id);
            order.push(node.id.clone());
            done(&mut s, &graph, &node.id, first && node.id == "pr_status");
        }
        assert_eq!(
            order,
            [
                "preflight",
                "find_pr",
                "pr_status",
                "pr_diff",
                "analyse",
                "second_opinion",
                "lenses",
                "pr_status",
                "merge",
                "sync"
            ]
        );
        assert!(s.is_finished(&graph));
        assert_eq!(s.artifact(LATER), "", "nothing stands aside any more");
    }

    #[test]
    fn new_commits_send_the_review_round_again_and_nothing_else() {
        let graph = review_flow();
        let mut s = RunState::default();
        for node in ["preflight", "find_pr"] {
            done(&mut s, &graph, node, false);
        }
        done(&mut s, &graph, "pr_status", true);
        for node in ["pr_diff", "analyse", "lenses"] {
            done(&mut s, &graph, node, false);
        }
        s.bypass("second_opinion", &graph);

        let outcome = StepOutcome {
            artifacts: vec![
                (LATER.into(), String::new()),
                (REVIEW_AGAIN.into(), String::new()),
            ],
            ..Default::default()
        };
        settle(&mut s, &graph, "pr_status", Ok(outcome));

        let mut order = vec![];
        while let Some(node) = s.next_ready(&graph) {
            order.push(node.id.clone());
            done(&mut s, &graph, &node.id, false);
        }
        assert_eq!(
            order,
            ["pr_diff", "analyse", "lenses", "pr_status", "merge", "sync"],
            "a reviewer that was skipped stays skipped"
        );
    }

    #[test]
    fn a_merge_refused_over_new_commits_goes_round_again_and_is_approved_again() {
        let graph = review_flow();
        let mut s = RunState::default();
        while let Some(node) = s.next_ready(&graph) {
            if node.id == "merge" {
                break;
            }
            done(&mut s, &graph, &node.id, false);
        }
        s.decisions.insert("merge".into(), true);
        let refused = StepOutcome {
            artifacts: vec![(LOOK_AGAIN.into(), String::new())],
            ..Default::default()
        };
        settle(&mut s, &graph, "merge", Ok(refused));
        assert!(
            !s.decisions.contains_key("merge"),
            "the yes was for the old commit"
        );
        assert!(!s.is_finished(&graph));

        let mut order = vec![];
        while let Some(node) = s.next_ready(&graph) {
            order.push(node.id.clone());
            done(&mut s, &graph, &node.id, false);
        }
        assert_eq!(
            order,
            [
                "pr_status",
                "pr_diff",
                "analyse",
                "second_opinion",
                "lenses",
                "merge",
                "sync"
            ]
        );
        assert_eq!(s.artifact(LOOK_AGAIN), "");
    }

    #[test]
    fn checks_are_not_waited_for_once_the_review_failed() {
        let graph = review_flow();
        let mut s = RunState::default();
        for (node, later) in [
            ("preflight", false),
            ("find_pr", false),
            ("pr_status", true),
        ] {
            done(&mut s, &graph, node, later);
        }
        settle(&mut s, &graph, "pr_diff", Err("no diff".into()));
        assert_eq!(s.next_ready(&graph).map(|n| n.id), None);

        // Fixed and retried, the wait comes back with the rest.
        s.retry_from("pr_diff", &graph);
        assert_eq!(s.next_ready(&graph).unwrap().id, "pr_diff");
        done(&mut s, &graph, "pr_diff", false);
        assert_eq!(s.next_ready(&graph).unwrap().id, "analyse");
    }

    #[test]
    fn a_trusted_run_presses_only_a_way_on_marked_safe_and_only_once() {
        let mut s = RunState::default();
        s.set_status("scan", NodeStatus::Skipped);
        let run = s.runs.entry("scan".into()).or_default();
        run.remedies
            .push(crate::services::graph::Remedy::new("Other", "true", &[]));
        assert_eq!(trusted_press(&s, "scan"), None, "not marked safe");

        let mut back = crate::services::graph::Remedy::new("Back to main and pull", "true", &[]);
        back.trusted_presses = true;
        s.runs.get_mut("scan").unwrap().remedies.push(back);
        let (index, found) = trusted_press(&s, "scan").expect("offered");
        assert_eq!((index, found.label.as_str()), (1, "Back to main and pull"));

        pressed(&mut s, "scan", index, (true, "done".into()), "Trust all");
        assert_eq!(trusted_press(&s, "scan"), None, "pressed once, not again");
        assert!(s.runs["scan"].summary.contains("done by Trust all"));
    }

    #[test]
    fn a_way_on_is_not_pressed_on_a_step_that_did_not_stop_green() {
        let mut s = RunState::default();
        s.set_status("scan", NodeStatus::Failed);
        let mut back = crate::services::graph::Remedy::new("Back", "true", &[]);
        back.trusted_presses = true;
        s.runs.get_mut("scan").unwrap().remedies.push(back);
        assert_eq!(trusted_press(&s, "scan"), None);
    }

    #[test]
    fn a_missing_repo_is_named_in_english() {
        let err = repo_path("/gitagent/no/such/repo").unwrap_err();
        assert!(
            err.starts_with("/gitagent/no/such/repo: path not found ("),
            "got {err}"
        );
    }

    fn spec(step: Step, kind: NodeKind) -> NodeSpec {
        NodeSpec {
            id: "n".into(),
            title: String::new(),
            subtitle: String::new(),
            step,
            kind,
            deps: vec![],
            reads: vec![],
            writes: vec![],
            requires_approval: false,
            config: Default::default(),
            bind: Default::default(),
        }
    }

    fn hand_committed(branch: &str) -> RunState {
        let mut s = RunState::default();
        for (k, v) in [
            ("base", "main"),
            ("branch", branch),
            ("already_committed", "true"),
        ] {
            s.artifacts.insert(k.into(), v.into());
        }
        s
    }

    #[test]
    fn commits_made_in_a_terminal_skip_the_draft_and_the_tests() {
        let cfg = LlmConfig::default();
        let mut s = hand_committed("feat/thing");
        let draft = spec(Step::DraftCommit, NodeKind::Model);
        assert!(bypass_unneeded(&mut s, &draft, &cfg));
        assert_eq!(s.status("n"), NodeStatus::Bypassed);

        let mut s = hand_committed("main");
        let tests = spec(Step::RunTests, NodeKind::Deterministic);
        assert!(
            bypass_unneeded(&mut s, &tests, &cfg),
            "tests skip on base too"
        );
    }

    #[test]
    fn uncommitted_work_still_runs_the_tests() {
        let mut s = RunState::default();
        let tests = spec(Step::RunTests, NodeKind::Deterministic);
        assert!(!bypass_unneeded(&mut s, &tests, &LlmConfig::default()));
    }
}
