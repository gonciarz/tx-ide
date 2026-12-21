---
skills: [tx-dev]
---

## Isolated dev instances

Never test `tx-ide` changes against the live `tx-ide` server or live remote hosts. Before
spinning up an isolated `tx` instance to test changes or run experiments, follow the `tx-dev`
skill (shipped at `$TX_DATA_DIR/harness/skills/tx-dev/SKILL.md`): bootstrap and start it with
`tx dev create <name>` (which opens its detached `home` view so the operator can jump in via
`prefix+s` or `tx dev attach <name>`), drive it via `TX_APPNAME=<name> tx ...`, and tear down
with `tx dev stop` / `tx dev rm`.

## Tests and merging PRs in `tx-ide`

- **Local development:** Do not run the full workspace CI test suite (`cargo test --workspace`)
  unless the operator explicitly asks for it; run only targeted tests for the crate(s) you changed
  and verify behavior in a `tx dev` instance.
- **Merging PRs:** When the operator asks you to open and merge a PR into `develop`, wait for the
  fast PR checks (`pr-issue-link/issue-link` ~4 s, `ci/docs-site` ~20 s, and any other quick
  checks) to pass, then squash-merge without waiting for the long `ci/test` check (~5 min; any CI
  test failure will be checked and fixed afterward).
