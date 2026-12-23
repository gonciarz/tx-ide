---
skills: [tx-dev]
---

## Isolated dev instances

Never test `tx-ide` changes against the live `tx-ide` server or live remote hosts. Before handing
off any `tx-ide` change for review, follow the `tx-dev` skill (shipped at
`$TX_DATA_DIR/harness/skills/tx-dev/SKILL.md`) to prepare an isolated `tx dev` instance with
persistent fake-engine sessions (unless real LLM calls are required) and a feature-specific testing
layout/view (not bare `home`) showing explicit numbered manual test cases (steps, keys/commands,
expected outcomes) in a dedicated pane alongside the feature panes, mirror those test cases in your
overview artifact, and leave the instance running until the PR merges.

## Tests and merging PRs in `tx-ide`

- **Local development:** Do not run the full workspace CI test suite (`cargo test --workspace`)
  unless the operator explicitly asks for it; run only targeted tests for the crate(s) you changed
  and verify behavior in a `tx dev` instance.
- **Merging PRs:** When the operator asks you to open and merge a PR into `develop`, wait for the
  fast PR checks (`pr-issue-link/issue-link` ~4 s, `ci/docs-site` ~20 s, and any other quick
  checks) to pass, then squash-merge without waiting for the long `ci/test` check (~5 min; any CI
  test failure will be checked and fixed afterward).

## Post-merge cleanup

Keep the `tx dev` instance and artifacts alive during PR review. Once the PR merges, clean up and
retire:

1. Remove the dev instance: `tx dev rm <name>`.
2. Close any processes, mockups, or views opened for this task (`tx process close`,
   `tx ui view close`, `tx mockup stop`; never `home` or unrelated views) and any open editor/diff
   views bound to this session's artifacts (`tx process ls`).
3. Close and archive this session's own artifacts (`tx artifact ls --session "$(tx whoami)"`,
   verify ownership with `tx artifact show <id>`, then `tx artifact close <id>` and
   `tx artifact archive <id>`; never `tx artifact purge --archived`).
4. Retire this session as your final shell command so your confirmation reply lands first:
   `nohup sh -c 'sleep 5 && tx stop "$1"' _ "$(tx whoami)" </dev/null >/dev/null 2>&1 &`.
