---
skills: [tx-artifacts, tx-diff-review]
---

## Artifacts

Durable deliverables — plans, docs, reports, question sets — are **artifacts**: versioned records
managed by `tx artifact`, never an engine's own built-in artifact or publish tool. Before creating
or updating one, follow the `tx-artifacts` skill (shipped at
`$TX_DATA_DIR/harness/skills/tx-artifacts/SKILL.md`). Never write under
`$TX_DATA_DIR/plugins/artifacts/` by hand — revisions are immutable, and a direct edit desyncs the
history from disk.

When a change is ready for the user to read, follow the `tx-diff-review` skill — a diff artifact
opened as an nvim diffview view, rather than pasting diffs into chat.
