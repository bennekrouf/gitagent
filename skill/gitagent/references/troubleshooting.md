# GitAgent troubleshooting

Known failures, grouped by flow. Each entry: what the user sees, why, and what
to do, including the fix GitAgent offers on a button where there is one.
Versions in brackets are where a fix or behaviour arrived; if the user is
older, updating is often the answer.

## Contents

- [Before anything runs](#before-anything-runs)
- [Commit → PR](#commit--pr)
- [Review → Merge](#review--merge)
- [Release](#release)
- [The model](#the-model)
- [Repositories and branches](#repositories-and-branches)

## Before anything runs

**`gh`, `az`, `cargo` or another tool isn't found**, although it works in a
terminal.
Apps started from the Dock, Finder or Start menu don't get the shell's PATH
and environment. GitAgent adopts the login shell's PATH and environment at
startup (0.1.8, 0.1.13); if a tool is still missing, it's installed somewhere
the login shell doesn't set up either. Fix the shell profile, or start
GitAgent from a terminal.

**Azure DevOps: "azure devops auth" fails although "az login" is ok.**
The account `az` is signed in with is not one the organization in the remote
accepts: usually a personal account, or a work account signed in to another
tenant. GitAgent always asks the remote's organization, never the default of
`az devops configure`. Signing in to the right tenant fixes it
(`az login --tenant <tenant ID> --allow-no-subscriptions`); when that tenant
refuses the Azure CLI on this computer (conditional access, an unmanaged
device), use a personal access token with the Code (Read & write) scope:
`az devops login --organization https://dev.azure.com/<org>`. Newer versions
name the organization and the account and give these steps; older ones only
said "not signed in to Azure DevOps — sign in again with `az login`". A token
in `AZURE_DEVOPS_EXT_PAT` wins over both sign-ins: if it has expired, replace
or remove it and restart GitAgent.

**A repository is greyed out with a 🔒 Pro tag.**
Older versions limited the free version to 5 repositories. Current ones have
no limit: update GitAgent.

**A flow is shown as broken and can't start.**
Its definition in `flows.toml` is no longer valid; GitAgent lists what's
wrong. Fix it in **Setup**.

**A button is greyed out.**
Another flow or branch action is running in the same repository (0.1.73).
Hover the button to see which; wait for it, or cancel it.

**An unfinished rebase, merge, cherry-pick or revert is shown on the
repository.**
Something (often a terminal command) left one half-done. GitAgent lists the
conflicted files and offers to finish it once they're resolved, or abandon it
and go back to where it started. Nothing else runs in that repository until
it's dealt with.

## Commit → PR

**The commit approval lists fewer files than expected.**
Only tracked files are committed. New files must be added to git (`git add`)
once before GitAgent will offer them. Unchecking a file at the approval leaves
it out; unchecking all of them commits nothing (0.1.40).

**"Run tests" fails.**
It runs the project's own test command, which GitAgent detects. The failure is
the project's; read the test output in the step's log. The command can be
changed in Setup, or the step skipped for this run with **Skip**.

**Push rejected: the branch is behind its remote.**
Someone pushed to the same branch. GitAgent offers to pull first (0.1.22).

**Push rejected: GitHub still has a branch with this name** from an earlier,
merged or closed pull request.
GitAgent offers to push under a new name, and opens the pull request under it
(0.1.56). Don't pull the old branch in: that mixes its commits into this
change. From 0.1.55 GitAgent avoids picking such a name in the first place.

**"ambiguous argument 'HEAD'" on a brand-new repository.**
Fixed in 0.1.61: the first commit after `git init` goes on the current branch
and is pushed with no pull request.

**Changes were committed outside GitAgent.**
The scan picks them up and the flow carries on from push.

## Review → Merge

**The pull request can't be merged because it conflicts with the base.**
**Bring the base in** switches to the pull request's branch and merges the
base into it (0.1.64). A clean merge is pushed and the merge is retried
(0.1.66). A real conflict stops before pushing, with the files to fix marked;
resolve them in the editor, then finish from GitAgent. Abandoning the pull
request is the last option, not the first.

**"This repository has uncommitted changes, so #145 was not merged."**
Merging would leave those changes stranded on a branch that is about to be
deleted, so nothing was changed. The step offers **Start** on **Commit → PR**
(0.1.185): on the pull request's branch it adds the changes to that pull
request, elsewhere it opens one of their own, and Review → Merge runs again
on the same pull request once the commit is done. The Commit → PR run's
header says what became of the merge: **then Review → Merge #145** while the
commit runs, **went on to** once the merge started, **did not start** when
another run or the Branches panel had the repository (start the merge again
by hand; before 0.1.186 this still read **went on to**), and **will not follow** when the commit failed or was rejected. If
Commit → PR is hidden for the repository or removed in Setup, **Start** says
so and runs nothing: commit by hand, then Review → Merge again.

**"Nothing to review" / the pull request changes no files.**
Everything on the branch is already in the base. GitAgent offers to close the
pull request (0.1.52, 0.1.53).

**CI checks are still pending.**
A trusted run doesn't stop at the commit flow for pending checks (0.1.32). A
merge is held when checks fail or the analysis flags a likely regression; that hold also stops a trusted run.

In a trusted run or with Trust all on, **CI status** waits for the checks, up
to two hours. With Trust all on it also runs failed ones again, twice at most,
when the logs show no error in the code, or up to six times over about four
hours when GitHub had no runner free. While they run, the step goes back to
waiting and the diff is analysed first. If the checks still have not passed,
the merge stops and says what was tried. Commits pushed meanwhile are analysed too, up to three times; after
that the step says **new commits not analysed**: a trusted run stops at the
merge, and Trust all goes on.

**The merge step says "new commits — checking and analysing them first".**
A commit was pushed just before a merge that a trusted run or Trust all had
approved, so GitHub refused it and nothing was merged. The run goes back to
**CI status**, up to three times, and waits for the new commit's checks.

**"Back to base" stops with "cannot lock ref".**
Another program (often an editor's background fetch) updated the same branch
at the same moment. GitAgent retries by itself and otherwise offers to fetch
again (0.1.72). The repository is fine.

## Release

**The release stops because `CHANGELOG.md` has no notes for this version.**
From 0.1.55 the Release flow drafts the notes with the model from what changed
since the last release, for the user to read and approve before they're
committed. A release that only touched CI, scripts or docs gets a
"no user-visible change" line without asking. **Release as build-only, with
no notes** skips them entirely (0.1.54).

**The release offered "build-only" although a pull request was just merged.**
The local copy hadn't pulled the merge yet. From 0.1.72 GitAgent pulls first,
and offers to if it can't do so safely.

**"Not released": the newest merged pull request failed its checks.**
The release script was not run. When the logs show no error in the code (a
runner that stopped, a timeout, a flaky test), **Run the failed checks again, then
release** runs only those, waits for them, which can take as long as CI does,
and goes on with the release once they pass. When the code is at fault, the
message shows the error: fix it in a new pull request, then release again.
With Trust all on, the step runs the failed checks again by itself, twice at
most, and stops here at once only when a re-run can't help.

**"Never ran, because GitHub had no runner free".**
GitHub gave up finding a machine for the check (its words: "The job was not
acquired by Runner"), most often for macOS. It says nothing about the code.
The same button runs it again. With Trust all on, GitAgent does so by itself,
up to six times with growing pauses, over about four hours, and these don't
count towards the two tries for checks that really failed.

**"Not released yet": the newest merged pull request's checks have not
finished.** The release script was not run. **Wait for the checks, then release**
waits for them and runs the step again; if they failed, it stops as above.
In a trusted run or with Trust all on, the step waits by itself and stops here
only after two hours, when GitHub stops answering, or when the run stops being
trusted meanwhile.

**The release script tagged the version but its push was rejected.**
Nothing reached the remote. GitAgent offers one button that undoes the local
release commit and tag, pulls and releases again (0.1.72). Retrying the push
alone can't succeed.

**"Release … did not finish": GitHub had no runner free for a job.**
The version is tagged, but its build is incomplete, so it is not out yet. Nothing
is wrong with the code, and the tag must not be made again: **Re-run the failed
jobs** finishes the same version. With Trust all on, GitAgent does so by itself,
up to six times with growing pauses, over about four hours. A build that failed
for any other reason stops at once.

## The model

**A drafting step runs for a very long time, or until the 15-minute timeout,
with a local model.**
The diff was larger than the model's context window and the instructions got
lost. From 0.1.57 what's sent is sized to the context window; lower
**Context window** in Settings for faster answers, or use a bigger model. With
Ollama, steps queue for the model one at a time; the step's log names the
step holding the model and says how long each wait has lasted (0.1.80).

**A model step stays "running" with an empty log.**
Before 0.1.80 an earlier step could keep the local model without finishing,
and every model step after it waited until GitAgent was restarted. Restart, or
update: such a step is now passed over after a minute. **Cancel run** also
stops a run for real from 0.1.80.

**The step log says some files weren't shown to the model.**
They didn't fit in the context window. Lock files go first, then docs and CI,
then the largest code files. Read the draft with that in mind, or raise the
context window if the model supports it.

**"No API key" or an authentication error from a hosted API.**
The key is read from the provider's environment variable or typed in for the
session; it isn't saved. Export it in the shell profile and restart GitAgent,
or enter it again.

**Commit messages are plain lists of files.**
No model is configured (**none** in Settings). That's a valid choice; pick a
model to get drafted messages.

## Repositories and branches

**"Back to base" failed with "'master' is already used by worktree".**
The merge ran in a second worktree, and the base branch is checked out in
another one; git won't check a branch out twice. From 0.1.82 the step updates
the base where it is checked out and leaves this worktree on its branch.
Before that, run `git pull` in the worktree that has the base, then **Skip
this step**.

**A repository cloned into the folder doesn't appear** (or a deleted one is
still listed).
Press **Refresh** at the top of the list (0.1.61 and later re-read the
folder).

**A branch is marked "nothing new".**
It has no change the base branch lacks: old merge commits, or work the base
already has from a squash merge. **Clean up** closes its pull request and
deletes it on the forge and locally, after confirming (0.1.62, 0.1.76). A
branch with an open pull request is never offered for clean-up.

**"Delete all merged" couldn't delete some branches.**
It lists each one it couldn't delete, with the error (0.1.73). Read the
error for that branch: it comes from git or the forge, not from GitAgent.
