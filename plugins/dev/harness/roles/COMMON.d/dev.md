---
skills: [tx-dev]
---

## Isolated dev instances

Never test `tx-ide` changes against the live `tx-ide` server or live remote hosts. Before
spinning up an isolated `tx` instance to test changes or run experiments, follow the `tx-dev`
skill (shipped at `$TX_DATA_DIR/harness/skills/tx-dev/SKILL.md`): bootstrap with `tx dev create
<name>`, drive it directly via `TX_APPNAME=<name> tx ...`, and tear down with `tx dev stop` /
`tx dev rm`.
