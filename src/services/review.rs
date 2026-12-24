//! The review-and-merge flow: take an open pull request, put its CI status and
//! a model's read of the diff side by side, and let the human merge it.
//!
//! ```text
//!                ┌──> pr_status ──┐
//!   find_pr ──>  ┤                ├──> merge ──> sync
//!                └──> pr_diff ──> analyse ──┘
//! ```
//!
//! `pr_status` asks the forge; `pr_diff` asks git. Neither reads the other, so
//! they are siblings rather than a sequence. `merge` joins them because the
//! decision needs both — a green build the model dislikes, and a red build the
//! model is happy with, are different situations and the approval shows which
//! one you are in.
//!
//! Nothing here blocks a merge on its own. Their `fmt` check is deliberately
//! non-blocking, so a rule like "refuse when any check is red" would refuse
//! every pull request they open. The gate is the human, given the full picture.

use serde_json::json;

use super::flow::{self, StepFailure, StepOutcome};
use super::forge::{self, Forge, Scope};
use super::git;
use super::graph::{NodeSpec, Remedy, RunState, Step, LATER, LOOK_AGAIN, REVIEW_AGAIN};
use super::llm::{complete_json, Asker, LlmConfig};
use super::trusted::Trust;
mod pr;
pub use pr::*;
mod sync;
pub use sync::*;

/// The merge approval is the whole point of this flow: both signals, stated
/// plainly, with the disagreement visible when there is one.
pub fn proposal(step: Step, state: &RunState) -> String {
    match step {
        Step::Merge => format!(
            "{}{}{}",
            merge_proposal(state),
            second_opinion(state),
            focused(state)
        ),
        _ => String::new(),
    }
}

/// The second model's verdict under the first's, when there is one — the
/// disagreement between them is as worth seeing as the one between model and
/// CI.
fn second_opinion(state: &RunState) -> String {
    let verdict = state.artifact("second_verdict");
    if verdict.is_empty() {
        return String::new();
    }
    format!(
        "\n\n── Second opinion ({}) ──────────────\nverdict: {}\n\n{}",
        state.artifact("second_model"),
        verdict,
        state.artifact("second_analysis"),
    )
}

/// Each focused review that ran, under the rest.
fn focused(state: &RunState) -> String {
    LENSES
        .into_iter()
        .filter(|l| !state.artifact(&format!("{}_verdict", l.key())).is_empty())
        .map(|l| {
            format!(
                "\n\n── {} ──────────────────────\nverdict: {}\n\n{}",
                l.label(),
                state.artifact(&format!("{}_verdict", l.key())),
                state.artifact(&format!("{}_analysis", l.key())),
            )
        })
        .collect()
}

fn merge_proposal(state: &RunState) -> String {
    let number = state.artifact("pr_number");
    // What this forge will really be asked to do: the merge step's command.
    let command = match Forge::from_key(state.artifact("forge")) {
        Forge::AzureDevOps => {
            format!(
                "az repos pr update --id {number} --status completed --delete-source-branch true"
            )
        }
        _ => format!("gh pr merge {number} --squash --delete-branch"),
    };
    format!(
        "{command}\n\n\
         ── CI ────────────────────────────────\n{}\n\
         merge state: {}\n{}\n\
         ── Model ─────────────────────────────\nverdict: {}\n\n{}",
        state.artifact("checks_summary"),
        state.artifact("merge_state"),
        state.artifact("checks_detail"),
        state.artifact("verdict"),
        state.artifact("analysis"),
    )
}

pub async fn execute(
    node: &NodeSpec,
    repo: &str,
    cfg: &LlmConfig,
    state: &RunState,
    trust: &dyn Fn() -> Trust,
    asker: &mut Asker<'_>,
) -> Result<StepOutcome, StepFailure> {
    match node.step {
        Step::FindPr => find_pr(repo, state).await,
        Step::PrStatus => pr_status(repo, state, trust, asker.on_line).await,
        Step::PrDiff => pr_diff(repo, state).await,
        Step::Analyse => analyse(cfg, state, asker, REGRESSIONS, "").await,
        // The same review, asked of the second model. The step is only ever
        // reached with one chosen: with none, the run marks it skipped first.
        Step::SecondOpinion => {
            analyse(&cfg.second_config(), state, asker, REGRESSIONS, "second_").await
        }
        // Likewise only reached with at least one lens turned on.
        Step::Lenses => lenses(cfg, state, asker).await,
        Step::Merge => merge(repo, state, &node.id).await,
        Step::Sync => sync(repo, state).await,
        _ => Err(StepFailure::from("step does not belong to this flow")),
    }
}

/// The job id out of a check's `detailsUrl`
/// (`…/actions/runs/<run>/job/<job>`).
fn job_id(details_url: &str) -> Option<&str> {
    details_url
        .rsplit_once("/job/")
        .map(|(_, id)| id)
        .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
}

/// Reviews the diff with `cfg`'s model. `prefix` keeps a second opinion's
/// results apart from the first's: `verdict` and `second_verdict`, and so on,
/// so neither overwrites the other and each is read for what it is.
/// What the regression review looks for — the first review, and the second
/// opinion, which asks a second model the same question.
const REGRESSIONS: &str = "You review a pull request diff for regressions.";

/// A focused review: one question asked of the whole diff, beside the
/// regression review rather than instead of it. Each is its own model call, so
/// each is turned on separately in Settings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lens {
    Alignment,
    Security,
    Architecture,
}

pub const LENSES: [Lens; 3] = [Lens::Alignment, Lens::Security, Lens::Architecture];

impl Lens {
    /// Names its artifacts — `security_verdict` — and its switch in Settings.
    pub fn key(self) -> &'static str {
        match self {
            Lens::Alignment => "alignment",
            Lens::Security => "security",
            Lens::Architecture => "architecture",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Lens::Alignment => "Alignment",
            Lens::Security => "Security",
            Lens::Architecture => "Architecture",
        }
    }

    /// One line for Settings: what turning it on buys.
    pub fn about(self) -> &'static str {
        match self {
            Lens::Alignment => "does the change do what its title says, and nothing unrelated",
            Lens::Security => "vulnerabilities the change introduces",
            Lens::Architecture => "layering, coupling and logic in the wrong place",
        }
    }

    fn focus(self) -> &'static str {
        match self {
            Lens::Alignment => {
                "You check whether a pull request diff does what its title says it does. \
                 A finding is a place where the diff goes beyond the title (unrelated \
                 changes), falls short of it (something the title promises that is missing), \
                 or contradicts it."
            }
            Lens::Security => {
                "You review a pull request diff for security vulnerabilities it introduces: \
                 injection, unchecked input reaching a shell, query or path, secrets or \
                 credentials in code, missing authorisation, unsafe deserialisation."
            }
            Lens::Architecture => {
                "You review a pull request diff for architectural problems it introduces: \
                 logic placed in the wrong layer or module, new coupling between parts that \
                 were separate, duplicated logic, and abstractions inconsistent with the \
                 surrounding code shown in the diff."
            }
        }
    }
}

/// Runs every lens turned on in Settings, one after another, so a local model
/// is never asked three things at once. Each writes its own results under its
/// own name, and `lenses_run` says which ran.
async fn lenses(
    cfg: &LlmConfig,
    state: &RunState,
    asker: &mut Asker<'_>,
) -> Result<StepOutcome, StepFailure> {
    let mut artifacts = vec![];
    let mut summary = vec![];
    let mut log = vec![];
    let mut ran = vec![];
    for lens in LENSES.into_iter().filter(|l| cfg.lenses.is_on(l.key())) {
        (asker.on_line)(&format!(
            "\u{2500}\u{2500} {} \u{2500}\u{2500}",
            lens.label()
        ));
        let prefix = format!("{}_", lens.key());
        let out = analyse(cfg, state, asker, lens.focus(), &prefix).await?;
        summary.push(format!("{} {}", lens.label().to_lowercase(), out.summary));
        log.push(format!(
            "\u{2500}\u{2500} {} \u{2500}\u{2500}\n{}",
            lens.label(),
            out.log
        ));
        artifacts.extend(out.artifacts);
        ran.push(lens.key());
    }
    artifacts.push(("lenses_run".into(), ran.join(",")));
    Ok(StepOutcome {
        summary: summary.join(" \u{00b7} "),
        log: log.join("\n\n"),
        artifacts,
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}

/// Whether `evidence` is really text from `diff`. Models quote the code, not
/// the diff around it: they leave off each line's `+`/`-`, join two lines
/// into one, or re-indent. An exact match threw out correct findings for
/// that, so both sides are compared without line markers and with every run
/// of whitespace as one space. A quote that is not in the diff — invented, or
/// garbled in the retelling — still does not match.
fn quoted_from(diff: &str, evidence: &str) -> bool {
    let evidence = evidence
        .trim()
        .trim_matches(|c| c == '`' || c == '"')
        .trim();
    if evidence.is_empty() {
        return false;
    }
    if diff.contains(evidence) {
        return true;
    }
    fn flatten(text: &str, is_diff: bool) -> String {
        text.lines()
            .filter(|l| !(is_diff && (l.starts_with("+++") || l.starts_with("---"))))
            .map(|l| {
                if is_diff {
                    l.strip_prefix(['+', '-', ' ']).unwrap_or(l)
                } else {
                    l.trim_start().strip_prefix(['+', '-']).unwrap_or(l)
                }
            })
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
    }
    let wanted = flatten(evidence, false);
    !wanted.is_empty() && flatten(diff, true).contains(&wanted)
}

/// The part of `diff` about `file`, or `None` when the diff does not touch
/// it. A model names files loosely — `src/a.rs`, `a.rs`, `b/src/a.rs` — so
/// any section whose path ends with the name, or that the name ends with,
/// counts. An empty name is the whole diff.
fn section_for(diff: &str, file: &str) -> Option<String> {
    let file = file
        .trim()
        .trim_matches('`')
        .trim_start_matches("a/")
        .trim_start_matches("b/");
    if file.is_empty() {
        return Some(diff.to_string());
    }
    let mut found = String::new();
    let mut inside = false;
    for line in diff.split_inclusive('\n') {
        if let Some(header) = line.strip_prefix("diff --git ") {
            let path = header
                .split_whitespace()
                .last()
                .unwrap_or_default()
                .trim_start_matches("b/");
            inside = !path.is_empty() && (path.ends_with(file) || file.ends_with(path));
        }
        if inside {
            found.push_str(line);
        }
    }
    (!found.is_empty()).then_some(found)
}

/// Whether a finding's quote is about what the change did: at least one of
/// its lines is a line the diff adds or removes. A quote from the unchanged
/// context around a hunk proves the code exists, not that this pull request
/// touched it — and a small model's "risky" was most often a true quote of
/// context under a false claim about the change.
fn touches_change(section: &str, evidence: &str) -> bool {
    let squash = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let changed: Vec<String> = section
        .lines()
        .filter(|l| !l.starts_with("+++") && !l.starts_with("---"))
        .filter_map(|l| l.strip_prefix('+').or_else(|| l.strip_prefix('-')))
        .map(squash)
        .filter(|l| !l.is_empty())
        .collect();
    evidence
        .lines()
        .map(|l| {
            let l = l.trim().trim_matches(|c| c == '`' || c == '"').trim();
            squash(l.strip_prefix(['+', '-']).unwrap_or(l))
        })
        // A brace or a keyword alone matches half the diff and proves nothing.
        .filter(|l| l.chars().filter(|c| c.is_alphanumeric()).count() >= 4)
        .any(|l| {
            changed
                .iter()
                .any(|c| c.contains(&l) || (c.len() >= 8 && l.contains(c.as_str())))
        })
}

/// Whether a finding stands on the diff: its quote is really there, in the
/// file it names, and on a line the change touched.
fn backed(diff: &str, file: &str, evidence: &str) -> bool {
    let Some(section) = section_for(diff, file) else {
        return false;
    };
    quoted_from(&section, evidence) && touches_change(&section, evidence)
}

/// The verdict the kept findings support. `risky` is "a specific likely
/// break", so it stands only on a high-severity finding that survived the
/// evidence check; a model that says risky and shows nothing gets
/// `worth_a_look`, and the note says so. The other verdicts are left alone.
fn supported_verdict(said: &str, kept_high: usize) -> (String, Option<&'static str>) {
    if said == "risky" && kept_high == 0 {
        return (
            "worth_a_look".into(),
            Some("The model called this risky, but none of its findings held up against the diff, so it is not treated as risky."),
        );
    }
    (said.to_string(), None)
}

async fn analyse(
    cfg: &LlmConfig,
    state: &RunState,
    asker: &mut Asker<'_>,
    focus: &str,
    prefix: &str,
) -> Result<StepOutcome, StepFailure> {
    let system = format!(
        "{focus}\n\
        Report only what the diff itself shows. Rules:\n\
        - `verdict`: `looks_safe` if you found nothing concrete, `worth_a_look` for \
          plausible problems, `risky` for a specific likely break.\n\
        - Each finding needs a `claim` (the defect in one sentence), a `trigger` \
          (concrete inputs or state that produce it), and `evidence` quoted \
          VERBATIM from the diff above. If you cannot quote the diff, do not \
          report the finding.\n\
        - Report nothing rather than something vague. \"Consider adding tests\" and \
          \"verify error handling\" are not findings."
    );

    let head = format!(
        "Title: {}\n\nDiffstat:\n{}\n\nDiff:\n",
        state.artifact("pr_title"),
        state.artifact("pr_stat"),
    );
    let fitted = git::fit(
        state.artifact("pr_diff"),
        cfg.input_budget().saturating_sub(head.len()),
    );
    let user = format!("{head}{}", fitted.text);

    // Every string and the list are bounded. A small model at temperature 0
    // can fall into repeating one token inside a string — a 2B model quoting
    // code wrote `\`` until the answer budget ran out — and the cut-off
    // reply is not JSON at all. ollama enforces these bounds while it
    // generates, so a loop is forced to close its string and move on; the
    // longest answer they allow still fits the budget.
    let schema = json!({
        "type": "object",
        "properties": {
            "verdict": { "type": "string", "enum": ["looks_safe", "worth_a_look", "risky"] },
            "summary": { "type": "string", "maxLength": 600 },
            "findings": {
                "type": "array",
                "maxItems": 6,
                "items": {
                    "type": "object",
                    "properties": {
                        "severity": { "type": "string", "enum": ["high", "medium", "low"] },
                        "file":     { "type": "string", "maxLength": 200 },
                        "claim":    { "type": "string", "maxLength": 300 },
                        "trigger":  { "type": "string", "maxLength": 300 },
                        "evidence": { "type": "string", "maxLength": 400 }
                    },
                    "required": ["severity", "file", "claim", "trigger", "evidence"]
                }
            }
        },
        "required": ["verdict", "summary", "findings"]
    });

    let value = complete_json(cfg, &system, &user, &schema, asker).await?;
    let verdict = value["verdict"]
        .as_str()
        .unwrap_or("worth_a_look")
        .to_string();
    let summary = value["summary"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let diff = state.artifact("pr_diff");

    let mut kept = vec![];
    let mut dropped = 0;
    let mut kept_high = 0;
    for finding in value["findings"].as_array().cloned().unwrap_or_default() {
        let evidence = finding["evidence"].as_str().unwrap_or_default();
        // The cheapest hallucination filter there is: if the quote is not in
        // what we sent — in the file the finding names, on a line the change
        // touched — the finding is about code this pull request did not write.
        if !backed(diff, finding["file"].as_str().unwrap_or_default(), evidence) {
            dropped += 1;
            continue;
        }
        if finding["severity"] == "high" {
            kept_high += 1;
        }
        kept.push(format!(
            "[{}] {}\n     file:    {}\n     trigger: {}\n     evidence: {}",
            finding["severity"].as_str().unwrap_or("low"),
            finding["claim"].as_str().unwrap_or_default(),
            finding["file"].as_str().unwrap_or_default(),
            finding["trigger"].as_str().unwrap_or_default(),
            evidence.trim(),
        ));
    }

    let mut analysis = summary.clone();
    if !kept.is_empty() {
        analysis.push_str(&format!("\n\n{}", kept.join("\n\n")));
    }
    if dropped > 0 {
        analysis.push_str(&format!(
            "\n\n({dropped} finding(s) dropped — their quoted evidence was not a line this \
             change touched in the file they named.)"
        ));
    }
    let (verdict, downgraded) = supported_verdict(&verdict, kept_high);
    if let Some(why) = downgraded {
        analysis.push_str(&format!("\n\n({why})"));
    }

    let model = cfg.active_model().to_string();
    let mut artifacts = vec![
        (format!("{prefix}verdict"), verdict.clone()),
        (format!("{prefix}analysis"), analysis.clone()),
        (format!("{prefix}finding_count"), kept.len().to_string()),
    ];
    if !prefix.is_empty() {
        artifacts.push((format!("{prefix}model"), model.clone()));
    }
    Ok(StepOutcome {
        summary: if prefix.is_empty() {
            format!("{verdict} · {} finding(s)", kept.len())
        } else {
            format!("{model}: {verdict} · {} finding(s)", kept.len())
        },
        log: format!("{analysis}{}", fitted.note()),
        artifacts,
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}

/// After a push, the forge works out mergeability a few seconds later and can
/// still report the old conflict meanwhile — merging again straight away would
/// fail on stale news. `$1` is the pull request number. GitHub is asked with
/// `gh`, Azure DevOps (told apart by `origin`) with `az`, whose
/// `succeeded` / `conflicts` are mapped onto GitHub's words.
const WAIT_FOR_FORGE: &str = r#"case "$(git remote get-url origin 2>/dev/null)" in
  *dev.azure.com*|*visualstudio.com*) forge="Azure DevOps" ;;
  *) forge=GitHub ;;
esac
for i in 1 2 3 4 5 6 7 8 9 10; do
  sleep 3
  if [ "$forge" = GitHub ]; then
    state=$(gh pr view "$1" --json mergeable -q .mergeable)
  else
    case "$(az repos pr show --id "$1" --query mergeStatus -o tsv 2>/dev/null)" in
      succeeded) state=MERGEABLE ;;
      conflicts) state=CONFLICTING ;;
      *) state= ;;
    esac
  fi
  [ "$state" = MERGEABLE ] && exit 0
  if [ "$state" = CONFLICTING ] && [ "$i" -gt 3 ]; then
    echo "Pushed, but $forge still reports #$1 as conflicting."; exit 1
  fi
done
echo "Pushed. $forge has not finished rechecking #$1; merging anyway.""#;

/// The part of the Finish script that refuses a resolution which dropped the
/// pull request's change to a file. `$2` is the base branch, `$1` the pull
/// request. A file counts when it conflicted in this merge, the branch changed
/// it since the merge base, it still differed from the base before this merge,
/// and it is now staged exactly as the base has it: every one of its
/// conflicts settled on the base's side.
///
/// Only the files that conflicted, as git lists them under "Conflicts" in the
/// merge message. A file git merged by itself and left as the base has it
/// lost nothing: the base already had the branch's change, which is what a
/// branch merged once and then updated on the base looks like. Counting
/// those stopped a correct merge naming four such files besides the one that
/// conflicted. Lock files are left out too: they are regenerated, not merged,
/// and the base's is as good a start as the branch's.
///
/// Before that, the pull request as a whole: what the merge would still add
/// to the base, leaving out files the base's `.gitignore` ignores (build
/// output committed by mistake is the usual one). Nothing left means the
/// pull request is superseded, the base already has all of it, or the
/// resolution threw its change away. Which of the two git cannot tell when
/// the base made the same change in other words, so the message names the
/// dropped files and leaves the choice: close it as superseded, or start
/// over and pick Current. Its first words are `NOTHING_LEFT`, which is how
/// the step knows to offer closing the pull request.
const KEEPS_THE_CHANGE: &str = r#"mb=$(git merge-base HEAD "origin/$2")
tab=$(printf '\t')
conflicted=$(sed -n "/Conflicts:\$/,\$s/^.$tab//p" "$(git rev-parse --git-path MERGE_MSG)" 2>/dev/null)
lost=$(printf '%s\n' "$conflicted" | while IFS= read -r f; do
  [ -n "$f" ] || continue
  case "${f##*/}" in
    (*.lock|package-lock.json|pnpm-lock.yaml|go.sum|npm-shrinkwrap.json) continue ;;
  esac
  git diff --quiet "$mb" HEAD -- "$f" && continue
  if ! git diff --quiet HEAD "origin/$2" -- "$f" && git diff --cached --quiet "origin/$2" -- "$f"; then printf '  %s\n' "$f"; fi
done)
all=$(git -c core.quotePath=false diff --cached --name-only "origin/$2")
ignored=$(printf '%s\n' "$all" | git check-ignore --no-index --stdin 2>/dev/null)
if [ -z "$ignored" ]; then left=$all; else left=$(printf '%s\n' "$all" | grep -vxF -e "$ignored"); fi
if [ -z "$left" ]; then
  printf 'Nothing left to merge: after this resolution #%s adds nothing to %s. Not committed.\n' "$1" "$2"
  if [ -n "$ignored" ]; then
    n=$(printf '%s\n' "$ignored" | wc -l | tr -d ' ')
    rules=$(printf '%s\n' "$ignored" | git check-ignore --no-index -v --stdin 2>/dev/null | cut -f1 | sed 's/^[^:]*:[^:]*://' | sort -u | head -3 | paste -sd, - | sed 's/,/, /g')
    printf 'The %s file(s) it still adds are ones %s ignores (%s in .gitignore), so they stay out.\n' "$n" "$2" "$rules"
  fi
  if [ -n "$lost" ]; then
    printf '\nIts side of these conflicts was dropped:\n%s\nIf %s already has that change in another form, close #%s as superseded below. If not, start over on those files, pick Current, and Finish again.\n' "$lost" "$2" "$1"
  else
    printf '\n%s already has everything #%s changes: close it as superseded below.\n' "$2" "$1"
  fi
  exit 1
fi
if [ -n "$lost" ]; then
  printf 'Not committed. These files now match %s exactly, so #%s would lose its changes to them:\n%s\nPick Current for its side of those conflicts and Finish again, or commit by hand if dropping them is what you mean.\n' "$2" "$1" "$lost"
  exit 1
fi"#;

/// How a Finish that found nothing left to merge starts what it prints.
pub const NOTHING_LEFT: &str = "Nothing left to merge:";

/// The part of the Finish script that refuses a merge which no longer
/// builds: a conflict settled on the wrong side, or by a model, compiles or
/// it doesn't, and finding out here is a minute where finding out from CI
/// is a push, a wait and another round. Only where the toolchain is known
/// and installed; anywhere else the check is left to CI, as before. A lock
/// file the check brings up to date goes into the merge, rather than being
/// left behind as an edit that stops the merge retried after it.
const STILL_BUILDS: &str = r#"if [ -f Cargo.toml ] && command -v cargo >/dev/null 2>&1; then
  echo "Checking the merged code still builds (cargo check)..."
  if ! cargo check --workspace --all-targets --quiet; then
    printf '\nNot committed: the merged code does not build. Fix the error above in the files it names, then Finish again.\n'; exit 1
  fi
  git diff --quiet -- Cargo.lock 2>/dev/null || git add -- Cargo.lock
elif [ -f go.mod ] && command -v go >/dev/null 2>&1; then
  echo "Checking the merged code still builds (go build)..."
  if ! go build ./...; then
    printf '\nNot committed: the merged code does not build. Fix the error above in the files it names, then Finish again.\n'; exit 1
  fi
fi"#;

/// What to do about edits that clashed when they were put back. The step is
/// done either way; this is the person's to finish in their editor.
fn clashes_note(paths: &[String]) -> String {
    format!(
        "Your edits clashed with the update in {}:\n\n  {}\n\nBoth versions are \
         marked in each file. Keep what you want, `git add` the file, and once all \
         are resolved, `git stash drop` removes the copy kept in the stash.",
        plural_files(paths.len()),
        paths.join("\n  ")
    )
}

fn plural_files(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

#[cfg(test)]
mod tests;
