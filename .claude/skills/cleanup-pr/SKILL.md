---
name: cleanup-pr
description: Clean up after a merged PR (e.g. from /implement-issue): remove its worktree and branches, pull master. Use when the user says a PR is merged or asks to clean up.
argument-hint: "[pr-number]"
---

Clean up after merged PR #N: N is the first token of `$ARGUMENTS`; none → the PR of the current branch (`gh pr view`); no PR there → ask. Only this PR's worktree and branches are in scope; every other worktree (locked ones belong to parallel sessions) and branch stays.

Run each git command on its own: the auto-mode classifier denies chains that mix deletions. The **main checkout** is the first entry of `git worktree list`.

## 1. Identify

`gh pr view N --json state,headRefName,headRefOid,mergeCommit`. State must be `MERGED`; otherwise stop and tell the user (a closed PR's branch may hold the only copy of the work). Then find the checkout holding `headRefName` in `git worktree list --porcelain`. It is a worktree under `.claude/worktrees/<dir>` (`<dir>` may differ from the branch name), or the main checkout itself (in-place run), or none (branch only).

## 2. Nothing to lose

In that checkout:

- `git status --porcelain` is empty.
- `git rev-parse HEAD` equals `headRefOid`: every local commit is in the merged PR. This replaces any diff against `origin/master`, which a squash merge and later master commits make noisy. HEAD ahead of it: `git log --oneline <headRefOid>..HEAD` is work the PR never had.

Any check fails → show its output and ask; remove nothing.

## 3. Stop background work

Stop this session's still-running background tasks and agents (a `gh pr checks --watch` loop, wait loops). `ExitWorktree` refuses while one may be working in the worktree.

## 4. Remove the checkout

**Worktree, session inside it** (entered with `EnterWorktree`): `ExitWorktree` with `action: "keep"`. `remove` refuses after every squash merge (the branch has commits the session's start commit lacks) and when another session holds the lock; `keep` just returns to the main checkout. Then, from the main checkout, `git worktree remove .claude/worktrees/<dir>`, without `--force`: its refusal on a dirty tree is a second guard.

- Session started inside the worktree (`ExitWorktree` has nothing to exit): `git -C <main checkout> worktree remove <path>`, and tell the user this session's directory is gone.
- Worktree locked by another live session: stop and ask.
- `Permission denied` (root-owned `target/` from docker runs before `user: host`): `docker run --rm -v "<main checkout>/.claude/worktrees:/wt" ci-tui-dev:latest rm -rf /wt/<dir>`, then `git worktree prune`.

**In place**: `git switch master` in the main checkout.

## 5. Branches

From the main checkout:

1. `git branch -D <headRefName>`. `-d` refuses squash-merged branches; step 2 already proved nothing is lost.
2. `worktree-<dir>`, the branch `EnterWorktree` created before the switch to the feature branch: if `git branch --list` shows it and `git merge-base --is-ancestor worktree-<dir> origin/master` passes, `git branch -D` it; otherwise report it.
3. `git ls-remote --heads origin <headRefName>`: empty is the normal case (the repo deletes head branches on merge). A line → `git push origin --delete <headRefName>`.
4. `git fetch --prune origin`: drops the stale `origin/<headRefName>`.

## 6. Update master

Main checkout on `master` and `git status --porcelain --untracked-files=no` empty → `git pull --ff-only`. Otherwise leave it as is (another session's work) and say why.

## 7. Report

Done when the worktree is absent from `git worktree list` and from disk, `headRefName` is gone locally and on origin, and the main checkout is on the pulled `master` (or the report says why not). Report: removed path, deleted branches, remote state, `git log --oneline -1` of master, anything left and why. Stale local branches whose upstream is `gone` (`git branch -vv`) are listed with a delete command for the user, never deleted unasked.
