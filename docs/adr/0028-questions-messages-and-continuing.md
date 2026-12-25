# 0028. Questions, messages and continuing: an acceptance run is a conversation

- Status: Accepted
- Date: 2026-12-25
- Amends: [0013](0013-delivery-guarantees.md) (one more command, never repeated), [0015](0015-execution-semantics.md) (what
  counts as quiet, and towards a timeout)

## Context

An agent that lacks an account or a decision gives up, and the machine has been set up for nothing. Whoever dispatched the
job sees that it goes the wrong way and can only stop it. After a fix the next round starts from zero: a new worktree, an
agent that finds everything out again.

## Decision

**Questions**

- `ask {question, tried}` is a tool of the node's report service, so jobs with checks have it. It returns at once and tells the agent to
  end its turn; **the answer is the next turn's prompt**. A tool call that stays open for half an hour would depend on
  time limits of agents we do not control.
- The turn an agent asked in is not how the job ends. While it waits, the attempt has no result yet: a job stopped then is
  `stopped`, not completed.
- **Waiting costs no time.** The node's timeout, the hub's and the watch for quiet jobs all leave it out; otherwise the hub would
  stop the job behind the node's back. After `[hub] question_wait_s` (30 minutes; the device stays reserved) the job ends with
  what it has: open checks are untested, the verdict is `blocked`. 0 switches questions off.
- **Whoever waits is woken, once.** `wait` returns for a question, a quiet job and a node that went away, with a cursor, so that the
  same thing wakes nobody twice. Clients that do not pass one are only woken by finished jobs, as before.

**Messages**

- **At most once, and never sent again by themselves.** "Do not touch the settings" may be wrong ten minutes later. The node records
  the message's id together with the event that it has it. When a connection breaks before that, the message has `failed`, and
  the sender decides. `unknown` means that nobody can tell whether the agent has it.
- Codex takes messages with `turn/steer` and answers whether the turn still runs. Claude Code reads another user message on its input
  after the current tool call, or in a turn of its own when the last one was over; it names what it read. The node waits a minute for
  that before it counts the job as ended.
- While an agent waits for an answer, a message without the question's number is refused: it would be taken for the answer.

**Continuing**

- `continue` makes a **new job** on the same node, in the same directory, with a **copy** of the agent's session (Codex `thread/fork`,
  Claude Code `--resume --fork-session`). The earlier job and its session stay as they are, and can be continued again.
- The definition is the one the earlier job had, whatever the configuration says now. Another agent needs a new session, which is told
  how the earlier job ended, as a quote it should check.
- **The node decides whether nothing of the earlier job runs any more**, by its own launch record. The hub may have given up a job
  whose node was away while its agent went on.
- **Only worktrees qarig made are switched to another version**, and only when no file git knows is changed. Otherwise the job fails and
  names the files. Whether it is still the worktree it was made as is checked before git reads a file there, as when cleaning up
  ([0025](0025-m2-multiple-machines.md)): an agent can rewrite its `.git`. A checkout that began is carried through, also when
  the job is stopped: one broken off would look like somebody's changes.
- What cannot be done fails with the reason. Nothing falls back to a new session by itself.
- **Usage is each job's own.** Codex counts on in a copy and says where it starts; that is subtracted. Claude Code's documentation says
  so of the cost only; its token totals count as the whole conversation's when the models' costs add up to that cost.

## Consequences

- Protocol 1.4, hub schema 6, node schema 5. Older nodes keep running jobs, but take no messages and continue nothing.
- A copied session keeps the instructions it began with; what is new for a round goes into the prompt.
- An agent can ask what it should not. A question is untrusted text for whoever answers, and the tool descriptions say so.
- Jobs without checks cannot ask: they have no report service.
