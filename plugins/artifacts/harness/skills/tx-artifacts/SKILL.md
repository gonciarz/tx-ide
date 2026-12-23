---
name: tx-artifacts
description: Use when about to create or update a durable deliverable — a plan, doc, report, question set, a diff for review, or a code tour. The tx artifact workflow; subcommand syntax is in `tx artifact help`.
---

# tx artifact workflow

An artifact is a durable deliverable of one kind — `document`, `diff`, `html` or `tour` — recorded with
the agent that created it, with its files under `tx artifact path <id>`. Subcommand syntax is in
`tx artifact help`. The workflow:

- Create once, with a title; each create prints the new artifact's id:
  - `tx artifact create <file> --title "<title>"` — a document from a file (the default kind).
    Keep any temporary source file outside the git worktree (use `.md` for prose so nvim detects
    markdown) and remove it once created.
  - `tx artifact create --kind diff --title "<title>" --cwd <worktree> [--base <sha>]` — the
    diff of a checkout against a pinned base (default: the merge-base with the default branch).
  - `tx artifact create <page.html> --kind html --title "<title>"` — an HTML page (a report, a
    prototype, a visualization) that opens in the browser. It prints the page's `file://` URL
    (`tx artifact show` repeats it). Make the page self-contained: inline CSS, JS and images, or
    link them by absolute URL, because sibling files do not travel with the artifact.
  - With the tour plugin enabled, `tx tour create <stops.lua> --title "<title>" --cwd <worktree>` — a code tour whose stops
    point into the worktree (see the `tx-code-tours` skill). It is an artifact of kind `tour`.
- Revise a document, html page or tour by editing its working copy **in place** under
  `tx artifact path <id>` (`current.<ext>`; a tour's is `current.lua`), then run
  `tx artifact modify <id> [--changes "<summary>"]` after each meaningful revision — that snapshots
  a revision and gives the log and the timeline their milestone. No scratch copies. (`modify <id>
  <file>` replaces the working copy with another file.)
- A diff is never hand-edited: `tx artifact modify <id>` rewrites its patch from the worktree,
  and so does every `tx artifact open`.
- **Do not open artifacts yourself unless explicitly asked:** give the operator the artifact's
  title so they can open it via `prefix+A` (or `A` in picker/timeline/home/graph/board). Only run
  `tx artifact open <id>` when the operator asks you to open it — it opens an nvim view bound to
  the artifact (a document on its file, a diff in Diffview or the saved patch if unavailable, a
  tour with its stops loaded); an html artifact opens in the browser instead. Use it instead of hand-starting an nvim view on the file.
- `tx artifact ls [--kind K] [--session S]` lists artifacts; `tx artifact show <id>` prints the
  metadata and the revision log; `tx artifact diff <id>` diffs the last two revisions.
- A finished deliverable that clutters the `prefix+A` picker: `tx artifact archive <id>` hides it
  from the picker and `tx artifact ls` (content kept; `unarchive` restores, `ls --archived` shows
  it).
- The store lives under `$TX_DATA_DIR/plugins/artifacts/` — never create or move files there by
  hand; the record is authoritative and `tx artifact doctor` reports what drifted.
