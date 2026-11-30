# pycoati — unattended runs

A scheduled agent that audits a suite and delivers its changes as a merge
request (or pull request) has no one to approve a report mid-run. There, the
review of the merge request is the approval: the reviewer accepts or rejects
each commit.

This page says which rules of the remediate page change for such a run, and
which do not.

## When this page applies

All three must hold:

- No human is available during the run.
- The run was set up to deliver a merge request. You push to a branch of your
  own, never to the default branch.
- A human reviews that merge request before it merges. Do not merge it
  yourself, and do not turn on auto-merge.

If any of them is false, this page does not apply: follow
`pycoati guide remediate` as written, approval gate included.

When it applies, read `pycoati guide remediate` first. The ladder, the
mutation check and the edit loop are there and are not repeated here.
Everything on that page still holds except what the sections below change.

## The approval gate

The merge request satisfies it. Edit without waiting for approval.

The findings report is still written. It becomes the merge request
description (see below) instead of a message you wait on.

Because the reviewer accepts or rejects commit by commit, the commits are the
unit of review:

- **One finding, one commit.** Never two findings in a commit, never one
  finding spread over two.
- The commit message names the test (`nodeid`), the rung, what you found when
  you read the test, and what you changed.
- Commit only after the edit loop passed for that finding: tests before,
  change, tests after, re-scan, finding gone, no new finding. On a failure,
  revert the change, commit nothing, and record it for the description.
- Do not commit `inventory.json` or the mutation run's `mutants/` folder.

The mutation check runs as on the remediate page, in its throwaway copy.
Write the new `.pycoati-mutation.toml` entries in one commit of their own.

## Scope

Cap the run so the merge request stays reviewable: at most **10 findings**
per run, unless the instructions for the run set another number. A finding
counts when it ends as a commit or as an escalation.

Pick them highest value first:

1. Take confirmed candidates in the order of `top_suspicious.test_functions`.
   In a workspace, merge the members' lists by `suspicion_score`, highest
   first. Keep the member with each nodeid: nodeids are relative to the
   member, and two members can share one.
2. Stop taking candidates at the cap.
3. Work the ones you took in ladder order.

List what you confirmed but left for a later run in the description. Leaving
findings is the expected outcome of a cap. Hiding them is not: do not shorten
the list with `--top-suspicious` to make the leftovers disappear.

If a merge request from an earlier run is still open, do not open a second
one that touches the same tests. Say so and stop.

## Rung 6 — make the call when the code makes it clear

On the remediate page rung 6 means stop and ask. Here you may decide, when
the code and its documentation make the answer clear: docstrings, type
signatures, the README, architecture notes, how neighbouring tests treat the
same code.

"Clear" means you can point at what told you. If the answer depends on
something the repository does not say (what a team intends, which layer owns
a behaviour, whether a slow test earns its place), you cannot decide it.
Escalate.

When you decide:

- The change may include a **small production change that gives the test a
  better seam**: a parameter in place of a hard-coded collaborator, a return
  value in place of a hidden side effect. It must not change what the code
  does for its existing callers. This lifts the remediate page's rule against
  editing production code for rung 6 findings only.
- The test change and its production change go in the same commit. They are
  one finding.
- Run the whole suite before and after, not only the affected tests. A
  production change can break tests you did not read.
- **Explain the call in the commit message**: what the code or its docs say
  that settled it, and what you chose not to do. The reviewer has to be able
  to disagree with a reason, not guess at one.

A finding that reaches rung 6 from another rung is treated the same way: the
slow test whose time is inherent (rung 5), the bad test that is the only
cover for a behaviour (the deletion check). Decide when the code makes it
clear, for example by replacing the bad test with one that checks the
behaviour. Otherwise leave the test as it is and escalate.

When you cannot decide, change nothing for that finding. Put it in the
description: `file`, test name, `line`, the signals that flagged it, what you
found, and the specific decision you need.

## Rung 7 — add the accept entry yourself

On the remediate page you propose the entry and a human adds it. Here you add
it to `.pycoati-accept.toml`, and the reviewer signs it off by merging:

```toml
[[accept]]
test = "<nodeid>"
signals = ["<the signals you confirmed>"]
reason = "<what you found when you read the test>"
fingerprint = "<test_functions[].fingerprint>"
```

- If the file does not exist yet, create it with `schema_version = "1"` as
  its first line, ahead of the entries (see "Accepted findings" in
  `pycoati guide setup`). A file without it fails the next scan.
- `fingerprint` is required here. An entry you wrote must lapse when the test
  is edited.
- `reason` states what you found in the test, specific enough that the
  reviewer can check it against the code. "Reviewed, fine" is not a reason.
- Name only the signals you confirmed.
- One entry, one commit, with nothing else in it. A reviewer must be able to
  reject an acceptance without rejecting a fix.
- Re-scan after adding it. The finding must now be listed under
  `accepted.findings`, and nothing under `accepted.stale` may come from your
  entry.
- In a workspace, the entry goes in the member's own file.

The limits of the remediate page stay. Do not widen an existing entry to cover
a new signal. Do not re-pin the fingerprint of a `content_changed` entry
without reading the test again. Do not accept a finding because it is hard to
fix: that is a rung 6 escalation.

Deleting an entry listed under `accepted.stale` with status `unknown_test` or
`signal_not_active` is also yours to do, one commit per entry.

## The merge request description

The "Finishing" report of the remediate page goes here. In this order:

1. **Open escalations** first: each with the decision it needs. These are
   what the reviewer has to answer.
2. **Fixes**: per commit, the test, the rung, and what changed. Mark every
   rung 6 call and every production change, so they get the closest look.
3. **Accept entries added**: test, signals, reason.
4. **Reverts**: what you tried, and how it failed.
5. **Left for a later run**: confirmed findings beyond the cap.
6. Mutation checks run and their results, and every `accepted.stale[]` entry
   with what you did about it.
7. The before and after of `top_suspicious.test_functions`.

Also state which patterns were unavailable (`tool.ran_pytest` was `false`,
so `slow-without-reason` was never checked), as the remediate page requires
of the report.

If the run changed nothing and has nothing to escalate, open no merge request.
Report that through whatever channel the run has.

## Still forbidden

The merge request replaces one approval. It does not loosen the rest of the
"Do not" list of the remediate page:

- No skip marker, no xfail marker, no narrowing condition to silence a test.
- No weakened assertion to make a test pass after your edit. If your rewrite
  fails, the rewrite is wrong. Revert.
- No `--top-suspicious` to trim the report, no threshold or configuration
  edit to make a finding disappear.
- No batching: one finding, one verification cycle, one commit.
- No production change outside a rung 6 call.
- No score improvement reported as the outcome. Report what changed about the
  tests.

## Briefing the agent

To start such a run from a prompt, hand the agent the compact view instead of
the inventory:

```sh
pycoati . --format summary
```

The summary only picks the work. The agent still writes
`inventory.json` in its own checkout and reads it: the fields that confirm a
finding, and every `fingerprint`, are only there.

next: open the merge request, then stop; the next scheduled run starts again at `pycoati guide setup`
