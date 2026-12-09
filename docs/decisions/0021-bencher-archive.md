<!--
SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
SPDX-License-Identifier: GPL-3.0-or-later
-->

# 0021 — Archiving pull requests' branches in Bencher

**Status:** accepted (2026-12-09). Supersedes the archiving in 0019
("Pull requests from forks", "What was built").

## Context

Every pull request's results go to a branch of its own in Bencher,
`pr-<number>` (0019). When the pull request is closed, the branch is
archived, so that Bencher's lists only show the ones still open. 0019
archived it with a `pull_request_target` workflow, `performance-closed.yml`:
it runs the base branch's copy with the repository's secrets, also for
pull requests from forks, and only used the number.

By 2026-12-05, GitHub refused `pull_request_target` on public
repositories by default: the run ends in a startup failure ("GitHub
restricts `pull_request_target` on public repositories by default. To
allow the event trigger, configure an Actions policy."), with no job and
no log, and its failure mail goes out while every check of the pull
request is green. No branch was archived after 2026-11-30.

## Alternatives

- **Allow `pull_request_target` in the repository's Actions policy:**
  one setting and no change to the workflow, but it loosens a default
  GitHub tightened for every `pull_request_target` workflow to come, and
  the setting isn't in the repository, where the rest of CI's design is.
- **Archive from `master`'s upload** (`performance-upload.yml`), for
  every `pr-` branch whose pull request is closed: no workflow of its
  own, but it needs Bencher's list of branches on every push, and a
  closed pull request waits for the next push to `master`.
- **`pull_request` and `workflow_run`,** as the upload already does
  (0019, "Pull requests from forks"): the event's workflow keeps the
  payload without secrets, a second one archives with the key.

## Decision

The same two steps as the upload:

1. `performance-closed.yml` ("Performance closed", `pull_request`
   `closed`, no permissions, nothing checked out) keeps the event's
   payload as the artifact `closed`, for one day.
2. `performance-archive.yml` ("Performance archive", `workflow_run`
   after a successful run of the first, `actions: read`) runs
   `master`'s copy with the Bencher key. It checks out nothing, takes
   the number from the payload, checks that it is a number and that
   GitHub's answer for that pull request is `closed` at
   `github.event.workflow_run.head_sha`, and runs `bencher archive
   --branch pr-<number>`. A pull request reopened or pushed to since is
   left alone; one that was never measured has no branch, which is a
   notice, not a failure.

## Consequences

- No workflow uses `pull_request_target`; nothing depends on the
  repository's Actions policy.
- The artifact is data from the pull request, with the checks 0019 puts
  on the upload's. A fork could only name another closed pull request,
  whose branch is due to be archived anyway.
- A closed pull request from a first-time contributor whose runs were
  never approved isn't archived: its "Performance closed" waits for the
  approval, as its measurements did.
- `workflow_run` only fires for a workflow already on `master`: the
  archiving is first tried by closing the pull request that adds it.
- The branches of the pull requests closed while the archiving failed
  are archived once by hand, with `bencher archive`.
