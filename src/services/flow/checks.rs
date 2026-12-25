//! What runs before a commit can go anywhere: the repository's tests and
//! scripts, catching up with the remote, and the preflight.

use super::*;
use crate::services::probe::FailedCheck;
use std::time::{Duration, Instant};

/// Runs an arbitrary command in the repository.
///
/// `sh -c` rather than an argument array, so what you type in Setup behaves the
/// way it does in a terminal — pipes, flags, `&&` and all.
///
/// stdin matters more than it looks: a subprocess has no terminal, so a script
/// that asks `Proceed? [y/N]` reads EOF and aborts. The `stdin` setting answers
/// it. That is not a way around the confirmation — GitAgent already asked at
/// the approval step, and showed the exact command it was asking about.
/// Runs a command on another machine. See `services::remote` for why no key
/// ever reaches this app.
pub(super) async fn run_remote(
    node: &NodeSpec,
    on_line: &mut dyn FnMut(&str),
) -> Result<StepOutcome, StepFailure> {
    let host = node.setting("host").trim().to_string();
    let command = node.setting("command").trim().to_string();
    if host.is_empty() || command.is_empty() {
        return Err(StepFailure::from(
            "This step needs a host and a command. Set them in Setup.",
        ));
    }

    let (ok, output) = remote::run_streaming(
        &host,
        node.setting("port"),
        node.setting("identity"),
        &command,
        node.setting("stdin"),
        on_line,
    )
    .await;

    if !ok {
        return Err(StepFailure::from(format!(
            "`{command}` failed on {host}.\n\n{output}"
        )));
    }

    Ok(StepOutcome {
        summary: format!("{host} — ok"),
        log: if output.trim().is_empty() {
            format!("{host}: {command}\n\n(no output)")
        } else {
            output.clone()
        },
        artifacts: vec![
            (format!("{}_output", node.id), output),
            (format!("{}_exit", node.id), "0".to_string()),
        ],
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}

/// Runs the project's test suite, and stops the flow if it fails.
///
/// The command is optional: left empty, it is detected from the repository.
/// That is what lets the step ship in the default commit flow — a required
/// setting would make the shipped flow arrive invalid.
///
/// A repository with no suite this recognises finishes `Done`, not `Skipped`.
/// The difference is load-bearing: `Skipped` blocks everything downstream, and
/// "this project has no tests" must not be the thing that stops you committing.
pub(super) async fn run_tests(
    node: &NodeSpec,
    repo: &str,
    on_line: &mut dyn FnMut(&str),
) -> Result<StepOutcome, StepFailure> {
    let configured = node.setting("command").trim().to_string();
    let (command, why) = if configured.is_empty() {
        match testsuite::detect(std::path::Path::new(repo)) {
            Some(suite) => (suite.command, format!("detected from {}", suite.why)),
            None => {
                let said = "No test suite detected in this repository, so there was nothing \
                            to run. Set a command in Setup if that is wrong.";
                on_line(said);
                return Ok(StepOutcome {
                    summary: "No test suite found".into(),
                    log: said.into(),
                    artifacts: vec![
                        (format!("{}_output", node.id), String::new()),
                        (format!("{}_exit", node.id), "none".to_string()),
                    ],
                    nothing_to_do: false,
                    items: vec![],
                    remedies: vec![],
                });
            }
        }
    } else {
        (configured, "set in Setup".to_string())
    };

    on_line(&format!("$ {command}   ({why})"));
    let (ok, output) = git::run_shell_streaming(repo, &command, "", on_line).await;
    if !ok {
        return Err(StepFailure::from(format!(
            "Tests failed.\n\n$ {command}   ({why})\n\n{output}"
        )));
    }

    Ok(StepOutcome {
        summary: format!("{command} — passed"),
        log: if output.trim().is_empty() {
            format!("$ {command}   ({why})\n\n(no output)")
        } else {
            format!("$ {command}   ({why})\n\n{output}")
        },
        artifacts: vec![
            (format!("{}_output", node.id), output),
            (format!("{}_exit", node.id), "0".to_string()),
        ],
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}

pub(super) async fn run_script(
    node: &NodeSpec,
    repo: &str,
    trust: &dyn Fn() -> Trust,
    on_line: &mut dyn FnMut(&str),
) -> Result<StepOutcome, StepFailure> {
    let command = node.setting("command").trim().to_string();
    if command.is_empty() {
        return Err(StepFailure::from(
            "This step has no command. Set one in Setup.",
        ));
    }

    // A release cuts whatever this copy has, so this copy has to be current
    // first — see `catch_up`.
    let release = is_release(&command);
    let mut caught_up = None;
    let mut waited = false;
    let mut reruns = Reruns::default();
    loop {
        if !release {
            break;
        }
        // Again after a wait: more may have been merged meanwhile.
        if let Some(note) = catch_up(repo).await? {
            on_line(&note);
            caught_up = Some(note);
        }
        if let Some(tag) = released_already(repo).await {
            return Ok(StepOutcome::nothing(format!(
                "Already released — {tag} is the latest, and nothing has been committed \
                 since. `{command}` was not run: it would cut an empty version."
            )));
        }
        match checks_verdict(repo, &command).await {
            Verdict::Clear => break,
            Verdict::Unread if !waited => break,
            Verdict::Unread => {
                return Err(StepFailure::from(format!(
                    "Not released: GitHub stopped answering after the wait for the checks, \
                     so nothing says they passed. `{command}` was not run. Check the \
                     connection, then retry this step."
                )));
            }
            Verdict::Held {
                pr,
                mut failure,
                rerun,
            } => {
                // In a trusted run nobody is there to press the button.
                if !trust().waits() {
                    return Err(failure);
                }
                if let Err(why) =
                    settle_checks(repo, &pr, rerun, &mut reruns, true, None, trust, on_line).await
                {
                    if !why.is_empty() {
                        failure.message.push_str(&format!("\n\n{why}"));
                    }
                    return Err(failure);
                }
                waited = true;
            }
        }
    }

    let (ok, output) =
        git::run_shell_streaming(repo, &command, node.setting("stdin"), on_line).await;
    if !ok {
        let found = if release {
            let upstream = git::upstream(repo).await;
            ReleaseFindings {
                unpushed_notes: unpushed_notes(repo, &upstream).await,
                upstream,
                unpushed_tag: if push_rejected(&output) {
                    git::unpushed_release_tag(repo).await
                } else {
                    None
                },
            }
        } else {
            ReleaseFindings::default()
        };
        return Err(script_failure(&command, output, &found));
    }

    let output = match caught_up {
        Some(note) => format!("{note}\n\n{output}"),
        None => output,
    };
    Ok(StepOutcome {
        summary: format!("{command} — ok"),
        log: if output.trim().is_empty() {
            format!("{command}\n\n(no output)")
        } else {
            output.clone()
        },
        artifacts: vec![
            (format!("{}_output", node.id), output),
            (format!("{}_exit", node.id), "0".to_string()),
        ],
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}

/// The newest pull request a release would ship, its checks having failed.
pub(super) struct RedChecks {
    /// `#92`.
    pub pr: String,
    /// The sentence naming it and its failed checks.
    pub reason: String,
    pub failed: Vec<FailedCheck>,
    /// The error in the code a check stopped on, from its log. Running it
    /// again cannot pass then.
    pub error: Option<String>,
    /// None of them ran: GitHub had no runner free. See `checkhint::no_runner`.
    pub no_runner: bool,
}

/// Failed checks to run again.
pub(crate) struct Again {
    /// Their Actions runs, from `rerunnable`.
    pub runs: Vec<String>,
    /// They never ran, for want of a runner: `Reruns` counts these apart.
    pub no_runner: bool,
}

/// How many times failed checks were run again so far.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Reruns {
    /// After a run that failed.
    pub failed: usize,
    /// After one that found no runner.
    pub no_runner: usize,
}

impl Reruns {
    /// How long to wait before the next try, or why there is none.
    pub(crate) fn pause(&self, no_runner: bool) -> Result<Duration, String> {
        if no_runner {
            return NO_RUNNER_PAUSES
                .get(self.no_runner)
                .map(|minutes| Duration::from_secs(minutes * 60))
                .ok_or_else(|| {
                    format!(
                        "GitHub still had no runner free after {} more tries over several \
                         hours, so this one is yours.",
                        self.no_runner
                    )
                });
        }
        if self.failed >= RERUN_LIMIT {
            return Err(format!(
                "The failed checks were already run again {RERUN_LIMIT} times, so this \
                 one is yours."
            ));
        }
        Ok(Duration::ZERO)
    }
}

/// The runs to start again, when that could change the result: none when the
/// code is at fault, or when one of the checks is not an Actions run.
pub(crate) fn rerunnable(failed: &[FailedCheck], error: Option<&str>) -> Vec<String> {
    if error.is_some() {
        return vec![];
    }
    actions_runs(failed)
}

/// The error in the code the first of `failed` to show one stopped on.
pub(crate) async fn error_in_code(repo: &str, failed: &[FailedCheck]) -> Option<String> {
    for check in failed {
        let Some(job) = crate::services::checkhint::job_id(&check.url) else {
            continue;
        };
        if let Ok(log) = git::job_log(repo, &job).await {
            if let Some(error) = crate::services::checkhint::code_error(&log) {
                return Some(error);
            }
        }
    }
    None
}

/// Waits for Actions runs to finish; `rerun` starts their failed checks again
/// first, and then only a pass will do. With `wait`, any end will: the step
/// runs again and reads the result itself, so red checks get their own fix.
/// A run someone already restarted is waited for too.
/// Arguments: `rerun` or `wait`, the pause before the first look, the one
/// between looks, then the run ids.
const WAIT_FOR_CHECKS: &str = r#"mode="$1"; first="$2"; pause="$3"; shift 3
[ "$mode" = wait ] || for run in "$@"; do
  gh run rerun "$run" --failed ||
    [ "$(gh run view "$run" --json status -q .status)" != completed ] || exit 1
done
sleep "$first"
for run in "$@"; do
  misses=0
  while :; do
    state=$(gh run view "$run" --json status,conclusion -q '.status + " " + .conclusion' 2>/dev/null)
    case "$state" in
      "completed success") break ;;
      completed*)
        [ "$mode" = wait ] && break
        echo "The checks ran again and did not pass (${state#completed })."
        gh run view "$run" --json url -q .url
        exit 1 ;;
      "")
        misses=$((misses + 1))
        if [ "$misses" -ge 10 ]; then
          echo "GitHub has not answered for several minutes. The checks carry on without GitAgent."
          exit 1
        fi ;;
      *) misses=0 ;;
    esac
    sleep "$pause"
  done
done
echo "The checks have finished.""#;

/// A release stopped by failed checks: what to do about it, on a button.
pub(super) fn release_refused(command: &str, red: &RedChecks) -> StepFailure {
    let RedChecks {
        pr, reason, error, ..
    } = red;
    let runs = rerunnable(&red.failed, red.error.as_deref());
    let open = || open_checks(&format!("Open the failed checks of {pr} on GitHub"), pr);
    let (advice, remedy) = match error {
        Some(error) => (
            format!(
                "The code has an error, so running the checks again won\u{2019}t \
                 help:\n\n  {error}\n\nFix it in a new pull request, merge it once its \
                 checks pass, then release again."
            ),
            open(),
        ),
        None if !runs.is_empty() => {
            let why = if red.no_runner {
                "That says nothing about the code, and no other check failed."
            } else {
                "The logs show no error in the code, so it may be CI itself (a timeout, a \
                 runner that stopped, a flaky test)."
            };
            let mut args = vec!["-c", WAIT_FOR_CHECKS, "sh", "rerun", "15", "30"];
            args.extend(runs.iter().map(String::as_str));
            let display = runs
                .iter()
                .map(|r| format!("gh run rerun {r} --failed && gh run watch {r} --exit-status"))
                .collect::<Vec<_>>()
                .join(" && ");
            (
                format!(
                    "{why} The button below runs only the failed checks again, waits for \
                     them, and carries on with the release once they pass."
                ),
                Remedy {
                    display,
                    ..Remedy::new("Run the failed checks again, then release", "sh", &args)
                },
            )
        }
        None => (
            "At least one of them does not run on GitHub Actions, so it can\u{2019}t be run \
             again from here. Open it to see why it failed, then release again once it \
             passes."
                .to_string(),
            open(),
        ),
    };
    StepFailure {
        message: format!(
            "Not released: {reason} `{command}` was not run.\n\n{advice}{}",
            links(&red.failed)
        ),
        remedies: vec![remedy],
    }
}

/// A release stopped because checks have not finished: nothing says yet that
/// what it would ship builds.
pub(super) fn release_waits(
    command: &str,
    pr: &str,
    since: Option<&str>,
    unfinished: &[FailedCheck],
) -> StepFailure {
    let names: Vec<&str> = unfinished.iter().map(|c| c.name.as_str()).collect();
    let since = since.map_or(String::new(), |t| format!(" since {t}"));
    let runs = actions_runs(unfinished);
    let (advice, remedy) = if runs.is_empty() {
        (
            "At least one of them does not run on GitHub Actions, so it can\u{2019}t be \
             followed from here. Release again once they have passed.",
            open_checks(&format!("Open the checks of {pr} on GitHub"), pr),
        )
    } else {
        let mut args = vec!["-c", WAIT_FOR_CHECKS, "sh", "wait", "0", "30"];
        args.extend(runs.iter().map(String::as_str));
        let display = runs
            .iter()
            .map(|r| format!("gh run watch {r}"))
            .collect::<Vec<_>>()
            .join(" && ");
        (
            "The button below waits for them, then carries on with the release if they \
             passed.",
            Remedy {
                display,
                ..Remedy::new("Wait for the checks, then release", "sh", &args)
            },
        )
    };
    StepFailure {
        message: format!(
            "Not released yet: the checks of {pr}, the newest pull request merged{since}, \
             have not finished ({}). `{command}` was not run.\n\n{advice}{}",
            names.join(", "),
            links(unfinished)
        ),
        remedies: vec![remedy],
    }
}

/// The Actions runs `checks` belong to, once each. Empty when one of them is
/// not an Actions run: following the others would not settle it.
fn actions_runs(checks: &[FailedCheck]) -> Vec<String> {
    let runs: Option<std::collections::BTreeSet<String>> = checks
        .iter()
        .map(|c| crate::services::checkhint::run_id(&c.url))
        .collect();
    runs.unwrap_or_default().into_iter().collect()
}

fn open_checks(label: &str, pr: &str) -> Remedy {
    let number = pr.trim_start_matches('#');
    Remedy::completes(label, "gh", &["pr", "checks", number, "--web"])
}

/// Each check's page, as a list under the message.
fn links(checks: &[FailedCheck]) -> String {
    let lines: Vec<String> = checks
        .iter()
        .filter(|c| !c.url.is_empty())
        .map(|c| format!("- {}: {}", c.name, c.url))
        .collect();
    if lines.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", lines.join("\n"))
    }
}

/// How long a trusted run waits for checks before leaving it to the person. A run
/// with no runner free is cancelled by GitHub well before that.
const WAIT_LIMIT: Duration = Duration::from_secs(2 * 60 * 60);

/// How many times one step under Trust all runs failed checks again. Past
/// it they are not passing by luck, and each try costs CI minutes.
const RERUN_LIMIT: usize = 2;

/// Minutes to wait before each new try at checks no runner took. A shortage
/// passes with time and costs no CI minutes, so these tries are more than
/// `RERUN_LIMIT` and spread out. GitHub itself looks for a runner for some 15
/// minutes at each, so all of them make about four hours.
pub(crate) const NO_RUNNER_PAUSES: [u64; 6] = [0, 10, 20, 30, 30, 30];

/// In a trusted run, does what a person would about the checks of `pr` (`#92`)
/// and returns once none is running: starts the failed ones of `rerun` again
/// (Trust all only: anywhere else they are the person's),
/// or with `None` only waits. How they ended is for the caller to read.
///
/// `Err` when it is the person's turn, with what was tried, if anything.
/// `reruns` counts across calls, so a step can't go round forever. Without
/// `wait` it only starts them, and returns while they run. With `head`, the
/// commit being checked, it also returns as soon as another one is pushed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_checks(
    repo: &str,
    pr: &str,
    rerun: Option<Again>,
    reruns: &mut Reruns,
    wait: bool,
    head: Option<&str>,
    trust: &dyn Fn() -> Trust,
    on_line: &mut dyn FnMut(&str),
) -> Result<(), String> {
    match rerun {
        None if !wait => {}
        None => on_line(&format!("Waiting for the checks of {pr}, then going on.")),
        // Nothing a re-run would change.
        Some(again) if again.runs.is_empty() || trust() != Trust::All => return Err(String::new()),
        Some(Again { runs, no_runner }) => {
            let pause = reruns.pause(no_runner)?;
            if wait && !pause.is_zero() {
                on_line(&format!(
                    "GitHub had no runner free for the checks of {pr}. Trying again in {} \
                     minutes.",
                    pause.as_secs() / 60
                ));
                if !sleep_trusted(pause, trust, on_line).await {
                    return Err("The wait for a free runner stopped: Trust all was turned \
                                off."
                        .into());
                }
                // Someone may have run them again, or pushed, meanwhile: the
                // caller reads what is there now.
                if let Some((rollup, now)) = read_checks(repo, pr).await {
                    let red = crate::services::probe::rollup(&rollup)
                        == crate::services::probe::Checks::Failing;
                    if !red || head.is_some_and(|h| h != now) {
                        return Ok(());
                    }
                }
            }
            let gh = |args: Vec<String>| async move {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                git::run(repo, "gh", &args).await
            };
            match rerun_failed(&runs, gh).await {
                Ok(true) => {
                    let (tries, limit) = if no_runner {
                        (&mut reruns.no_runner, NO_RUNNER_PAUSES.len())
                    } else {
                        (&mut reruns.failed, RERUN_LIMIT)
                    };
                    *tries += 1;
                    let why = if no_runner {
                        ", which no runner had taken,"
                    } else {
                        ""
                    };
                    on_line(&format!(
                        "Running the failed checks of {pr}{why} again ({tries} of {limit})."
                    ));
                }
                Ok(false) => on_line(&format!(
                    "The checks of {pr} are still going: waiting for them."
                )),
                Err(e) => return Err(format!("The failed checks could not be run again: {e}")),
            }
            if wait {
                // GitHub takes a moment to show them as queued.
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        }
    }
    if !wait {
        return Ok(());
    }
    let finished = wait_for_checks(
        || async {
            let (rollup, now) = read_checks(repo, pr).await?;
            Some(match head {
                Some(head) if head != now => Seen::Moved,
                _ => Seen::Checks(rollup),
            })
        },
        || trust().waits(),
        crate::services::poll::Backoff::build(),
        WAIT_LIMIT,
        on_line,
    )
    .await;
    if finished {
        Ok(())
    } else {
        Err("The wait for the checks stopped before they finished.".into())
    }
}

/// Sleeps for `pause`: `false` as soon as Trust all is turned off.
pub(crate) async fn sleep_trusted(
    pause: Duration,
    trust: &dyn Fn() -> Trust,
    on_line: &mut dyn FnMut(&str),
) -> bool {
    let until = Instant::now() + pause;
    let mut said = Instant::now();
    loop {
        if trust() != Trust::All {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        // A client following the run over MCP reads silence as a hang.
        if said.elapsed() > Duration::from_secs(5 * 60) {
            on_line(&format!(
                "Trying again in about {} minutes.",
                left.as_secs().div_ceil(60)
            ));
            said = Instant::now();
        }
        tokio::time::sleep(left.min(Duration::from_secs(5))).await;
    }
}

/// Starts the failed checks of `runs` again: whether any was started. `false`
/// when every run is still going, which `gh` refuses to restart.
pub(crate) async fn rerun_failed<F>(
    runs: &[String],
    gh: impl Fn(Vec<String>) -> F,
) -> Result<bool, String>
where
    F: std::future::Future<Output = Result<String, String>>,
{
    let words = |args: &[&str]| args.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let mut started = false;
    for run in runs {
        let Err(refused) = gh(words(&["run", "rerun", run, "--failed"])).await else {
            started = true;
            continue;
        };
        let status = gh(words(&[
            "run", "view", run, "--json", "status", "-q", ".status",
        ]))
        .await;
        if !status.is_ok_and(|s| s.trim() != "completed") {
            return Err(refused);
        }
    }
    Ok(started)
}

/// What the newest merged pull request's checks say about releasing now.
enum Verdict {
    /// Nothing against it.
    Clear,
    /// GitHub could not be asked.
    Unread,
    Held {
        pr: String,
        failure: StepFailure,
        /// The runs whose failed checks may pass a second time, empty when
        /// the code is at fault or they are not Actions runs. `None` when
        /// nothing failed: the checks are only not finished.
        rerun: Option<Again>,
    },
}

/// Why a release must not be cut now, if it must not: the newest pull request
/// merged since the last tag failed its checks, or they have not finished.
///
/// The apps' CI runs on pull requests, not on main, so main's own commits
/// carry no result: the newest pull request's run is the latest word on
/// whether main builds — an older red one a later green one fixed is not.
/// Only GitHub is read; anywhere else, and when GitHub can't be asked, the
/// release goes ahead as before.
async fn checks_verdict(repo: &str, command: &str) -> Verdict {
    let Some((newest, since)) = newest_merged(repo).await else {
        return Verdict::Clear;
    };
    let Some((rollup, _)) = read_checks(repo, &newest).await else {
        return Verdict::Unread;
    };
    let rollup = &rollup;
    if crate::services::probe::rollup(rollup) == crate::services::probe::Checks::Pending {
        let unfinished = crate::services::probe::unfinished_checks(rollup);
        let failure = release_waits(command, &newest, since.as_deref(), &unfinished);
        return Verdict::Held {
            pr: newest,
            failure,
            rerun: None,
        };
    }
    let Some(reason) = red_reason(&newest, since.as_deref(), rollup) else {
        return Verdict::Clear;
    };
    let failed = crate::services::probe::failed_checks(rollup);
    let error = error_in_code(repo, &failed).await;
    let no_runner = error.is_none()
        && crate::services::checkhint::no_runner(repo, failed.iter().map(|c| c.url.as_str())).await;
    let red = RedChecks {
        reason: if no_runner {
            never_ran(&newest, since.as_deref(), &failed)
        } else {
            reason
        },
        pr: newest,
        failed,
        error,
        no_runner,
    };
    Verdict::Held {
        failure: release_refused(command, &red),
        rerun: Some(Again {
            runs: rerunnable(&red.failed, red.error.as_deref()),
            no_runner: red.no_runner,
        }),
        pr: red.pr,
    }
}

/// The newest pull request merged since the last tag, and that tag. `None`
/// when there is none, or the repository is not on GitHub.
async fn newest_merged(repo: &str) -> Option<(String, Option<String>)> {
    let url = git::remote_url(repo).await?;
    if forge::detect(&url) != Forge::GitHub {
        return None;
    }
    let since = git::run(repo, "git", &["describe", "--tags", "--abbrev=0", "HEAD"])
        .await
        .ok()
        .map(|t| t.trim().to_string());
    let range = since.as_ref().map(|t| format!("{t}..HEAD"));
    let mut args = vec!["log", "--format=%s", "-n", "200"];
    if let Some(range) = &range {
        args.push(range);
    }
    let subjects: Vec<String> = git::run(repo, "git", &args)
        .await
        .ok()?
        .lines()
        .map(str::to_string)
        .collect();
    let newest = crate::services::release::pr_numbers(&subjects)
        .into_iter()
        .next()?;
    Some((newest, since))
}

/// The checks of pull request `pr` (`#92`) and the commit they are for, or
/// `None` when GitHub can't be asked.
async fn read_checks(repo: &str, pr: &str) -> Option<(serde_json::Value, String)> {
    let number = pr.trim_start_matches('#');
    let json = git::run(
        repo,
        "gh",
        &[
            "pr",
            "view",
            number,
            "--json",
            "statusCheckRollup,headRefOid",
        ],
    )
    .await
    .ok()?;
    let mut value: serde_json::Value = serde_json::from_str(&json).ok()?;
    let head = value["headRefOid"].as_str().unwrap_or_default().to_string();
    Some((value["statusCheckRollup"].take(), head))
}

/// What one look during the wait found.
pub(super) enum Seen {
    Checks(serde_json::Value),
    /// The pull request is on another commit than the one waited for.
    Moved,
}

/// Looks at a pull request's checks until none is running: whether that
/// happened. `false` when the run stopped being trusted meanwhile, `limit` passed
/// or GitHub stopped answering — the person decides then. How the checks
/// ended is for the caller to read.
pub(super) async fn wait_for_checks<F>(
    mut look: impl FnMut() -> F,
    trusted: impl Fn() -> bool,
    mut backoff: crate::services::poll::Backoff,
    limit: Duration,
    on_line: &mut dyn FnMut(&str),
) -> bool
where
    F: std::future::Future<Output = Option<Seen>>,
{
    let started = Instant::now();
    let mut said = Instant::now();
    let mut names = String::new();
    let mut misses = 0;
    loop {
        if !trusted() {
            on_line("This run is no longer trusted, so it no longer waits by itself.");
            return false;
        }
        match look().await {
            Some(Seen::Moved) => {
                on_line("New commits were pushed to the pull request.");
                return true;
            }
            Some(Seen::Checks(rollup)) => {
                misses = 0;
                // Not the overall verdict, which is red as soon as one is:
                // a run can only be started again once it is over.
                let unfinished = crate::services::probe::unfinished_checks(&rollup);
                if unfinished.is_empty() {
                    on_line("The checks have finished.");
                    return true;
                }
                let now = unfinished
                    .into_iter()
                    .map(|c| c.name)
                    .collect::<Vec<_>>()
                    .join(", ");
                // Also now and then with nothing new: a client following
                // the run over MCP reads silence as a hang.
                if now != names || said.elapsed() > Duration::from_secs(5 * 60) {
                    on_line(&format!("Not finished: {now}"));
                    names = now;
                    said = Instant::now();
                }
            }
            None => {
                misses += 1;
                if misses >= 10 {
                    on_line("GitHub has not answered for several minutes.");
                    return false;
                }
            }
        }
        if started.elapsed() >= limit {
            on_line("The checks have been going for too long, so this stopped waiting.");
            return false;
        }
        backoff.sleep().await;
    }
}

/// What `checks_verdict` says about one pull request's checks: something
/// only when they failed.
pub(super) fn red_reason(
    pr: &str,
    since: Option<&str>,
    rollup: &serde_json::Value,
) -> Option<String> {
    if crate::services::probe::rollup(rollup) != crate::services::probe::Checks::Failing {
        return None;
    }
    let names: Vec<String> = crate::services::probe::failed_checks(rollup)
        .into_iter()
        .map(|f| f.name)
        .collect();
    let since = since.map_or(String::new(), |t| format!(" since {t}"));
    Some(format!(
        "{pr}, the newest pull request merged{since}, failed its checks ({}).",
        names.join(", ")
    ))
}

/// `red_reason` for checks that found no runner: they did not fail, and
/// saying so sent people looking for a bug that isn't there.
pub(super) fn never_ran(pr: &str, since: Option<&str>, failed: &[FailedCheck]) -> String {
    let names: Vec<&str> = failed.iter().map(|f| f.name.as_str()).collect();
    let since = since.map_or(String::new(), |t| format!(" since {t}"));
    format!(
        "some checks of {pr}, the newest pull request merged{since}, never ran, because \
         GitHub had no runner free for them ({}).",
        names.join(", ")
    )
}

/// The tag HEAD already is, when nothing has been committed since the last
/// release. A second run of a release flow — a trusted run going round again,
/// or two runs at once — lands here, and must stop rather than cut a version
/// with nothing in it. Tags are fetched first, so a release made from another
/// copy counts too.
pub(super) async fn released_already(repo: &str) -> Option<String> {
    let _ = git::run(repo, "git", &["fetch", "origin", "--tags", "--quiet"]).await;
    let tag = git::run(repo, "git", &["describe", "--tags", "--abbrev=0", "HEAD"])
        .await
        .ok()?
        .trim()
        .to_string();
    let since: usize = git::run(
        repo,
        "git",
        &["rev-list", "--count", &format!("{tag}..HEAD")],
    )
    .await
    .ok()?
    .trim()
    .parse()
    .ok()?;
    (!tag.is_empty() && since == 0).then_some(tag)
}

/// Whether this copy has commits `upstream` lacks, every one of them
/// GitAgent's own release notes.
async fn only_own_notes(repo: &str, upstream: &str) -> bool {
    let range = format!("{upstream}..HEAD");
    git::run(repo, "git", &["log", "--format=%s", &range])
        .await
        .is_ok_and(|out| {
            let mut subjects = out.lines().filter(|l| !l.trim().is_empty()).peekable();
            subjects.peek().is_some()
                && subjects.all(|s| s.trim() == crate::services::notes::COMMIT_MESSAGE)
        })
}

/// The tracked branch's name when it has nothing this copy lacks, and lacks
/// only release notes committed here.
pub(super) async fn unpushed_notes(repo: &str, upstream: &git::Upstream) -> Option<String> {
    if *upstream != git::Upstream::UpToDate || !only_own_notes(repo, "@{u}").await {
        return None;
    }
    let tracking = git::run(
        repo,
        "git",
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .await
    .ok()?;
    Some(tracking.trim().to_string())
}

/// Whether a script stopped over this copy and `tracking` differing: the
/// reason it gave names that branch. A script that marks no reason is read
/// whole.
fn refused_over(output: &str, tracking: &str) -> bool {
    let reasons = super::stop_reasons(output);
    if reasons.is_empty() {
        output.contains(tracking)
    } else {
        reasons.iter().any(|r| r.contains(tracking))
    }
}

/// When the only commits this copy has that `upstream` lacks are GitAgent's
/// own release-notes commits — written moments ago, never pushed, with a pull
/// request merged on the forge meanwhile — sorts them out without a person:
///
/// - already on `upstream` (a later pull request carried them): the local copy
///   is dropped, losing nothing;
/// - otherwise: put back on top of `upstream`.
///
/// `Ok(None)` when it is not that case, or work in progress is in the way;
/// `Err` with a sentence for the person when putting them back clashed —
/// undone, nothing changed.
pub(crate) async fn settle_own_notes(repo: &str, upstream: &str) -> Result<Option<String>, String> {
    let ours = only_own_notes(repo, upstream).await;
    let clean = git::run(
        repo,
        "git",
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            git::IGNORE_DIRTY_SUBMODULES,
        ],
    )
    .await
    .is_ok_and(|out| out.trim().is_empty());
    if !ours || !clean {
        return Ok(None);
    }

    // Every line those commits add is already in upstream's changelog: the
    // notes went in with a later pull request, and replaying them would only
    // clash with themselves.
    let added = git::run(repo, "git", &["diff", &format!("{upstream}...HEAD")])
        .await
        .unwrap_or_default();
    let theirs = git::run(repo, "git", &["show", &format!("{upstream}:CHANGELOG.md")])
        .await
        .unwrap_or_default();
    let new_lines: Vec<&str> = added
        .lines()
        .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
        .map(|l| l[1..].trim_end())
        .filter(|l| !l.trim().is_empty())
        .collect();
    if !new_lines.is_empty()
        && new_lines
            .iter()
            .all(|l| theirs.lines().any(|t| t.trim_end() == *l))
    {
        git::run(repo, "git", &["reset", "--keep", upstream])
            .await
            .map_err(|e| format!("Could not drop the local copy of the release notes: {e}"))?;
        return Ok(Some(format!(
            "The release notes committed here were already on {upstream}, carried by a \
             later pull request, so the local copy was dropped."
        )));
    }

    match git::run(repo, "git", &["rebase", "--quiet", upstream]).await {
        Ok(_) => Ok(Some(format!(
            "{upstream} moved on after the release notes were committed here, so the \
             notes commit was put back on top of it."
        ))),
        Err(e) => {
            let _ = git::run(repo, "git", &["rebase", "--abort"]).await;
            Err(format!(
                "Putting the release notes commit back on top of {upstream} clashed, so \
                 that was undone and nothing changed — most likely both edited \
                 CHANGELOG.md. The button below does the same, and leaves the clash \
                 marked in the file for you to resolve.\n\n{e}"
            ))
        }
    }
}

/// Brings the branch up to date with origin before a release reads it.
///
/// A release only ships what this copy has. A pull request merged on the
/// forge's website never reaches it until something pulls — the review flow's
/// `sync` does, but nothing else — so without this the release saw no new
/// commits and no notes, and offered to ship build-only a version that held a
/// real change.
///
/// A fast-forward is done without asking: it only adds commits origin already
/// has, and loses nothing. Anything else — local changes in the way, or local
/// commits origin lacks — stops the step with the fix on a button, because
/// that one rewrites history and should be seen first.
///
/// `Ok(Some(note))` when it pulled, for the step's log.
pub(crate) async fn catch_up(repo: &str) -> Result<Option<String>, StepFailure> {
    // An autostash whose edits clashed leaves this copy up to date but with
    // conflict markers in files — a release must not read those.
    let clashed = git::unmerged_paths(repo).await;
    if !clashed.is_empty() {
        return Err(StepFailure::from(format!(
            "This copy is up to date, but these files still have both versions \
             marked from your edits clashing with the update:\n\n  {}\n\nKeep what \
             you want in each, `git add` it, then retry this step. Once all are \
             resolved, `git stash drop` removes the copy kept in the stash.",
            clashed.join("\n  ")
        )));
    }
    let (tracking, behind, ahead) = match git::upstream(repo).await {
        git::Upstream::Behind {
            tracking,
            behind,
            ahead,
        } => (tracking, behind, ahead),
        git::Upstream::Unreachable { tracking, error } => {
            return Err(StepFailure::from(format!(
                "Could not reach {tracking} to check for work merged there since this \
                 copy last looked, so nothing was released: a version cut now could \
                 leave that work out. Check the connection, or that git can still \
                 sign in to the remote, then retry this step.\n\n{}",
                error.trim()
            )));
        }
        git::Upstream::Unknown | git::Upstream::UpToDate => return Ok(None),
    };
    let commits = plural(behind, "commit");

    if ahead == 0 {
        return match git::run(repo, "git", &["merge", "--ff-only", "--quiet", "@{u}"]).await {
            Ok(_) => Ok(Some(format!(
                "Pulled {commits} from {tracking} first, so the release includes them."
            ))),
            Err(e) => Err(StepFailure {
                remedies: if git::local_changes_in_the_way(&e) {
                    vec![autostash_remedy("@{u}")]
                } else {
                    vec![]
                },
                message: format!(
                    "{tracking} has {commits} this copy does not, and local changes are \
                     in the way of pulling them. Commit or stash them, then retry this \
                     step — a release cut from here would leave those commits out.\n\n{e}"
                ),
            }),
        };
    }

    // A release commit from an earlier, rejected attempt is the most likely
    // reason to be ahead here, and pulling on top of it is the wrong fix.
    if let Some(tag) = git::unpushed_release_tag(repo).await {
        return Err(StepFailure {
            message: unpushed_release_message(&tag, &tracking, behind),
            remedies: vec![undo_release_remedy(&tag)],
        });
    }

    let mut clash = String::new();
    match settle_own_notes(repo, "@{u}").await {
        Ok(Some(note)) => return Ok(Some(note)),
        Ok(None) => {}
        Err(why) => clash = format!("\n\n{why}"),
    }
    Err(StepFailure {
        message: format!(
            "{tracking} has {commits} this copy does not, and this copy has {} that \
             {tracking} does not. Bring them together before releasing — a release \
             cut from here would leave origin's commits out, and its push would be \
             rejected anyway.{clash}",
            plural(ahead, "commit")
        ),
        remedies: vec![Remedy::new(
            "Pull, and replay your commits on top",
            "git",
            &["pull", "--rebase"],
        )],
    })
}

/// A failed script's message: the reason it gave for stopping first, when it
/// gave one, then everything it printed.
fn stopped(command: &str, output: &str) -> String {
    let reasons = super::stop_reasons(output);
    if reasons.is_empty() {
        format!("`{command}` failed.\n\n{output}")
    } else {
        format!(
            "`{command}` stopped:\n\n{}\n\nEverything it printed:\n\n{output}",
            reasons.join("\n")
        )
    }
}

/// A script is opaque, but a release stopping is common enough, and its
/// causes recognisable enough, that the choice belongs on screen rather than
/// in a terminal.
pub(super) fn script_failure(
    command: &str,
    output: String,
    found: &ReleaseFindings,
) -> StepFailure {
    if !is_release(command) {
        return StepFailure::from(stopped(command, &output));
    }
    let behind = match &found.upstream {
        git::Upstream::Behind {
            tracking, behind, ..
        } => Some((tracking.as_str(), *behind)),
        _ => None,
    };

    // The script got as far as committing and tagging, then lost the push.
    if push_rejected(&output) {
        if let Some(tag) = &found.unpushed_tag {
            let (tracking, behind) = behind.unwrap_or(("origin", 0));
            return StepFailure {
                message: format!(
                    "{}\n\n{output}",
                    unpushed_release_message(tag, tracking, behind)
                ),
                remedies: vec![undo_release_remedy(tag)],
            };
        }
        return StepFailure {
            message: stopped(command, &output),
            remedies: pull_remedy(&output),
        };
    }

    // GitAgent commits the notes without pushing them, and a script may insist
    // that the branch match origin exactly.
    if let Some(tracking) = &found.unpushed_notes {
        if refused_over(&output, tracking) {
            if let Some(remedy) = push_notes_remedy(tracking) {
                return StepFailure {
                    message: format!(
                        "{}\n\nThe release notes are committed here but not on {tracking} \
                         yet, and they are all it lacks. Push them, and the release runs \
                         again.",
                        stopped(command, &output)
                    ),
                    remedies: vec![remedy],
                };
            }
        }
    }

    let wants_notes = output.contains("--no-notes") && !command.contains("--no-notes");
    if !wants_notes {
        return StepFailure::from(stopped(command, &output));
    }

    // No notes here may only mean they have not been pulled yet. Offering a
    // build-only release then would ship a real change with no notes.
    if let Some((tracking, behind)) = behind {
        let commits = plural(behind, "commit");
        return StepFailure {
            message: format!(
                "The release stopped because CHANGELOG.md has nothing under [Unreleased] \
                 — but {tracking} has {commits} this copy does not, and the notes are \
                 likely among them. Nothing was bumped, tagged or pushed.\n\n\
                 Pull them and retry: the release then runs on what origin has.\n\n{output}"
            ),
            remedies: vec![Remedy::new(
                &format!("Pull the {commits}, then release again"),
                "git",
                &["pull", "--rebase"],
            )],
        };
    }

    let build_only = format!("{command} --no-notes");
    StepFailure {
        message: format!(
            "The release stopped because CHANGELOG.md has nothing under [Unreleased], \
             so this version would ship with no release notes. Nothing was bumped, \
             tagged or pushed.\n\n\
             If users will notice something in this release, add the notes under \
             [Unreleased] in CHANGELOG.md, commit and push them, then retry this step.\n\n\
             If nothing users can see changed (CI, scripts, docs), release it as \
             build-only below.\n\n{output}"
        ),
        remedies: vec![Remedy::completes(
            "Release as build-only, with no notes",
            "sh",
            &["-c", &build_only],
        )],
    }
}

pub(super) async fn preflight(repo: &str, cfg: &LlmConfig) -> Result<StepOutcome, StepFailure> {
    // Before anything else: a repository part-way through a rebase or a merge
    // cannot do anything a flow would ask of it, and the state is the single
    // most disorienting one git has — the prompt says HEAD, ordinary commands
    // refuse, and nothing says which of continue/abort applies. Say where you
    // are and offer both moves.
    if let Some(state) = git::in_progress(repo).await {
        let changes = git::status(repo).await.unwrap_or_default();
        let stuck = git::conflicted(&changes);

        let what = if stuck.is_empty() {
            format!(
                "A {} is in progress with nothing left conflicting — it just needs finishing.",
                state.label()
            )
        } else {
            format!(
                "A {} is in progress. Git is waiting on {} file(s):\n{}\n\n\
                 Resolve them above — Resolve with AI proposes a merge of each \
                 conflict for you to check, or pick a side yourself — or in your \
                 editor, where each has <<<<<<< markers, then finish below. \
                 Nothing else can run until this is settled.",
                state.label(),
                stuck.len(),
                stuck
                    .iter()
                    .map(|p| format!("  {p}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };

        let finish_args = state.finish_args();
        let abort_args = state.abort_args();
        let finish: Vec<&str> = finish_args.iter().map(|s| &**s).collect();
        let abort: Vec<&str> = abort_args.iter().map(|s| &**s).collect();

        return Err(StepFailure {
            message: what,
            remedies: vec![
                Remedy::new(
                    &format!(
                        "Finish the {} — only once every file is resolved",
                        state.label()
                    ),
                    "git",
                    &finish,
                )
                .once_resolved(),
                // Terminal on purpose: aborting throws the work away, so the
                // run should not quietly carry on as if nothing happened.
                Remedy::terminal(
                    &format!(
                        "Abandon the {} and go back to where you were",
                        state.label()
                    ),
                    "git",
                    &abort,
                ),
            ],
        });
    }

    let mut log = String::new();
    let mut failures: Vec<String> = vec![];

    let url = git::remote_url(repo).await;
    let forge = url.as_deref().map(forge::detect).unwrap_or(Forge::None);
    log.push_str(&format!(
        "remote  {}\nforge   {}\n",
        url.as_deref().unwrap_or("(none)"),
        forge.label()
    ));

    // Read fresh from the workspace's Base setting rather than threaded
    // through a node's own config: one setting per repository, not one that
    // has to be repeated on every flow's Preflight node to actually apply
    // everywhere.
    let (base, how) = crate::services::probe::stored_base_branch(repo).await;
    let branch = git::current_branch(repo).await?;
    log.push_str(&format!("base    {base}  ({how})\nbranch  {branch}\n"));
    if git::is_protected(&branch) {
        log.push_str(&format!(
            "        {branch} is protected — the commit node will branch off it\n"
        ));
    }

    let mut remedies: Vec<Remedy> = vec![];
    // Step-by-step instructions for failures no button can fix.
    let mut help: Vec<String> = vec![];

    // An explicit override is otherwise trusted at face value with no check
    // that the branch actually exists on the remote — confirmed 2026-08-27:
    // an override copied from another project's naming convention
    // ("develop") sailed through preflight, then failed only at the PR step
    // with a bare `gh pr create` error instead of a clear, early message.
    if how == crate::services::probe::OVERRIDDEN {
        let git_ref = format!("refs/remotes/origin/{base}");
        if git::branch_exists(repo, &git_ref).await {
            log.push_str(&format!("ok    base branch on origin  {base}\n"));
        } else {
            let (detected, detected_how) = git::default_remote_branch(repo).await;
            let msg = format!(
                "base branch '{base}' does not exist on origin — \
                 this repo's actual default looks like '{detected}' ({detected_how})"
            );
            log.push_str(&format!("FAIL  base branch on origin  {msg}\n"));
            failures.push(msg);
        }
    }

    log.push('\n');

    for check in forge::check_credentials(&forge, repo).await {
        log.push_str(&format!(
            "{}  {:<24} {}\n",
            if check.ok { "ok  " } else { "FAIL" },
            check.name,
            check.detail
        ));
        if !check.ok {
            failures.push(format!("{}: {}", check.name, check.detail));
            if let Some(fix) = check.fix {
                remedies.push(fix);
            }
            if !check.help.is_empty() {
                help.push(check.help);
            }
        }
    }

    match llm::probe(cfg).await {
        Ok(detail) => log.push_str(&format!("ok    {:<24} {detail}\n", cfg.active_model())),
        Err(detail) => {
            log.push_str(&format!("FAIL  {:<24} {detail}\n", cfg.active_model()));
            failures.push(format!("model: {detail}"));
            // A model that is simply not pulled yet is worth a button; an
            // unreachable ollama is not something this app can start for you.
            if detail.contains("not pulled") {
                remedies.push(Remedy::new(
                    &format!("Pull {}", cfg.ollama_model),
                    "ollama",
                    &["pull", &cfg.ollama_model],
                ));
            }
        }
    }

    if !failures.is_empty() {
        let help: String = help.iter().map(|h| format!("{h}\n\n")).collect();
        return Err(StepFailure {
            message: format!(
                "Preflight failed. Nothing in the repository has been touched.\n\n{}\n\n{help}{log}",
                failures.join("\n")
            ),
            remedies,
        });
    }

    // Read here, before the scan's approval: with nothing uncommitted there
    // is no diff for that approval to show, so it is not asked.
    let tree_clean = git::status(repo).await.is_ok_and(|c| c.is_empty());

    Ok(StepOutcome {
        summary: format!("{} · base {base}", forge.label()),
        log,
        artifacts: vec![
            ("remote_url".into(), url.unwrap_or_default()),
            ("forge".into(), forge.as_key()),
            ("base".into(), base),
            (
                "tree_clean".into(),
                if tree_clean { "true" } else { "" }.into(),
            ),
        ],
        nothing_to_do: false,
        items: vec![],
        remedies: vec![],
    })
}
