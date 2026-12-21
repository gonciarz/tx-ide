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
