//! The workspace's repositories, and where each one's run has got to.
//!
//! The dot is the point: with several repositories open, the thing you need to
//! see without clicking is which one is waiting on you.

use dioxus::prelude::*;
use std::collections::BTreeMap;

use crate::components::forge_icon::ForgeIcon;
use crate::services::forge::Forge;
use crate::services::graph::{NodeStatus, RunState};
use crate::services::probe::{IssueBrief, Wants, ISSUES_READ};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Idle,
    Running,
    NeedsApproval,
    Done,
    /// Ran and found nothing to do.
    Nothing,
    /// Stopped because the person declined an approval. Deliberate, so it is
    /// not a failure and must not be reported as one.
    Declined,
    Failed,
}

impl Phase {
    pub fn css(self) -> &'static str {
        match self {
            Phase::Idle => "pending",
            Phase::Running => "running",
            Phase::NeedsApproval => "awaiting",
            Phase::Done => "done",
            Phase::Nothing => "skipped",
            Phase::Declined => "rejected",
            Phase::Failed => "failed",
        }
    }

    /// Whether this phase is about a run happening *now*.
    ///
    /// Only those are worth showing instead of what the repository needs. A
    /// finished run says "done" forever otherwise, hiding the release that
    /// became due the moment it landed.
    ///
    /// `Failed` is deliberately not one of them, though it used to be. A run
    /// that failed ten minutes ago is a fact about that run, not an answer to
    /// "what does this repository need now" — and leaving FAILED sitting in
    /// the one slot that answers that question is how a repository with a
    /// release due read as broken until something else was run. The failure is
    /// still shown, as a mark beside the name; see `left_a_failure`.
    pub fn is_live(self) -> bool {
        matches!(self, Phase::Running | Phase::NeedsApproval)
    }

    /// Whether the last run here ended badly and nothing has been run since.
    /// Worth a mark, never worth the whole slot.
    pub fn left_a_failure(self) -> bool {
        matches!(self, Phase::Failed)
    }

    pub fn note(self) -> &'static str {
        match self {
            Phase::Idle => "",
            Phase::Running => "running",
            Phase::NeedsApproval => "needs you",
            Phase::Done => "done",
            Phase::Nothing => "nothing to do",
            Phase::Declined => "declined",
            Phase::Failed => "failed",
        }
    }

    /// A glyph for the live phases, so the eye can sort a column of rows
    /// without reading any of them.
    pub fn icon(self) -> &'static str {
        match self {
            Phase::NeedsApproval => "\u{25c6}",
            Phase::Running => "\u{25b8}",
            _ => "",
        }
    }

    /// Lower sorts first. Used to pick the single phase to show for a
    /// repository that has several PR-scoped runs going at once — a person
    /// being waited on always wins, the same precedence `phase_of` already
    /// applies within one run.
    pub fn priority(self) -> u8 {
        match self {
            Phase::NeedsApproval => 0,
            Phase::Failed => 1,
            Phase::Running => 2,
            Phase::Nothing => 3,
            Phase::Declined => 4,
            Phase::Done => 5,
            Phase::Idle => 6,
        }
    }
}

/// One repository's run, reduced to the single thing worth showing in a list.
/// Approval outranks everything — it is the only state that is blocked on the
/// person looking at the screen.
pub fn phase_of(state: &RunState) -> Phase {
    if !state.started {
        return Phase::Idle;
    }
    let statuses: Vec<NodeStatus> = state.runs.values().map(|r| r.status).collect();
    if statuses.contains(&NodeStatus::AwaitingApproval) {
        Phase::NeedsApproval
    } else if statuses.contains(&NodeStatus::Running)
        || state
            .runs
            .values()
            .any(|r| r.remedies.iter().any(|m| m.running))
    {
        // A fix offered on a failed step and running now — waiting for
        // checks, then merging — is the run carrying on, not a failure
        // waiting on a person.
        Phase::Running
    } else if statuses.contains(&NodeStatus::Failed) {
        Phase::Failed
    } else if statuses.contains(&NodeStatus::Rejected) {
        Phase::Declined
    } else if statuses.contains(&NodeStatus::Skipped) {
        Phase::Nothing
    } else if statuses.iter().all(|s| s.is_terminal()) {
        Phase::Done
    } else {
        Phase::Running
    }
}

/// A step waiting on an approval that can be given from the list, without
/// opening the repository: what it is, and exactly what it will run.
#[derive(Clone, PartialEq, Debug)]
pub struct Approval {
    /// The run it belongs to — repository, flow and pull request, as the
    /// workspace keys runs.
    pub run: (String, String, String),
    pub node: String,
    pub title: String,
    pub proposal: String,
    /// Why a trusted run stopped here instead of answering itself, or empty.
    pub held: String,
}

impl Approval {
    /// The button's tooltip. Approving from the list skips the detail pane,
    /// so the commands it shows have to be here instead — a hover away, the
    /// same text the pane would have shown.
    pub fn tooltip(&self) -> String {
        const MOST_LINES: usize = 14;
        let lines: Vec<&str> = self.proposal.trim().lines().collect();
        let mut shown = lines
            .iter()
            .take(MOST_LINES)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        if lines.len() > MOST_LINES {
            shown.push_str("\n\u{2026}");
        }
        let approve = format!(
            "Approve \u{201c}{}\u{201d}. This will run:\n\n{shown}",
            self.title
        );
        // A held step is offered too, but the reason it was held is read
        // before anything else.
        if self.held.trim().is_empty() {
            approve
        } else {
            format!("{}\n\n{approve}", self.held.trim())
        }
    }
}

/// Where All has got to with a repository whose files it is waiting on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Settle {
    /// Files here changed recently: this many seconds more of nothing
    /// changing and All carries on.
    Waiting(u64),
    /// They kept changing until All gave up, and it left this one alone.
    StillWriting,
}

#[derive(Clone, PartialEq, Debug)]
pub struct RepoEntry {
    pub path: String,
    pub label: String,
    /// What the repository is waiting for, or `None` while still probing.
    pub wants: Option<Wants>,
    /// The short qualifier beside it — a PR number, or a file count.
    pub detail: String,
    /// `None` until the remote has been read.
    pub forge: Option<Forge>,
    /// The checked-out branch, shown under the repo name whenever it is
    /// known — which branch a repository is parked on is worth seeing at a
    /// glance, protected or not.
    pub branch: String,
    pub phase: Phase,
    /// Commits on `branch` not yet on its upstream, and vice versa. Both `0`
    /// when there's nothing to report — no upstream, or fully caught up.
    pub ahead: usize,
    pub behind: usize,
    /// Every open PR on the repository, branch-independent — `wants`/`note`
    /// above only ever reflect the checked-out branch's own PR, so a repo
    /// sitting on `main` with three open PRs elsewhere would otherwise show
    /// nothing here at all.
    pub open_pr_count: usize,
    /// Set when checking for open PRs actually failed (rate limit, network,
    /// auth) — shown instead of the count badge, so a check that never
    /// happened never looks identical to a repository that is truly clean.
    pub prs_error: Option<String>,
    /// Open issues on the repository, for information: the badge counts them
    /// and opens the repository's Issues page.
    pub issues: Vec<IssueBrief>,
    /// Set when a run here is waiting on an approval: the row offers the
    /// button itself, held or not. `None` when nothing waits, or every file is
    /// unchecked, which keeps the plain "needs you".
    pub approval: Option<Approval>,
    /// What the row offers to start in place of its note — "Commit 3 files",
    /// "Run release" — when a flow here answers what the repository needs.
    pub start: Option<String>,
    /// The step a run here failed on, while the repository still needs what
    /// that run was doing. Shown in place of `start`: starting the same flow
    /// again would only fail the same way.
    pub failed_step: Option<String>,
    /// Set while All waits for this repository's files to stop changing, or
    /// once it gave up on them. Outranks every button: none of them is safe
    /// to press while something is still writing here.
    pub settle: Option<Settle>,
    /// Checks a pull request here has had queued a long while, with no
    /// runner: what the row says, its tooltip, and the checks page.
    #[allow(clippy::type_complexity)]
    pub stuck: Option<(String, String, String)>,
}

impl RepoEntry {
    /// Whether the row is showing a button All would press: an Approve, or
    /// a ▶ for what the repository is due.
    pub fn offers_a_button(&self) -> bool {
        self.settle.is_none()
            && (self.approval.is_some()
                || (self.start.is_some() && !self.phase.is_live() && self.failed_step.is_none()))
    }
}

/// "1 issue", "7 issues", "50+ issues" once the read was cut off.
fn issues_label(n: usize) -> String {
    let more = if n >= ISSUES_READ { "+" } else { "" };
    format!("{n}{more} issue{}", if n == 1 { "" } else { "s" })
}

/// The repository's Issues page, from where its issues live. `None` when
/// there are none to show, which hides the badge.
fn issues_link(issues: &[IssueBrief]) -> Option<String> {
    let url = &issues.first()?.url;
    let page = url
        .rsplit_once("/issues/")
        .map(|(repo, _)| format!("{repo}/issues"));
    Some(page.unwrap_or_else(|| url.clone()))
}

/// The newest few titles, so what is open can be read without leaving.
fn issues_tooltip(issues: &[IssueBrief]) -> String {
    const SHOWN: usize = 10;
    let mut lines: Vec<String> = issues
        .iter()
        .take(SHOWN)
        .map(|i| format!("#{}  {}", i.number, i.title))
        .collect();
    if issues.len() > SHOWN {
        lines.push(format!("… and {} more", issues.len() - SHOWN));
    }
    lines.push("Click to open the issues on GitHub".into());
    lines.join("\n")
}

fn row_class(selected: bool) -> &'static str {
    if selected {
        "sidebar-row sidebar-row-on"
    } else {
        "sidebar-row"
    }
}

/// The header's count, reduced to what it is allowed to claim.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tally {
    /// Rows the list is actually showing something on.
    pub remaining: usize,
    pub total: usize,
    /// Whether every repository has been read at least once. Until it has,
    /// `remaining` is a floor, not a count — and an all-clear tick drawn over
    /// repositories nobody has looked at yet would be a lie.
    pub settled: bool,
}

impl Tally {
    /// Green tick territory: everything read, nothing to do.
    pub fn all_clear(self) -> bool {
        self.settled && self.remaining == 0 && self.total > 0
    }
}

/// What the header should say about a list of repositories.
///
/// Deliberately counts the rows that are *showing* something rather than
/// re-deriving its own idea of work. The number in the header and the labels
/// down the list are then the same claim, so a header reading `0` next to a
/// visible label is not a state that can happen.
pub fn tally(entries: &[RepoEntry]) -> Tally {
    Tally {
        remaining: entries
            .iter()
            .filter(|e| {
                e.phase.is_live()
                    || e.phase.left_a_failure()
                    || e.wants.map(|w| w.is_worth_saying()).unwrap_or(false)
            })
            .count(),
        total: entries.len(),
        settled: entries.iter().all(|e| e.wants.is_some()),
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct RepoSidebarProps {
    pub entries: Vec<RepoEntry>,
    pub selected: Option<String>,
    pub workspace: String,
    /// How many probes are still outstanding.
    pub probing: usize,
    pub on_select: EventHandler<String>,
    pub on_refresh: EventHandler<()>,
    pub on_change_workspace: EventHandler<()>,
    /// Re-read one repository, without disturbing the others.
    pub on_reprobe: EventHandler<String>,
    /// Approve the step a row is waiting on, from the list.
    pub on_approve: EventHandler<Approval>,
    /// Start the flow a row's button names, on that repository.
    pub on_start: EventHandler<String>,
    /// Press every row's button — carefully: see the workspace's `press_all`.
    pub on_all: EventHandler<()>,
    /// Whether All is still working through the list.
    #[props(default)]
    pub all_busy: bool,
    #[props(default = 224.0)]
    pub width: f64,
}

#[component]
pub fn RepoSidebar(props: RepoSidebarProps) -> Element {
    let selected = props.selected.clone();
    // Read each render: one directory listing, and a folder made or
    // `git init`ed in a terminal shows up (or goes) without a refresh.
    let plain = crate::services::store::plain_folders(&props.workspace);
    // Set up git: the folder being set up, and the last failure by folder.
    let mut setting_up = use_signal(|| Option::<String>::None);
    let mut setup_error = use_signal(BTreeMap::<String, String>::new);
    let mut folded = use_signal(crate::services::store::sidebar_folded);
    let mut fold = move |to: bool| {
        folded.set(to);
        crate::services::store::save_sidebar_folded(to);
    };

    // Folded: a strip of status dots, one per repository, in the same order —
    // still enough to see which one wants you and to switch to it.
    if *folded.read() {
        return rsx! {
            div { class: "sidebar sidebar-folded",
                button {
                    class: "sidebar-switch sidebar-unfold",
                    title: "Show the repository list",
                    onclick: move |_| fold(false),
                    "\u{203a}"
                }
                div { class: "sidebar-strip",
                    for entry in props.entries.iter().cloned() {
                        button {
                            key: "{entry.path}",
                            class: if selected.as_deref() == Some(entry.path.as_str()) {
                                "strip-row strip-row-on"
                            } else {
                                "strip-row"
                            },
                            title: match entry.wants {
                                Some(w) if w.is_worth_saying() => format!("{} \u{2014} {}", entry.label, w.note()),
                                _ => entry.label.clone(),
                            },
                            onclick: {
                                let path = entry.path.clone();
                                move |_| props.on_select.call(path.clone())
                            },
                            span {
                                class: if entry.phase.is_live() || entry.failed_step.is_some() {
                                    format!("dot dot-{}", entry.phase.css())
                                } else {
                                    format!("dot dot-{}", entry.wants.map(|w| w.css()).unwrap_or("pending"))
                                },
                            }
                        }
                    }
                }
            }
        };
    }

    rsx! {
        div { class: "sidebar", style: "width: {props.width}px;",
            div { class: "sidebar-head",
                div { class: "sidebar-title", "Repositories" }
                {
                    let count = tally(&props.entries);
                    if count.all_clear() {
                        rsx! {
                            span {
                                class: "sidebar-tally tally-clear",
                                title: "All {count.total} repositories are clean",
                                "\u{2713}"
                            }
                        }
                    } else if count.total > 0 {
                        rsx! {
                            span {
                                class: "sidebar-tally",
                                title: "{count.remaining} of {count.total} repositories need something",
                                span { class: "tally-remaining", "{count.remaining}" }
                                "/{count.total}"
                            }
                        }
                    } else {
                        rsx! {}
                    }
                }
                div { class: "sidebar-actions",
                    button {
                        class: "sidebar-switch",
                        title: "Fold the repository list to a strip",
                        onclick: move |_| fold(true),
                        "\u{2039}"
                    }
                    button {
                        class: "sidebar-switch sidebar-refresh",
                        disabled: props.probing > 0,
                        title: "Re-check every repository",
                        onclick: move |_| props.on_refresh.call(()),
                        // Only the icon turns while probing: spinning the
                        // whole button would spin its tinted background too.
                        svg {
                            class: if props.probing > 0 { "spinning" } else { "" },
                            width: "20",
                            height: "20",
                            view_box: "0 0 24 24",
                            fill: "none",
                            stroke: "currentColor",
                            stroke_width: "2.2",
                            stroke_linecap: "round",
                            stroke_linejoin: "round",
                            path { d: "M20 12a8 8 0 1 1-2.34-5.66" }
                            path { d: "M20 4v5h-5" }
                        }
                    }
                    button {
                        class: "sidebar-switch",
                        title: "Open this folder in a new window",
                        onclick: {
                            let workspace = props.workspace.clone();
                            move |_| crate::open_in_new_window(workspace.clone())
                        },
                        "⧉"
                    }
                    button {
                        class: "sidebar-switch",
                        title: "Open a different folder in this window",
                        onclick: move |_| props.on_change_workspace.call(()),
                        "⇄"
                    }
                }
            }
            {
                // Every row's button at once: each Approve, and each ▶ that
                // starts what a repository is due (a commit, a release).
                // The count is what the list shows now; what All actually
                // presses is decided again from a fresh read of each one.
                let n = props.entries.iter().filter(|e| e.offers_a_button()).count();
                rsx! {
                    div { class: "sidebar-path-row",
                        div { class: "sidebar-path", "{props.workspace}" }
                        if props.all_busy {
                            button {
                                class: "row-approve sidebar-approve-all",
                                disabled: true,
                                title: "Waiting for files that are still changing to sit still before committing them",
                                span { class: "row-approve-icon", "\u{2026}" }
                                "All"
                            }
                        } else if n > 0 {
                            button {
                                class: "row-approve sidebar-approve-all",
                                title: "Click every waiting button in this list ({n}). Every repository is checked again first, and one with uncommitted files waits until they have not changed for 20 seconds, so nothing is committed while an agent is still writing it",
                                onclick: move |_| props.on_all.call(()),
                                span { class: "row-approve-icon", "\u{2713}" }
                                "All ({n})"
                            }
                        }
                    }
                }
            }

            div { class: "sidebar-list",
                if props.entries.is_empty() && plain.is_empty() {
                    div { class: "sidebar-empty", "No git repositories in this folder." }
                } else {
                    for entry in props.entries.iter().cloned() {
                        div {
                            key: "{entry.path}",
                            class: row_class(selected.as_deref() == Some(entry.path.as_str())),
                            title: "{entry.path}",
                            onclick: {
                                let path = entry.path.clone();
                                move |_| props.on_select.call(path.clone())
                            },
                            span {
                            class: if entry.phase.is_live() || entry.failed_step.is_some() {
                                format!("dot dot-{}", entry.phase.css())
                            } else {
                                format!("dot dot-{}", entry.wants.map(|w| w.css()).unwrap_or("pending"))
                            },
                        }
                            match entry.forge.clone() {
                                Some(forge) => rsx! { ForgeIcon { forge } },
                                None => rsx! { span { class: "forge-icon-gap" } },
                            }
                            span { class: "sidebar-main",
                                span { class: "sidebar-label-row",
                                    span { class: "sidebar-label", "{entry.label}" }
                                    if entry.phase.left_a_failure() && entry.failed_step.is_none() {
                                        span {
                                            class: "run-failed-mark",
                                            title: "The last run on this repository failed \u{2014} open it to see where",
                                            "\u{2715}"
                                        }
                                    }
                                    if let Some(err) = entry.prs_error.clone() {
                                        span {
                                            class: "pr-count-badge pr-count-error",
                                            title: "Couldn't check for open pull requests: {err}",
                                            "!"
                                        }
                                    } else if entry.open_pr_count > 0 {
                                        span {
                                            class: "pr-count-badge",
                                            title: "{entry.open_pr_count} open pull request(s) — select this repo, then Review \u{2192} Merge, to pick one",
                                            "{entry.open_pr_count} PR" if entry.open_pr_count != 1 { "s" }
                                        }
                                    }
                                    if let Some(link) = issues_link(&entry.issues) {
                                        a {
                                            class: "pr-count-badge issue-count-badge",
                                            href: "{link}",
                                            target: "_blank",
                                            title: "{issues_tooltip(&entry.issues)}",
                                            onclick: |evt: Event<MouseData>| evt.stop_propagation(),
                                            "{issues_label(entry.issues.len())}"
                                        }
                                    }
                                }
                                if !entry.branch.is_empty() || entry.ahead > 0 || entry.behind > 0 {
                                    span { class: "sidebar-branch",
                                        if !entry.branch.is_empty() {
                                            "⑂ {entry.branch} "
                                        }
                                        if entry.ahead > 0 {
                                            span { class: "sync-badge sync-ahead", title: "{entry.ahead} commit(s) not pushed", "↑{entry.ahead}" }
                                        }
                                        if entry.behind > 0 {
                                            span { class: "sync-badge sync-behind", title: "{entry.behind} commit(s) not pulled", "↓{entry.behind}" }
                                        }
                                    }
                                }
                            }
                            if let Some(settle) = entry.settle {
                                // Ahead of every button: none is safe to
                                // press while something is writing here.
                                match settle {
                                    Settle::Waiting(left) => rsx! {
                                        span {
                                            class: "sidebar-note status-awaiting row-settle",
                                            title: "Files here changed in the last 20 seconds. All waits until they sit still, so it never commits half an edit",
                                            span { class: "note-icon", "\u{270e}" }
                                            "being edited \u{00b7} {left}s"
                                        }
                                    },
                                    Settle::StillWriting => rsx! {
                                        span {
                                            class: "sidebar-note status-awaiting row-settle",
                                            title: "Files here kept changing for 2 minutes, so All left this repository alone. Press All again once whatever is writing has finished",
                                            span { class: "note-icon", "\u{270e}" }
                                            "still being edited"
                                        }
                                    },
                                }
                            } else if let Some(approval) = entry.approval.clone() {
                                // In place of "needs you", and of the re-check
                                // button that would otherwise take the slot on
                                // hover — which is exactly when you reach for it.
                                button {
                                    class: "row-approve",
                                    title: "{approval.tooltip()}",
                                    onclick: move |evt: Event<MouseData>| {
                                        // Approving is not selecting: the run
                                        // carries on wherever you are looking.
                                        evt.stop_propagation();
                                        props.on_approve.call(approval.clone());
                                    },
                                    span { class: "row-approve-icon", "\u{2713}" }
                                    "Approve"
                                }
                            } else if let Some(step) = entry.failed_step.clone() {
                                // In place of "Commit 3 files": the same flow
                                // started again would fail at the same step,
                                // so the row says where it stopped and offers
                                // the way to it — the step's output, with
                                // Retry and Skip beside it.
                                span { class: "sidebar-note status-failed row-failed-note",
                                    title: "{step} failed",
                                    span { class: "note-icon", "\u{2715}" }
                                    "{step} failed"
                                }
                                button {
                                    class: "row-fix",
                                    title: "Open the run on \u{201c}{step}\u{201d}: read why it failed, fix it, then Retry \u{2014} or Skip the step to carry on without it",
                                    onclick: {
                                        let path = entry.path.clone();
                                        move |evt: Event<MouseData>| {
                                            evt.stop_propagation();
                                            props.on_select.call(path.clone());
                                        }
                                    },
                                    "See why"
                                }
                            } else if let Some(label) = entry.start.clone().filter(|_| !entry.phase.is_live()) {
                                // In place of "uncommitted" or "release due":
                                // the thing to do about it, a click away. Kept
                                // on hover like Approve, for the same reason.
                                button {
                                    class: "row-run",
                                    title: "Open this repository and start: {label}",
                                    onclick: {
                                        let path = entry.path.clone();
                                        move |evt: Event<MouseData>| {
                                            evt.stop_propagation();
                                            props.on_start.call(path.clone());
                                        }
                                    },
                                    span { class: "row-approve-icon", "\u{25b6}" }
                                    "{label}"
                                }
                            } else {
                            // The status slot, and — on hover — the button that
                            // re-reads this one repository instead of all of
                            // them. Re-checking after doing something in a
                            // terminal is the commonest reason to touch this
                            // list at all, and the only way to do it used to be
                            // a refresh of every repository in the folder.
                            span { class: "row-status",
                                // Checks no runner has started outrank both: a run
                                // "running" on them, and "checks running", say
                                // something is happening when nothing is.
                                if let Some((note, tip, url)) = entry.stuck.clone() {
                                    a {
                                        class: "sidebar-note status-awaiting row-stuck",
                                        href: "{url}",
                                        target: "_blank",
                                        title: "{tip}",
                                        onclick: |evt: Event<MouseData>| evt.stop_propagation(),
                                        span { class: "note-icon", "\u{23f3}" }
                                        "{note}"
                                    }
                                } else if entry.phase.is_live() {
                                    span { class: "sidebar-note status-{entry.phase.css()}",
                                        span { class: "note-icon", "{entry.phase.icon()}" }
                                        "{entry.phase.note()}"
                                    }
                                } else {
                                    match entry.wants {
                                        // Nothing to say is said with nothing. The dot
                                        // still carries "clean" and "checks running".
                                        Some(wants) if wants.is_worth_saying() => rsx! {
                                            if !entry.detail.is_empty() {
                                                span { class: "sidebar-detail", "{entry.detail}" }
                                            }
                                            span { class: "sidebar-note status-{wants.css()}",
                                                span { class: "note-icon", "{wants.icon()}" }
                                                "{wants.note()}"
                                            }
                                        },
                                        Some(_) => rsx! {},
                                        None => rsx! { span { class: "sidebar-clean", "\u{2026}" } },
                                    }
                                }
                            }
                            button {
                                class: "row-reprobe",
                                title: "Re-check this repository",
                                onclick: {
                                    let path = entry.path.clone();
                                    move |evt: Event<MouseData>| {
                                        // Otherwise this also selects the row,
                                        // which is not what a refresh means.
                                        evt.stop_propagation();
                                        props.on_reprobe.call(path.clone());
                                    }
                                },
                                // The same drawn icon as the header's Refresh:
                                // the ⟳ glyph rendered at a few pixels wide.
                                svg {
                                    width: "15",
                                    height: "15",
                                    view_box: "0 0 24 24",
                                    fill: "none",
                                    stroke: "currentColor",
                                    stroke_width: "2.4",
                                    stroke_linecap: "round",
                                    stroke_linejoin: "round",
                                    path { d: "M20 12a8 8 0 1 1-2.34-5.66" }
                                    path { d: "M20 4v5h-5" }
                                }
                            }
                            }
                        }
                    }
                }
                if !plain.is_empty() {
                    // Projects in this folder that git does not know yet.
                    // Left out, they read as GitAgent not seeing them at all.
                    div { class: "sidebar-plain",
                        div {
                            class: "sidebar-plain-title",
                            title: "Folders here with no .git: GitAgent can only work on a git repository",
                            "Not git repositories"
                        }
                        for path in plain.iter().cloned() {
                            div { key: "{path}", class: "sidebar-plain-row", title: "{path}",
                                span { class: "sidebar-label",
                                    {std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()}
                                }
                                if let Some(err) = setup_error.read().get(&path).cloned() {
                                    span { class: "sidebar-note status-failed", title: "{err}", "failed" }
                                }
                                button {
                                    class: "row-run",
                                    disabled: setting_up.read().is_some(),
                                    title: "Make it a git repository here (git init -b main). Nothing is committed: its files then show as changes to commit, with each one listed for you to check first",
                                    onclick: {
                                        let path = path.clone();
                                        move |_| {
                                            let path = path.clone();
                                            setting_up.set(Some(path.clone()));
                                            spawn(async move {
                                                let done = crate::services::git::run(&path, "git", &["init", "-b", "main"]).await;
                                                match done {
                                                    Ok(_) => { setup_error.write().remove(&path); }
                                                    Err(e) => { setup_error.write().insert(path.clone(), e); }
                                                }
                                                setting_up.set(None);
                                                props.on_refresh.call(());
                                            });
                                        }
                                    },
                                    if setting_up.read().as_deref() == Some(path.as_str()) { "Setting up\u{2026}" } else { "Set up git" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::flow::commit_and_pr_flow;

    fn started() -> RunState {
        let mut s = RunState::fresh(&commit_and_pr_flow());
        s.started = true;
        s
    }

    #[test]
    fn a_person_being_waited_on_outranks_a_failure_or_a_run_in_progress() {
        assert!(Phase::NeedsApproval.priority() < Phase::Failed.priority());
        assert!(Phase::Failed.priority() < Phase::Running.priority());
        assert!(Phase::Running.priority() < Phase::Idle.priority());
    }

    #[test]
    fn a_run_that_never_started_is_idle() {
        assert_eq!(
            phase_of(&RunState::fresh(&commit_and_pr_flow())),
            Phase::Idle
        );
    }

    #[test]
    fn waiting_on_a_person_outranks_everything_else() {
        let mut s = started();
        s.set_status("preflight", NodeStatus::Done);
        s.set_status("scan", NodeStatus::Running);
        s.set_status("commit", NodeStatus::AwaitingApproval);
        assert_eq!(phase_of(&s), Phase::NeedsApproval);
    }

    #[test]
    fn a_failure_anywhere_marks_the_repository_failed() {
        let mut s = started();
        s.set_status("preflight", NodeStatus::Failed);
        s.propagate_block(&commit_and_pr_flow());
        assert_eq!(phase_of(&s), Phase::Failed);
    }

    #[test]
    fn a_fix_running_on_a_failed_step_reads_as_running() {
        // "Wait for the checks, then merge": the step failed, and the fix
        // offered on it is now carrying the run on. The row must say
        // running, not offer to start the merge a second time.
        let mut s = started();
        s.set_status("preflight", NodeStatus::Failed);
        s.propagate_block(&commit_and_pr_flow());
        let mut fix = crate::services::graph::Remedy::new("Wait", "sh", &["-c", "true"]);
        fix.running = true;
        s.runs.get_mut("preflight").unwrap().remedies.push(fix);
        assert_eq!(phase_of(&s), Phase::Running);
    }

    #[test]
    fn every_node_done_is_done() {
        let mut s = started();
        for node in commit_and_pr_flow().nodes {
            s.set_status(&node.id, NodeStatus::Done);
        }
        assert_eq!(phase_of(&s), Phase::Done);
    }

    #[test]
    fn a_clean_tree_reads_as_nothing_to_do_not_as_a_failure() {
        let mut s = started();
        s.set_status("preflight", NodeStatus::Done);
        s.set_status("scan", NodeStatus::Skipped);
        s.propagate_block(&commit_and_pr_flow());
        assert_eq!(phase_of(&s), Phase::Nothing);
    }

    #[test]
    fn declining_an_approval_is_not_a_failure() {
        // Saying no is a deliberate stop. Reporting it as "failed" sends you
        // hunting for a broken task that was never broken.
        let mut s = started();
        for node in commit_and_pr_flow().nodes {
            s.set_status(&node.id, NodeStatus::Done);
        }
        s.set_status("push", NodeStatus::Rejected);
        assert_eq!(phase_of(&s), Phase::Declined);
        assert!(
            !phase_of(&s).is_live(),
            "settled, so it never hides what is due"
        );
    }

    #[test]
    fn a_failure_is_marked_but_never_takes_the_status_slot() {
        // It is still a failure, and still shown. What it must not do is sit
        // in the one place that answers "what does this repository need now",
        // where it stayed until something else was run — long after the tree
        // had moved on and a release had come due.
        let mut s = started();
        s.set_status("preflight", NodeStatus::Failed);
        s.propagate_block(&commit_and_pr_flow());
        assert_eq!(phase_of(&s), Phase::Failed);
        assert!(phase_of(&s).left_a_failure());
        assert!(
            !phase_of(&s).is_live(),
            "so the row still shows what is due"
        );
    }

    fn entry(wants: Option<crate::services::probe::Wants>, phase: Phase) -> RepoEntry {
        RepoEntry {
            path: format!("/r{}", wants.map(|w| w as u8).unwrap_or(9)),
            label: "r".into(),
            wants,
            detail: String::new(),
            forge: None,
            branch: "main".into(),
            phase,
            ahead: 0,
            behind: 0,
            open_pr_count: 0,
            prs_error: None,
            issues: vec![],
            approval: None,
            start: None,
            failed_step: None,
            settle: None,
            stuck: None,
        }
    }

    #[test]
    fn the_issue_badge_counts_and_links_to_the_issues_page() {
        let issue = |n: usize| IssueBrief {
            number: n.to_string(),
            title: format!("bug {n}"),
            url: format!("https://github.com/o/r/issues/{n}"),
        };
        assert_eq!(issues_link(&[]), None, "no issues, no badge");
        assert_eq!(
            issues_link(&[issue(4)]).as_deref(),
            Some("https://github.com/o/r/issues")
        );
        assert_eq!(issues_label(1), "1 issue");
        assert_eq!(issues_label(7), "7 issues");
        assert_eq!(issues_label(ISSUES_READ), format!("{ISSUES_READ}+ issues"));

        let many: Vec<_> = (1..=12).map(issue).collect();
        let tip = issues_tooltip(&many);
        assert!(tip.starts_with("#1  bug 1\n"));
        assert!(tip.contains("… and 2 more"));
        assert!(!tip.contains("bug 11"));
    }

    #[test]
    fn a_repository_being_written_offers_no_button_to_press() {
        use crate::services::probe::Wants;
        // While All waits on its files, neither a commit nor an approval is
        // safe — and once it gave up, pressing All again is the way back.
        let mut e = entry(Some(Wants::Commit), Phase::Idle);
        e.start = Some("Commit 2 files".into());
        assert!(e.offers_a_button());
        for settle in [Settle::Waiting(12), Settle::StillWriting] {
            e.settle = Some(settle);
            assert!(!e.offers_a_button(), "{settle:?}");
        }
    }

    #[test]
    fn a_failed_run_is_not_started_again_by_all() {
        use crate::services::probe::Wants;
        let mut e = entry(Some(Wants::Commit), Phase::Failed);
        e.start = Some("Commit 2 files".into());
        e.failed_step = Some("Run tests".into());
        assert!(!e.offers_a_button());
    }

    #[test]
    fn the_header_counts_exactly_the_rows_that_are_showing_something() {
        use crate::services::probe::Wants;
        let entries = vec![
            entry(Some(Wants::Nothing), Phase::Idle),
            entry(Some(Wants::Wait), Phase::Idle),
            entry(Some(Wants::Release), Phase::Idle),
            entry(Some(Wants::Commit), Phase::Idle),
        ];
        let count = tally(&entries);
        assert_eq!((count.remaining, count.total), (2, 4));
        assert!(!count.all_clear());
    }

    #[test]
    fn a_run_in_flight_or_a_failure_behind_one_still_counts() {
        use crate::services::probe::Wants;
        // Both are rows the list is drawing something on, and a header saying
        // 0 beside a visible label would be the one thing it must never do.
        for phase in [Phase::Running, Phase::NeedsApproval, Phase::Failed] {
            let count = tally(&[entry(Some(Wants::Nothing), phase)]);
            assert_eq!(count.remaining, 1, "{phase:?}");
            assert!(!count.all_clear());
        }
    }

    #[test]
    fn the_tick_waits_until_every_repository_has_been_read() {
        use crate::services::probe::Wants;
        // `wants: None` is "still probing". Drawing an all-clear over a
        // repository nobody has looked at yet would be a lie.
        let mid = vec![
            entry(Some(Wants::Nothing), Phase::Idle),
            entry(None, Phase::Idle),
        ];
        assert!(!tally(&mid).all_clear());

        let done = vec![entry(Some(Wants::Nothing), Phase::Idle)];
        assert!(tally(&done).all_clear());

        // And an empty folder is not an achievement.
        assert!(!tally(&[]).all_clear());
    }

    #[test]
    fn the_two_resting_states_are_said_with_nothing() {
        // A column where every clean repository says CLEAN is one you have to
        // read to find the one that does not.
        use crate::services::probe::Wants;
        assert!(!Wants::Nothing.is_worth_saying());
        assert!(!Wants::Wait.is_worth_saying());
        for wants in [
            Wants::Resolve,
            Wants::Push,
            Wants::Merge,
            Wants::Attention,
            Wants::Commit,
            Wants::OpenPr,
            Wants::Release,
        ] {
            assert!(wants.is_worth_saying(), "{wants:?} is work someone must do");
            assert!(!wants.icon().is_empty(), "{wants:?} needs a glyph");
        }
    }

    #[test]
    fn failed_tests_do_not_leave_the_run_drafting_a_message_nobody_will_use() {
        // The test step runs straight after the scan, before the commit
        // message is drafted. Once it fails the commit can never happen, so
        // the drafting step must not run — while it did, the row read
        // "running" over a run that had already failed.
        let flow = commit_and_pr_flow();
        let mut s = started();
        s.set_status("preflight", NodeStatus::Done);
        s.set_status("scan", NodeStatus::Done);
        s.set_status("test", NodeStatus::Failed);
        s.propagate_block(&flow);
        assert_eq!(s.status("draft_commit"), NodeStatus::Blocked);
        assert_eq!(s.next_ready(&flow), None);
        assert_eq!(phase_of(&s), Phase::Failed);

        // And a retry of the tests puts the message back in the queue.
        s.retry_from("test", &flow);
        assert_eq!(s.status("draft_commit"), NodeStatus::Pending);
    }

    #[test]
    fn a_failure_outranks_a_decline_when_both_are_present() {
        let mut s = started();
        s.set_status("commit", NodeStatus::Rejected);
        s.set_status("draft_pr", NodeStatus::Failed);
        assert_eq!(phase_of(&s), Phase::Failed);
    }
}
