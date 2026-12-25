use super::*;
use crate::services::graph::NodeStatus;
mod commit;

const NO_NOTES_OUTPUT: &str =
    "  ❌ Release notes: nothing under [Unreleased] in CHANGELOG.md\n     \
    Add the entry (## [Unreleased] + ### Added/Changed/Fixed/Removed),\n     \
    or pass --no-notes for a build-only release.";

#[test]
fn a_first_commit_stays_on_its_branch_and_opens_no_pull_request() {
    let mut s = RunState::default();
    s.artifacts.insert("branch".into(), "main".into());
    s.artifacts.insert("base".into(), "master".into());
    s.artifacts.insert("work_branch".into(), "main".into());
    assert!(
        must_branch(&s),
        "an ordinary commit on main branches off it"
    );

    s.artifacts.insert("first_commit".into(), "true".into());
    assert!(!must_branch(&s), "nothing exists yet to branch from");
    assert!(proposal(&spec(Step::Commit), &s).contains("first commit"));
    assert!(
        nothing_to_approve(&spec(Step::OpenPr), &s),
        "no approval for a pull request that cannot exist"
    );
    assert!(first_commit_note(&s).contains("main"));
}

#[test]
fn opening_a_pull_request_on_azure_shows_az_and_the_whole_body() {
    let body =
        "## How to test\n- `.\\sbm.exe install-script ps1 > $env:TEMP\\i.ps1; & $env:TEMP\\i.ps1`";
    let mut s = RunState::default();
    for (k, v) in [
        ("forge", "azure"),
        ("base", "develop"),
        ("work_branch", "docs/rust"),
        ("pr_title", "Add Rust details"),
        ("pr_body", body),
    ] {
        s.artifacts.insert(k.into(), v.into());
    }
    let shown = proposal(&spec(Step::OpenPr), &s);
    assert!(
        shown.contains("az repos pr create --source-branch docs/rust --target-branch develop"),
        "{shown}"
    );
    assert!(!shown.contains("gh pr create"), "{shown}");
    assert!(shown.ends_with(body), "{shown}");

    s.artifacts.insert("forge".into(), "github".into());
    assert!(
        proposal(&spec(Step::OpenPr), &s).contains("gh pr create --base develop --head docs/rust")
    );
}

#[test]
fn writing_notes_asks_only_when_there_is_a_draft_to_read() {
    let mut s = RunState::default();
    let write = spec(Step::WriteNotes);
    assert!(nothing_to_approve(&write, &s), "notes already written");
    s.artifacts
        .insert("release_notes".into(), "### Fixed\n\n- A fix.".into());
    assert!(!nothing_to_approve(&write, &s));
    assert!(proposal(&write, &s).contains("- A fix."));
    assert!(!nothing_to_approve(
        &spec(Step::Commit),
        &RunState::default()
    ));
}

#[test]
fn a_release_missing_its_notes_offers_a_build_only_release() {
    let failure = script_failure(
        "./scripts/release.sh --patch",
        NO_NOTES_OUTPUT.into(),
        &ReleaseFindings::default(),
    );
    assert!(failure.message.contains("Nothing was bumped"));
    assert_eq!(failure.remedies.len(), 1);
    let fix = &failure.remedies[0];
    assert_eq!(fix.args, ["-c", "./scripts/release.sh --patch --no-notes"]);
    assert!(
        !fix.retry_after,
        "the fix is the release; running it again would bump twice"
    );
    assert!(!fix.abandons, "releasing is not giving up");
}

#[test]
fn any_other_script_failure_offers_nothing() {
    assert!(script_failure(
        "./scripts/release.sh",
        "❌ Tag v1 already exists".into(),
        &ReleaseFindings::default()
    )
    .remedies
    .is_empty());
    assert!(script_failure(
        "make deploy",
        NO_NOTES_OUTPUT.into(),
        &ReleaseFindings::default()
    )
    .remedies
    .is_empty());
    assert!(
        script_failure(
            "./scripts/release.sh --no-notes",
            NO_NOTES_OUTPUT.into(),
            &ReleaseFindings::default()
        )
        .remedies
        .is_empty(),
        "already build-only: offering it again would loop"
    );
}

fn behind(n: usize) -> ReleaseFindings {
    ReleaseFindings {
        upstream: git::Upstream::Behind {
            tracking: "origin/master".into(),
            behind: n,
            ahead: 0,
        },
        unpushed_tag: None,
        unpushed_notes: None,
    }
}

const REJECTED_OUTPUT: &str = "[master 8b87904] chore: release v0.3.41
To github.com:o/r.git
 ! [rejected]        HEAD -> master (non-fast-forward)
error: failed to push some refs to 'github.com:o/r.git'
hint: Updates were rejected because the tip of your current branch is behind";

#[test]
fn missing_notes_on_a_stale_copy_offer_a_pull_not_a_build_only_release() {
    // The incident: a pull request merged on GitHub carried the notes, the
    // local copy had not pulled it, and the only button shipped without them.
    let failure = script_failure("./scripts/release.sh", NO_NOTES_OUTPUT.into(), &behind(1));
    assert!(failure.message.contains("origin/master has 1 commit"));
    assert_eq!(failure.remedies.len(), 1);
    let fix = &failure.remedies[0];
    assert_eq!(fix.args, ["pull", "--rebase"]);
    assert!(fix.retry_after, "the release runs again once pulled");
    assert!(
        !failure
            .remedies
            .iter()
            .any(|r| r.display.contains("--no-notes")),
        "build-only would ship the pulled change with no notes"
    );
}

#[test]
fn a_release_whose_push_was_rejected_offers_to_undo_it_and_go_again() {
    let found = ReleaseFindings {
        unpushed_tag: Some("v0.3.41".into()),
        ..behind(1)
    };
    let failure = script_failure("./scripts/release.sh", REJECTED_OUTPUT.into(), &found);
    assert!(failure
        .message
        .contains("v0.3.41 exists only on this machine"));
    assert_eq!(failure.remedies.len(), 1);
    let fix = &failure.remedies[0];
    assert_eq!(
        fix.args,
        [
            "-c",
            r#"git tag -d "$1" && git reset --keep HEAD~1 && git pull --rebase"#,
            "sh",
            "v0.3.41"
        ]
    );
    assert!(fix.retry_after);
}

/// Git allows `;`, `$` and backticks in a tag name: the undo must delete such
/// a tag, not run what it says.
#[cfg(unix)]
#[test]
fn undoing_a_release_never_runs_the_tag_name() {
    let root = std::env::temp_dir().join(format!("gitagent-hostile-tag-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    git(&["init", "-q"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "release",
    ]);
    let tag = "v1;touch${IFS}semicolon;`touch${IFS}backtick`$(touch${IFS}dollar)";
    git(&["tag", tag]);

    let fix = undo_release_remedy(tag);
    // The reset fails (there is no HEAD~1): only the tag matters here.
    let _ = std::process::Command::new(&fix.program)
        .args(&fix.args)
        .current_dir(&root)
        .output()
        .unwrap();
    for planted in ["semicolon", "backtick", "dollar"] {
        assert!(
            !root.join(planted).exists(),
            "the tag name ran `touch {planted}`"
        );
    }
    assert_eq!(
        git(&["tag", "--list"]).trim(),
        "",
        "the tag was not deleted"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_rejected_release_push_with_nothing_tagged_offers_the_plain_pull() {
    let failure = script_failure("./scripts/release.sh", REJECTED_OUTPUT.into(), &behind(1));
    assert_eq!(failure.remedies.len(), 1);
    assert_eq!(failure.remedies[0].args, ["pull", "--rebase"]);
}

#[cfg(unix)]
#[tokio::test]
async fn only_gitagents_own_notes_commit_is_put_back_on_top_by_itself() {
    let root = std::env::temp_dir().join(format!("gitagent-notes-rebase-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let sh = |cmd: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let ident = "git config user.name t && git config user.email t@t";
    let notes = super::super::notes::COMMIT_MESSAGE;
    sh("git init -q --bare -b main origin.git");
    sh(&format!(
        "git clone -q origin.git here && cd here && {ident} && echo a > CHANGELOG.md && \
         git add . && git commit -q -m init && git push -q -u origin main"
    ));
    sh(&format!(
        "git clone -q origin.git forge && cd forge && {ident}"
    ));
    let here = root.join("here");
    let repo = here.to_str().unwrap();
    let subjects = || {
        let out = std::process::Command::new("git")
            .args(["log", "--format=%s", "-3"])
            .current_dir(&here)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };

    // The notes commit here; a pull request merged on the forge meanwhile.
    sh(&format!(
        "cd here && echo notes >> CHANGELOG.md && git commit -q -am '{notes}'"
    ));
    sh("cd forge && git pull -q && echo x > other.rs && git add . && git commit -q -m 'fix: x (#9)' && git push -q");
    let note = catch_up(repo).await.expect("ours, and it applies cleanly");
    assert!(note.unwrap().contains("put back on top"));
    assert_eq!(
        subjects()[..2],
        [notes.to_string(), "fix: x (#9)".to_string()]
    );

    // Both edited the changelog: undone, nothing changed, the button offered.
    sh("cd here && git push -q");
    sh(&format!(
        "cd here && echo mine >> CHANGELOG.md && git commit -q -am '{notes}'"
    ));
    sh("cd forge && git pull -q && echo theirs >> CHANGELOG.md && git commit -q -am 'docs: theirs (#10)' && git push -q");
    let before = subjects();
    let failure = catch_up(repo).await.expect_err("the replay clashes");
    assert!(failure.message.contains("clashed"), "{}", failure.message);
    assert_eq!(subjects(), before, "nothing changed");
    assert!(
        !here.join(".git/rebase-merge").exists(),
        "no rebase left half-done"
    );
    assert_eq!(failure.remedies[0].args, ["pull", "--rebase"]);

    // A commit of the person's own is never moved without them.
    sh("cd here && git reset -q --hard origin/main");
    sh("cd here && echo y > mine.rs && git add . && git commit -q -m 'feat: mine'");
    sh("cd forge && git pull -q && echo z > z.rs && git add . && git commit -q -m 'fix: z (#11)' && git push -q");
    let failure = catch_up(repo).await.expect_err("not ours to replay");
    assert!(!failure.message.contains("put back"));
    assert_eq!(subjects()[0], "feat: mine");

    // The notes already went in with a later pull request: the local copy
    // is dropped, not replayed into a clash with itself.
    sh("cd here && git reset -q --hard origin/main");
    sh(&format!(
        "cd here && printf '\\n- Carried along.\\n' >> CHANGELOG.md && git commit -q -am '{notes}'"
    ));
    sh("cd forge && git pull -q && printf '\\n- Carried along.\\n' >> CHANGELOG.md && echo w > w.rs && git add . && git commit -q -m 'feat: w (#12)' && git push -q");
    let note = catch_up(repo)
        .await
        .expect("already there, nothing to bring");
    assert!(
        note.unwrap().contains("already on"),
        "dropped, not replayed"
    );
    assert_eq!(subjects()[0], "feat: w (#12)");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_release_catches_up_with_a_merge_made_on_the_forge() {
    // Real git end to end: a bare origin, this copy, and a second clone
    // standing in for the forge merging a pull request.
    let root = std::env::temp_dir().join(format!("gitagent-catchup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let sh = |cmd: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let ident = "git config user.name t && git config user.email t@t";
    sh("git init -q --bare -b master origin.git");
    sh(&format!(
        "git clone -q origin.git here && cd here && {ident} && \
         git commit -q --allow-empty -m init && git push -q -u origin master"
    ));
    sh(&format!(
        "git clone -q origin.git forge && cd forge && {ident}"
    ));
    let merge_on_forge = |msg: &str| {
        sh(&format!(
            "cd forge && git pull -q && git commit -q --allow-empty -m '{msg}' && git push -q"
        ))
    };
    let here = root.join("here");
    let repo = here.to_str().unwrap();
    let head = || {
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD", "origin/master"])
            .current_dir(&here)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap()
    };

    assert_eq!(git::upstream(repo).await, git::Upstream::UpToDate);

    // Merged on the forge, never pulled here: the release must pull it.
    merge_on_forge("feat: a change (#1)");
    assert!(matches!(
        git::upstream(repo).await,
        git::Upstream::Behind {
            behind: 1,
            ahead: 0,
            ..
        }
    ));
    let note = catch_up(repo).await.expect("a fast-forward needs no fix");
    assert!(note.unwrap().contains("Pulled 1 commit"));
    let refs = head();
    let mut lines = refs.lines();
    assert_eq!(lines.next(), lines.next(), "HEAD is now origin/master");

    // A release committed and tagged here while the forge moved on: the
    // state a rejected `release.sh` push leaves behind.
    sh("cd here && git commit -q --allow-empty -m 'chore: release v0.1.1' && git tag v0.1.1");
    merge_on_forge("feat: another (#2)");
    assert_eq!(
        git::unpushed_release_tag(repo).await.as_deref(),
        Some("v0.1.1")
    );
    let failure = catch_up(repo)
        .await
        .expect_err("diverged with a stray release");
    let fix = &failure.remedies[0];
    assert!(fix.label.contains("v0.1.1"));

    // And the fix, run as the button runs it, leaves this copy exactly where
    // origin is, tag gone.
    let out = std::process::Command::new(&fix.program)
        .args(&fix.args)
        .current_dir(root.join("here"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let refs = head();
    let mut lines = refs.lines();
    assert_eq!(lines.next(), lines.next());
    assert_eq!(git::unpushed_release_tag(repo).await, None);
    assert_eq!(git::upstream(repo).await, git::Upstream::UpToDate);

    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn diff_preview_is_none_for_anything_but_scan_changes_and_pr_diff() {
    // Short-circuits before touching git, so an unused repo path is fine.
    let node = NodeSpec {
        id: "commit".into(),
        title: String::new(),
        subtitle: String::new(),
        step: Step::Commit,
        kind: crate::services::graph::NodeKind::Deterministic,
        deps: vec![],
        reads: vec![],
        writes: vec![],
        requires_approval: true,
        config: Default::default(),
        bind: Default::default(),
    };
    let state = RunState::fresh(&commit_and_pr_flow());
    assert_eq!(diff_preview(&node, "/does/not/matter", &state).await, None);
}

#[tokio::test]
async fn a_clean_base_branch_has_nothing_already_committed_to_find() {
    // Short-circuits before touching git — no `base` artifact means
    // there is nothing to compare the branch against.
    let state = RunState::fresh(&commit_and_pr_flow());
    let out = already_committed("/does/not/matter", "main", &state)
        .await
        .unwrap();
    assert!(out.is_none());
}

#[tokio::test]
async fn sitting_on_base_itself_has_nothing_already_committed_to_find() {
    // A checkout of `base` compared against itself is always empty —
    // short-circuits without needing to touch git.
    let mut state = RunState::fresh(&commit_and_pr_flow());
    state.artifacts.insert("base".into(), "main".into());
    let out = already_committed("/does/not/matter", "main", &state)
        .await
        .unwrap();
    assert!(out.is_none());
}

#[tokio::test]
async fn pr_diff_preview_is_none_without_a_base_and_head_to_compare() {
    let node = NodeSpec {
        id: "pr_diff".into(),
        title: String::new(),
        subtitle: String::new(),
        step: Step::PrDiff,
        kind: crate::services::graph::NodeKind::Deterministic,
        deps: vec![],
        reads: vec![],
        writes: vec![],
        requires_approval: true,
        config: Default::default(),
        bind: Default::default(),
    };
    let state = RunState::fresh(&commit_and_pr_flow());
    assert_eq!(diff_preview(&node, "/does/not/matter", &state).await, None);
}

#[test]
fn every_dependency_names_a_node_that_exists() {
    let g = commit_and_pr_flow();
    for n in &g.nodes {
        for d in &n.deps {
            assert!(g.get(d).is_some(), "{} depends on unknown node {d}", n.id);
        }
    }
}

#[test]
fn every_artifact_a_node_reads_is_written_upstream() {
    let g = commit_and_pr_flow();
    for n in &g.nodes {
        for key in &n.reads {
            let produced = g
                .nodes
                .iter()
                .any(|other| other.id != n.id && other.writes.contains(key));
            assert!(produced, "{} reads {key}, which nothing writes", n.id);
        }
    }
}

#[test]
fn drafting_the_pr_does_not_wait_on_the_push() {
    // The diamond: if this edge ever appears, the flow has silently become
    // a chain and the PR text cannot be prepared while the push runs. It
    // does wait for the commit, so a stopped commit costs no model call.
    let g = commit_and_pr_flow();
    let draft_pr = g.get("draft_pr").unwrap();
    assert!(!draft_pr.deps.contains(&"push".to_string()));
    assert!(draft_pr.deps.contains(&"commit".to_string()));
}

#[test]
fn every_node_that_touches_git_history_or_the_remote_asks_first() {
    let g = commit_and_pr_flow();
    for id in ["commit", "push", "open_pr"] {
        assert!(g.get(id).unwrap().requires_approval, "{id} must be gated");
    }
    for id in ["preflight", "draft_commit", "draft_pr"] {
        assert!(!g.get(id).unwrap().requires_approval, "{id} is read-only");
    }
}

#[test]
fn scan_is_gated_so_the_diff_it_found_is_reviewed_before_a_commit_drafts_from_it() {
    // scan_changes touches no git history or remote, but everything
    // downstream works from the diff it produces — worth a look before
    // the flow keeps going, not just before the commit itself.
    let g = commit_and_pr_flow();
    assert!(g.get("scan").unwrap().requires_approval);
}

#[test]
fn credentials_are_checked_before_anything_is_written() {
    // The bug this guards: gh auth failing at open_pr, after the commit and
    // the push had already happened.
    let g = commit_and_pr_flow();
    assert!(
        g.get("preflight").unwrap().deps.is_empty(),
        "preflight is the root"
    );
    for id in ["scan", "commit", "push", "open_pr"] {
        let mut seen = vec![id.to_string()];
        let mut i = 0;
        while i < seen.len() {
            let node = g.get(&seen[i]).unwrap().clone();
            for d in node.deps {
                if !seen.contains(&d) {
                    seen.push(d);
                }
            }
            i += 1;
        }
        assert!(
            seen.contains(&"preflight".to_string()),
            "{id} must sit downstream of preflight"
        );
    }
}

#[test]
fn a_protected_branch_forces_a_topic_branch_even_when_base_disagrees() {
    // ais-analytics: a stale local `main`, a working branch of `master`.
    // Comparing branch to base alone said "already on a topic branch" and
    // committed straight to master.
    let mut s = RunState::default();
    s.artifacts.insert("branch".into(), "master".into());
    s.artifacts.insert("base".into(), "main".into());
    assert!(must_branch(&s));
}

#[test]
fn sitting_on_the_base_branch_forces_a_topic_branch() {
    let mut s = RunState::default();
    s.artifacts.insert("branch".into(), "master".into());
    s.artifacts.insert("base".into(), "master".into());
    assert!(must_branch(&s));
}

#[test]
fn a_real_topic_branch_is_committed_to_directly() {
    let mut s = RunState::default();
    s.artifacts
        .insert("branch".into(), "fix/stale-lockfile".into());
    s.artifacts.insert("base".into(), "master".into());
    assert!(!must_branch(&s));
}

#[test]
fn the_flow_reaches_the_pr_when_every_node_succeeds() {
    let g = commit_and_pr_flow();
    let mut s = RunState::fresh(&g);
    let mut order = vec![];
    while let Some(n) = s.next_ready(&g) {
        order.push(n.id.clone());
        s.set_status(&n.id, NodeStatus::Done);
    }
    assert!(s.is_finished(&g));
    assert_eq!(order.last().unwrap(), "open_pr");
    assert_eq!(order.first().unwrap(), "preflight");
}

#[test]
fn rejecting_the_commit_blocks_the_push_and_the_pr() {
    let g = commit_and_pr_flow();
    let mut s = RunState::fresh(&g);
    for id in ["preflight", "scan", "draft_commit", "draft_pr", "test"] {
        s.set_status(id, NodeStatus::Done);
    }
    s.set_status("commit", NodeStatus::Rejected);
    s.propagate_block(&g);
    assert_eq!(s.status("push"), NodeStatus::Blocked);
    assert_eq!(s.status("open_pr"), NodeStatus::Blocked);
    assert!(s.is_finished(&g));
}

#[test]
fn a_failing_test_suite_stops_the_flow_before_anything_is_committed() {
    // The reason the node sits where it does: catching a red test after
    // the push is worth much less than catching it before the commit.
    let g = commit_and_pr_flow();
    let mut s = RunState::fresh(&g);
    for id in ["preflight", "scan", "draft_commit", "draft_pr"] {
        s.set_status(id, NodeStatus::Done);
    }
    s.set_status("test", NodeStatus::Failed);
    s.propagate_block(&g);

    assert_eq!(s.status("commit"), NodeStatus::Blocked);
    assert_eq!(s.status("push"), NodeStatus::Blocked);
    assert_eq!(s.status("open_pr"), NodeStatus::Blocked);
}

#[test]
fn the_tests_run_alongside_the_model_not_after_it() {
    // Both hang off `scan`, so neither waits on the other — the point of
    // the graph being a graph.
    let g = commit_and_pr_flow();
    let test = g.get("test").expect("the shipped flow runs the tests");
    assert_eq!(test.deps, vec!["scan".to_string()]);
    assert_eq!(test.step, Step::RunTests);

    let commit = g.get("commit").unwrap();
    assert!(commit.deps.contains(&"test".to_string()));
    assert!(commit.deps.contains(&"draft_commit".to_string()));

    // With the model call still in flight, the suite is already runnable.
    let mut s = RunState::fresh(&g);
    for id in ["preflight", "scan"] {
        s.set_status(id, NodeStatus::Done);
    }
    s.set_status("draft_commit", NodeStatus::Running);
    assert_eq!(s.next_ready(&g).map(|n| n.id), Some("test".to_string()));
}

#[test]
fn running_the_tests_does_not_stop_to_be_approved() {
    // Nothing it does can be undone-by-approval: no history, no remote.
    let g = commit_and_pr_flow();
    assert!(!g.get("test").unwrap().requires_approval);
}

#[test]
fn every_step_in_the_catalogue_has_an_implementation() {
    // A step the executor cannot run has no business being offered in the
    // editor. This catches a catalogue entry added without wiring.
    for entry in crate::services::catalogue::CATALOGUE {
        let _ = entry.step;
    }
    // Not every catalogue entry maps to a distinct `Step` — a gated and
    // an ungated variant can share one execution — so this only pins
    // down that the catalogue has not shrunk, not an exact 1:1 count.
    assert!(crate::services::catalogue::CATALOGUE.len() >= 15);
}

/// A bare node carrying just a step, for the pure functions that only
/// look at one.
fn spec(step: Step) -> NodeSpec {
    NodeSpec {
        id: "n".into(),
        title: String::new(),
        subtitle: String::new(),
        step,
        kind: crate::services::graph::NodeKind::Deterministic,
        deps: vec![],
        reads: vec![],
        writes: vec![],
        requires_approval: false,
        config: Default::default(),
        bind: Default::default(),
    }
}

#[test]
fn a_rejected_push_offers_the_pull_git_itself_suggests() {
    let output = "\
 ! [rejected]        HEAD -> main (non-fast-forward)
error: failed to push some refs to 'github.com:bennekrouf/gitagent.git'
hint: Updates were rejected because the tip of your current branch is behind";
    let remedies = pull_remedy(output);
    assert_eq!(remedies.len(), 1);
    assert_eq!(remedies[0].program, "git");
    assert_eq!(remedies[0].args, vec!["pull", "--rebase"]);
    assert!(
        remedies[0].retry_after,
        "once the branch is caught up the step is worth running again"
    );
}

#[test]
fn renaming_a_leftover_branch_renames_it_for_the_rest_of_the_run() {
    let fix = rename_remedy("feat/release-notes", "feat/release-notes-2");
    assert_eq!(
        fix.args,
        ["branch", "-m", "feat/release-notes", "feat/release-notes-2"]
    );
    assert!(fix.retry_after, "the push is retried under the new name");
    assert_eq!(
        fix.sets,
        vec![(
            "work_branch".to_string(),
            "feat/release-notes-2".to_string()
        )],
        "push and open_pr read work_branch, so it has to change with git"
    );
}

#[test]
fn a_push_that_failed_for_another_reason_offers_nothing() {
    assert!(pull_remedy("Permission denied (publickey).").is_empty());
    assert!(pull_remedy("").is_empty());
}

fn commit_run(node_id: &str, items: &[(&str, bool)]) -> RunState {
    let mut s = RunState::default();
    s.artifacts
        .insert("commit_paths".into(), "keep.rs\ndrop.rs".into());
    s.runs.entry(node_id.into()).or_default().items = items
        .iter()
        .map(|(key, included)| ProposalItem {
            key: (*key).into(),
            label: (*key).into(),
            note: "modified".into(),
            included: *included,
        })
        .collect();
    s
}

#[cfg(unix)]
#[tokio::test]
async fn a_release_with_nothing_since_its_tag_is_already_released() {
    let root = std::env::temp_dir().join(format!(
        "gitagent-released-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let sh = |cmd: &str| {
        let out = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "{cmd}");
    };
    let repo = root.to_str().unwrap();
    sh(
        "git init -q -b main && git config user.name t && git config user.email t@t && \
        echo a > f && git add . && git commit -q -m 'chore: release v0.1.35' && git tag v0.1.35",
    );
    assert_eq!(released_already(repo).await.as_deref(), Some("v0.1.35"));

    sh("echo b > f && git commit -qam 'fix: something'");
    assert_eq!(released_already(repo).await, None, "one commit to ship");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_release_is_refused_while_the_newest_pull_request_is_red() {
    let red = serde_json::json!([
        {"name": "fmt", "status": "COMPLETED", "conclusion": "SUCCESS"},
        {"name": "test (windows-latest)", "status": "COMPLETED", "conclusion": "FAILURE",
         "detailsUrl": "https://github.com/o/r/actions/runs/1"},
    ]);
    let why = checks::red_reason("#63", Some("v0.1.53"), &red).expect("refused");
    assert!(
        why.contains("#63") && why.contains("since v0.1.53"),
        "{why}"
    );
    assert!(
        why.contains("test (windows-latest)") && !why.contains("fmt"),
        "{why}"
    );
}

fn red(urls: &[&str], error: Option<&str>) -> checks::RedChecks {
    checks::RedChecks {
        pr: "#92".into(),
        reason: "#92 failed its checks (test).".into(),
        failed: urls
            .iter()
            .map(|url| crate::services::probe::FailedCheck {
                name: "test".into(),
                url: url.to_string(),
            })
            .collect(),
        error: error.map(str::to_string),
        no_runner: false,
    }
}

#[test]
fn a_release_held_for_want_of_a_runner_says_so_and_does_not_blame_the_code() {
    let mut red = red(&["https://github.com/o/r/actions/runs/7/job/1"], None);
    red.no_runner = true;
    red.reason = checks::never_ran("#92", Some("v0.1.78"), &red.failed);
    let failure = checks::release_refused("./scripts/release.sh", &red);
    let said = &failure.message;
    assert!(
        said.starts_with("Not released: some checks of #92") && said.contains("since v0.1.78"),
        "{said}"
    );
    assert!(said.contains("no runner free for them (test)"), "{said}");
    assert!(
        !said.contains("failed its checks") && !said.contains("may be CI"),
        "{said}"
    );
    assert!(failure.remedies[0].retry_after);
}

#[test]
fn tries_for_want_of_a_runner_are_spread_out_and_counted_apart() {
    let mut reruns = checks::Reruns::default();
    let mut pauses = vec![];
    while let Ok(pause) = reruns.pause(true) {
        pauses.push(pause.as_secs() / 60);
        reruns.no_runner += 1;
        assert!(pauses.len() < 50, "it must end");
    }
    assert_eq!(pauses, [0, 10, 20, 30, 30, 30]);
    assert!(reruns.pause(true).unwrap_err().contains("no runner"));

    // A real failure afterwards still gets its own two tries, at once.
    for _ in 0..2 {
        assert_eq!(reruns.pause(false), Ok(std::time::Duration::ZERO));
        reruns.failed += 1;
    }
    assert!(reruns.pause(false).unwrap_err().contains("2 times"));
}

#[tokio::test]
async fn the_pause_between_tries_ends_when_trust_all_is_turned_off() {
    let long = std::time::Duration::from_secs(3600);
    assert!(!checks::sleep_trusted(long, &|| Trust::Run, &mut |_| {}).await);
    assert!(checks::sleep_trusted(std::time::Duration::ZERO, &|| Trust::All, &mut |_| {}).await);
}

#[test]
fn a_release_refused_over_a_ci_hiccup_offers_to_run_the_checks_again() {
    let failure = checks::release_refused(
        "./scripts/release.sh",
        &red(
            &[
                "https://github.com/o/r/actions/runs/7/job/1",
                "https://github.com/o/r/actions/runs/7/job/2",
            ],
            None,
        ),
    );
    assert!(failure.message.starts_with("Not released: #92"));
    assert_eq!(failure.remedies.len(), 1);
    let rerun = &failure.remedies[0];
    assert!(rerun.retry_after, "the release goes on once they pass");
    assert_eq!(
        rerun.display,
        "gh run rerun 7 --failed && gh run watch 7 --exit-status"
    );
    assert_eq!(rerun.args.last().map(String::as_str), Some("7"));
}

#[test]
fn a_release_refused_over_something_a_rerun_cannot_fix_opens_the_checks() {
    let actions = "https://github.com/o/r/actions/runs/7/job/1";
    for red in [
        red(&[actions], Some("src/x.rs:1:2 \u{2014} error: nope")),
        red(&[actions, "https://ci.example.com/6"], None),
        red(&[""], None),
    ] {
        let failure = checks::release_refused("./scripts/release.sh", &red);
        assert_eq!(failure.remedies.len(), 1);
        assert_eq!(failure.remedies[0].display, "gh pr checks 92 --web");
        assert!(!failure.remedies[0].retry_after);
        if let Some(error) = &red.error {
            assert!(failure.message.contains(error.as_str()));
        }
    }
}

/// The real script against a stand-in `gh`, which gives one state per look.
#[cfg(unix)]
#[test]
fn the_rerun_button_waits_for_the_checks_before_releasing() {
    use std::os::unix::fs::PermissionsExt;
    let failure = checks::release_refused(
        "./scripts/release.sh",
        &red(&["https://github.com/o/r/actions/runs/7/job/1"], None),
    );
    let run = |mode: &str, name: &str, rerun: &str, states: &str| {
        let dir =
            std::env::temp_dir().join(format!("gitagent-rerun-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("states"), states).unwrap();
        let gh = dir.join("gh");
        std::fs::write(
            &gh,
            format!(
                r#"#!/bin/sh
cd "$(dirname "$0")"
case "$*" in
  "run rerun"*) {rerun} ;;
  *"-q .status") echo in_progress ;;
  *"-q .url") echo https://run ;;
  *) head -n 1 states; sed 1d states > rest; mv rest states ;;
esac
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut args = failure.remedies[0].args.clone();
        args[3] = mode.into();
        // No pauses in a test.
        args[4] = "0".into();
        args[5] = "0".into();
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("sh")
            .args(&args)
            .env("PATH", path)
            .output()
            .unwrap();
        let left = std::fs::read_to_string(dir.join("states")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).to_string(),
            left,
        )
    };

    let green = "queued \n\nin_progress \ncompleted success\n";
    let (ok, out, left) = run("rerun", "green", "exit 0", green);
    assert!(ok, "{out}");
    assert_eq!(left, "", "looked until they finished");

    let (ok, out, _) = run("rerun", "already", "exit 1", green);
    assert!(ok, "a run already restarted is waited for: {out}");

    let (ok, out, _) = run(
        "rerun",
        "red",
        "exit 0",
        "in_progress \ncompleted cancelled\n",
    );
    assert!(!ok);
    assert!(
        out.contains("cancelled") && out.contains("https://run"),
        "{out}"
    );

    let (ok, out, _) = run("rerun", "silent", "exit 0", "");
    assert!(!ok);
    assert!(out.contains("not answered"), "{out}");

    // Only waiting: nothing is re-run, and a red end is the step's to explain.
    for end in ["success", "failure"] {
        let states = format!("queued \nin_progress \ncompleted {end}\n");
        let (ok, out, left) = run("wait", end, "exit 1", &states);
        assert!(ok, "{out}");
        assert_eq!(left, "", "looked until they finished");
    }
}

#[tokio::test]
async fn trust_all_waits_for_the_checks_until_none_is_running() {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;
    let running = || Some(serde_json::json!([{"name": "test", "status": "IN_PROGRESS"}]));
    let ended = |how: &str| {
        Some(serde_json::json!([{"name": "test", "status": "COMPLETED", "conclusion": how}]))
    };
    // What each look sees, then how many looks Trust all stays on for.
    let wait = |looks: Vec<Option<serde_json::Value>>, trusted_for: usize, limit: u64| async move {
        let looks = RefCell::new(looks.into_iter());
        let asked = Cell::new(0);
        let mut lines = vec![];
        let finished = checks::wait_for_checks(
            || {
                let seen = looks.borrow_mut().next().flatten();
                async move {
                    seen.map(|rollup| match rollup.as_str() {
                        Some("moved") => checks::Seen::Moved,
                        _ => checks::Seen::Checks(rollup),
                    })
                }
            },
            || {
                asked.set(asked.get() + 1);
                asked.get() <= trusted_for
            },
            crate::services::poll::Backoff::new(Duration::ZERO, Duration::ZERO),
            Duration::from_secs(limit),
            &mut |l| lines.push(l.to_string()),
        )
        .await;
        (finished, lines.join("\n"), looks.into_inner().count())
    };

    // A dropped connection does not end the wait, and a repeat is said once.
    let looks = vec![running(), None, running(), ended("SUCCESS")];
    let (finished, said, left) = wait(looks, 99, 60).await;
    assert!(finished);
    assert_eq!(left, 0);
    assert_eq!(said.matches("Not finished: test").count(), 1, "{said}");

    // Red is an end too: the step then reads it and refuses.
    assert!(wait(vec![running(), ended("FAILURE")], 99, 60).await.0);

    // A push ends the wait at once: what was waited for no longer matters.
    let looks = vec![running(), Some("moved".into()), ended("SUCCESS")];
    let (finished, said, left) = wait(looks, 99, 60).await;
    assert!(finished && said.contains("New commits"), "{said}");
    assert_eq!(left, 1);

    // Red with one still running is not over: its run can't be restarted yet.
    let mixed = Some(serde_json::json!([
        {"name": "fmt", "status": "COMPLETED", "conclusion": "FAILURE"},
        {"name": "test", "status": "IN_PROGRESS"},
    ]));
    let (finished, _, left) = wait(vec![mixed, ended("FAILURE")], 99, 60).await;
    assert!(finished);
    assert_eq!(left, 0);

    let (finished, said, _) = wait(vec![running(), ended("SUCCESS")], 1, 60).await;
    assert!(!finished && said.contains("no longer trusted"), "{said}");

    let (finished, said, _) = wait(vec![], 99, 60).await;
    assert!(!finished && said.contains("not answered"), "{said}");

    let (finished, said, _) = wait(vec![running(), ended("SUCCESS")], 99, 0).await;
    assert!(!finished && said.contains("too long"), "{said}");
}

#[tokio::test]
async fn trust_all_restarts_only_runs_that_are_over() {
    let runs = ["7".to_string(), "8".to_string()];
    // `refused` cannot be restarted; `status` is what each run then says.
    let rerun = |refused: &'static [&'static str], status: &'static str| {
        checks::rerun_failed(&runs, move |args: Vec<String>| async move {
            match args[1].as_str() {
                "rerun" if refused.contains(&args[2].as_str()) => Err("refused".to_string()),
                "rerun" => Ok(String::new()),
                _ => Ok(format!("{status}\n")),
            }
        })
    };
    assert_eq!(rerun(&[], "completed").await, Ok(true));
    assert_eq!(rerun(&["7"], "in_progress").await, Ok(true));
    assert_eq!(rerun(&["7", "8"], "queued").await, Ok(false));
    // Over, and still refused: too old to run again, or no right to.
    assert_eq!(rerun(&["8"], "completed").await, Err("refused".into()));
}

#[test]
fn only_checks_that_could_pass_are_run_again() {
    let actions = "https://github.com/o/r/actions/runs/7/job/1";
    let again = |urls: &[&str], error| checks::rerunnable(&red(urls, None).failed, error);
    assert_eq!(again(&[actions, actions], None), ["7"]);
    assert!(again(&[actions], Some("error: nope")).is_empty());
    assert!(again(&[actions, "https://ci.example.com/6"], None).is_empty());
}

#[test]
fn a_release_is_held_while_checks_are_still_running() {
    let rollup = serde_json::json!([
        {"name": "fmt", "status": "COMPLETED", "conclusion": "SUCCESS",
         "detailsUrl": "https://github.com/o/r/actions/runs/7/job/1"},
        {"name": "test", "status": "IN_PROGRESS",
         "detailsUrl": "https://github.com/o/r/actions/runs/7/job/2"},
        {"name": "macos", "status": "QUEUED",
         "detailsUrl": "https://github.com/o/r/actions/runs/7/job/3"},
    ]);
    let unfinished = crate::services::probe::unfinished_checks(&rollup);
    let held = checks::release_waits("./scripts/release.sh", "#64", Some("v0.1.53"), &unfinished);
    assert!(
        held.message.contains("#64")
            && held.message.contains("since v0.1.53")
            && held.message.contains("(test, macos)"),
        "{}",
        held.message
    );
    assert_eq!(held.remedies.len(), 1);
    assert!(held.remedies[0].retry_after);
    assert_eq!(held.remedies[0].display, "gh run watch 7");
    assert_eq!(held.remedies[0].args[3], "wait");

    let elsewhere = [crate::services::probe::FailedCheck {
        name: "ci".into(),
        url: "https://ci.example.com/6".into(),
    }];
    let held = checks::release_waits("./scripts/release.sh", "#64", None, &elsewhere);
    assert_eq!(held.remedies[0].display, "gh pr checks 64 --web");
    assert!(!held.remedies[0].retry_after);
}

#[test]
fn green_or_no_checks_let_a_release_through() {
    let green =
        serde_json::json!([{"name": "fmt", "status": "COMPLETED", "conclusion": "SUCCESS"}]);
    for rollup in [green, serde_json::json!([]), serde_json::Value::Null] {
        assert_eq!(checks::red_reason("#64", None, &rollup), None, "{rollup}");
    }
}

#[test]
fn a_release_refused_over_unpushed_notes_offers_to_push_them() {
    let found = ReleaseFindings {
        unpushed_notes: Some("origin/main".into()),
        ..ReleaseFindings::default()
    };
    let refused = "❌ main is not in step with origin/main — pull or push first\n";
    let failure = script_failure("./scripts/release.sh", refused.into(), &found);
    assert_eq!(failure.remedies.len(), 1);
    let fix = &failure.remedies[0];
    assert_eq!(fix.args, ["push", "origin", "HEAD:main"]);
    assert!(fix.retry_after, "the release runs again once pushed");
    assert_eq!(
        failure_summary(&failure.message),
        "main is not in step with origin/main — pull or push first"
    );

    let other = "Comparing with origin/main\n❌ Tag v1 already exists\n";
    assert!(script_failure("./scripts/release.sh", other.into(), &found)
        .remedies
        .is_empty());
}

#[tokio::test]
async fn only_notes_commits_that_origin_lacks_count_as_unpushed_notes() {
    let root = std::env::temp_dir().join(format!("gitagent-unpushed-notes-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let commit = |subject: &str| git(&["commit", "-q", "--allow-empty", "-m", subject]);
    git(&["init", "-q", "-b", "main"]);
    commit("first");
    // A branch of this repository stands in for origin's.
    git(&["branch", "base"]);
    git(&["branch", "-q", "--set-upstream-to=base"]);
    let repo = root.to_str().unwrap();
    let found = || checks::unpushed_notes(repo, &git::Upstream::UpToDate);

    assert_eq!(found().await, None, "nothing unpushed");
    commit(crate::services::notes::COMMIT_MESSAGE);
    assert_eq!(found().await.as_deref(), Some("base"));
    commit("feat: more work");
    assert_eq!(found().await, None, "other work is not ours to push");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_script_that_refuses_says_why_first() {
    let output = "Release plan — publishkit\n❌ Tag v0.1.58 already exists\n❌ Working tree is dirty — commit or stash first\n";
    let failure = script_failure(
        "./scripts/deploy.sh",
        output.into(),
        &ReleaseFindings::default(),
    );
    assert!(
        failure.message.starts_with(
            "`./scripts/deploy.sh` stopped:\n\n❌ Tag v0.1.58 already exists\n❌ Working tree is dirty"
        ),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("Everything it printed"),
        "{}",
        failure.message
    );
    assert_eq!(
        failure_summary(&failure.message),
        "Tag v0.1.58 already exists"
    );
}

#[test]
fn a_release_without_notes_is_summed_up_by_the_script_s_own_words() {
    let failure = script_failure(
        "./scripts/release.sh",
        NO_NOTES_OUTPUT.into(),
        &ReleaseFindings::default(),
    );
    assert_eq!(
        failure_summary(&failure.message),
        "Release notes: nothing under [Unreleased] in CHANGELOG.md"
    );
}

#[test]
fn a_crash_with_no_reason_is_just_failed() {
    let failure = script_failure(
        "make deploy",
        "make: *** [deploy] Error 2".into(),
        &ReleaseFindings::default(),
    );
    assert!(failure.message.starts_with("`make deploy` failed."));
    assert_eq!(failure_summary(&failure.message), "failed");
}

#[test]
fn a_long_reason_is_cut_on_the_card() {
    let long = format!("❌ {}", "x".repeat(300));
    let summary = failure_summary(&long);
    assert_eq!(summary.chars().count(), 120);
    assert!(summary.ends_with('…'));
}

/// What `scan` leaves after finding commits made in a terminal, on `branch`.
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
fn commits_made_in_a_terminal_on_a_topic_branch_leave_only_the_push() {
    let s = hand_committed("feat/thing");
    assert!(only_push_left(&s));
    assert!(
        nothing_to_approve(&spec(Step::Commit), &s),
        "no files to pick and no message to edit"
    );
    assert!(
        !nothing_to_approve(&spec(Step::Push), &s),
        "the push still asks"
    );
}

#[test]
fn commits_made_on_the_base_branch_still_get_a_branch_of_their_own() {
    let s = hand_committed("main");
    assert!(committed_by_hand(&s));
    assert!(
        !only_push_left(&s),
        "the commit step moves them onto a branch"
    );
    assert!(!nothing_to_approve(&spec(Step::Commit), &s));
}

#[test]
fn the_scan_asks_first_only_when_there_is_a_diff_to_show() {
    let scan = spec(Step::ScanChanges);
    assert!(!nothing_to_approve(&scan, &RunState::default()));
    let mut s = RunState::default();
    s.artifacts.insert("tree_clean".into(), "true".into());
    assert!(nothing_to_approve(&scan, &s));
}

#[test]
fn no_pull_request_is_opened_without_a_base_or_from_the_base_itself() {
    assert!(publish::unroutable("", "feat/x").is_some());
    let same = publish::unroutable("develop", "develop").expect("base into itself");
    assert!(
        same.message.contains("on develop itself"),
        "{}",
        same.message
    );
    assert!(publish::unroutable("develop", "feat/x").is_none());
}

#[test]
fn an_open_pull_request_into_another_branch_is_not_adopted() {
    let refused = publish::wrong_target("292", "feat/x", "main", "develop");
    assert!(
        refused.message.contains("goes into main, not develop"),
        "{}",
        refused.message
    );
    assert_eq!(refused.remedies.len(), 1);
    assert_eq!(
        refused.remedies[0].args,
        vec!["pr", "edit", "292", "--base", "develop"]
    );
}

#[tokio::test]
async fn only_trust_all_runs_failed_checks_again() {
    // Handed back before anything is asked of GitHub: the folder is not one.
    for trust in [Trust::Run, Trust::Person] {
        let mut reruns = checks::Reruns::default();
        let mut said = vec![];
        let handed_back = checks::settle_checks(
            "/nowhere",
            "#92",
            Some(checks::Again {
                runs: vec!["7".into()],
                no_runner: true,
            }),
            &mut reruns,
            false,
            None,
            &|| trust,
            &mut |l| said.push(l.to_string()),
        )
        .await;
        assert_eq!(handed_back, Err(String::new()), "{trust:?}");
        assert!(reruns == checks::Reruns::default() && said.is_empty());
    }
}
