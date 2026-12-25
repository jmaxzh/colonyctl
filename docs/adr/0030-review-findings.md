# 0030. Review findings: what a tested commit may run, and what a full disk or a sleeping hub may cost

- Status: Accepted
- Date: 2026-12-25
- Amends: [0023](0023-m1b-claude-code-telemetry-and-usage.md) (which settings a Claude Code job loads),
  [0025](0025-m2-multiple-machines.md) (what the node runs git on), [0028](0028-questions-messages-and-continuing.md) (which checks a
  continued job has)

## Context

A review of `main` found seven places where the code did less than these records promise. Two let the commit under test, or
an agent that is told to do something else, run commands outside its permissions. One turned an agent's text into instructions for the next
agent. Four could cost jobs, or give away a screen that is in use, after rare events: a node restart with processes left over, a hub that
slept, a full disk.

## Decision

**What is tested does not decide what runs**

- **`read-only` and `workspace-write` Claude Code jobs load no settings of the repository** (`--setting-sources user`). Its hooks, helpers, plugins
  and environment would run outside the sandbox. A list of forbidden keys would never be complete. The price: the project's `CLAUDE.md`,
  skills, commands and subagents are not loaded either. The agent is told to read the instructions itself, so they count as
  what they are, text of the repository. `full-access` jobs load everything.
- **The node settles a job's repository before the agent runs** and reads the commit there. In a worktree it made it names the git directory to git.
  In the owner's directories a job without `full-access` runs git only for the fingerprint, while its agent starts, and not when it reports a
  check; `changedFiles` is `null` then. git never looks into submodules, whose configuration is their own.
- **A check an agent added is not taken over by `continue`.** Checks are instructions, and a continued job can have another agent with more
  permissions. The same agent remembers it; a new one reads it in the quoted report.

**What is rare costs no job**

- **Resources stay busy across a restart of the node** while processes of an ended attempt still run (`tree_gone = 0`).
- **`lost_after_s` counts only time the hub ran.** While its machine sleeps no node can come back, and at the moment it wakes none has yet.
- **A commit that succeeded is reported as one**, also when reducing the backlog afterwards fails. Otherwise a job is rejected that the hub hears
  was accepted.
- **The node's connection loop does not wait for the disk.** Rejections are committed in the background. A repeated `start_job` of that
  attempt is ignored until the hub has acknowledged the rejection, or it could run although the hub is about to hear that it was rejected. A message that cannot be recorded closes the
  connection: only then does the hub tell the sender that it failed and take another answer.

## Consequences

- A project whose `workspace-write` jobs relied on its own Claude Code hooks, skills or subagents needs them in the agent's definition, or
  `full-access`.
- That the real CLI leaves the settings out rests on its documentation (ADR 0018); the test double does what that says.
- Job timeouts still follow the clock, also while the hub sleeps: the agent goes on working then.
- A confined agent that managed to write a `.git` into one of the owner's directories would still choose what git runs for the next job there. The agents'
  sandboxes are what keeps it from that; the node does not check it.
