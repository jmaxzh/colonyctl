# 0033. Commands without an agent: a job that is only a program

- Status: Accepted
- Date: 2026-12-26
- Amends: [0014](0014-security-boundary.md) (what a node's owner allows), [0017](0017-adapter-points.md) (what drives a job)

## Context

Looking up a version, reading a log or running an installation does not need a model. Through an agent each costs quota and
minutes, and while an installation runs the agent's waiting costs tokens too. Over SSH it is one command, but then nothing knows of
it: it does not queue for the phone, nobody can stop it from the board, and its result is gone when the connection breaks.

## Decision

- **`qarig run`, `run_command` and `POST /api/v1/commands` start a program with its arguments on a named node.** What comes back is
  the exit code and the end of the output; the whole output is in the job's raw archive.
- **A command is a job.** It has a number, waits for the devices it asks for, runs in a directory, the registered checkout or a new
  worktree, can be stopped with its whole process tree, survives a broken connection and is never run twice. Its runtime is
  `command`, which no agent definition can use. Exit code 0 is `passed`, anything else `failed`; both are `completed`.
- **No shell reads it.** Arguments reach the program as they were given. Whoever needs a pipe names the shell. A plain name is looked
  for on `PATH` as a shell would, on Windows also as `.cmd` and the like, but never in the working directory, whose content is what is
  being tested.
- **Commands and agents do not take each other's places**: a node runs up to four commands beside its agents' jobs. An agent without
  quota, or one that is not logged in, does not matter to them.
- **The machine's owner allows it** with `[policy] allow_commands`. `qarig init` writes `true`: a machine that is given to agents with full
  access can be given commands as well. Without the line, as in every configuration from before, nothing runs.
- **The hub's own machine needs `allow_commands_on_hub` as well.** It keeps the token that controls every machine.
- **Who may**: whoever holds the API token, as for a dispatch. The board can stop a command and never start one, and inside a job the CLI and
  the MCP server refuse it.

## Consequences

- Protocol 1.8: `commands` in `node_info`. Older nodes get no command (`unsatisfiable_requirements`, `commands`).
- **A command has no sandbox and is not bound by `max_permissions`.** A node that keeps agents to `read-only` but allows commands lets the
  token's holder do anything there. The sample configuration says so next to the setting.
- Its output was written by a program that may be under test: like an agent's text it is `untrusted`.
- A command that prints nothing for long does not count as quiet, since many do not. Its timeout ends it.
- When the node's program ends, the command ends with it and the job is `lost`, as an agent's is.

## Alternatives considered

- *A channel of its own beside jobs*: queueing, stopping, results that survive and the board would all have to be built again.
- *Leaving it to SSH*: many Windows machines have no SSH server, and what runs there runs outside the desktop session.
- *Passing a line to a shell*: every machine has another one, and quoting mistakes run something else than what was meant.
- *Limiting commands by a list*: any useful list, with `git`, `node` or a package manager in it, allows everything.
