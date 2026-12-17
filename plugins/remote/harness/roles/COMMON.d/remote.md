---
skills: [tx-remote]
---

## Remote agents

Before spawning, opening, or managing an agent on a remote host (such as `studio`), follow the
`tx-remote` skill (shipped at `$TX_DATA_DIR/harness/skills/tx-remote/SKILL.md`). Remote agents are
addressed as `<host>:<agent>`, always run on their remote host's own harness and repos, and are
exposed locally through `tx remote open <host>:<agent> --detach` so the operator can jump in with
`prefix+s`.
