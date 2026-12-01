# Accepting upstream changes

## Select the change

Fetch the upstream history and pin the target commit. Start from the current
`local-patches` tip and find its merge base with the target. Review the upstream
PRs since that base, including their dependencies and changes to defaults.
Check the fork history for earlier backports and [Fork features](FORKFEATURES.md)
for behavior that the change touches.

For each change worth taking, identify a concrete user-visible result or
maintenance need. If the fork already provides the result, check the existing
behavior before taking on a second implementation.

## Integrate on a branch based on `local-patches`

- **Independent fix.** Use `git cherry-pick -x` for a self-contained upstream
  commit. If a PR bundles the fix with unrelated changes, port the relevant
  behavior and its regression test. Record the upstream commit and PR in the
  fork commit message and explain any adaptation.
- **Full upstream release.** Merge the pinned upstream tag using ordinary Git
  merges. For a large release, merge successive commits from upstream's
  first-parent history in order. Choose boundaries where a change can be
  checked on its own, and finish at the tagged commit. This preserves ancestry
  for the next update. Keep the documented upstream base at the last fully
  integrated release when taking individual backports.

When resolving a conflict, preserve the fork's documented behavior unless the
update explicitly changes it. For example, adopting an upstream watcher fix
should preserve the backend selected by an existing Watchman configuration.

## Verify and accept

1. Exercise the affected behavior through its public interface. For a bug fix,
   reproduce the trigger on the fork baseline and check the corrected result on
   the candidate. For example, a references fix during indexing should also
   work when the caller requests grouped results and `broader_context`.
2. For each merge, check the fork features touched by the upstream diff,
   including changes Git merged automatically. For tool schema changes, inspect
   `tools/list` from fresh clients under both `agent` and `full`. For changes to
   server startup or file watching, exercise the affected path through the
   shared HTTP service with two worktrees and the configured watcher.
3. If the upstream implementation passes the fork's existing behavior checks,
   remove the duplicate fork implementation and rerun those checks. Before
   accepting a full release, verify that both the starting fork commit and the
   upstream tag commit are ancestors of the final candidate.
4. Integrate the verified candidate into `local-patches`. Update
   [Fork features](FORKFEATURES.md) when the upstream base or a documented
   difference changes.
