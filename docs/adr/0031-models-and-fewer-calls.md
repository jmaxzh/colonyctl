# 0031. The newest suitable model, chosen when a job starts; fewer calls around a job

- Status: Accepted
- Date: 2026-12-26
- Amends: [0027](0027-checks-and-evidence.md) (results are reported together where that costs nothing)

## Context

A job has to be worth it compared with logging in to the machine over SSH and starting Codex there. Measured on five short
read-only questions, qarig took about 40 % longer and cost about 24 % more. Three things we can change without a new
feature:

- **The model came from the configuration, or from Codex.** A name in `qarig.toml` ages. Codex's own default is its largest
  model: on 2026-12-26 the three machines we looked at listed `gpt-6.3-astra` as the default, at four times the price of
  `gpt-6.2-sol`. Whoever leaves the name out pays for that without knowing.
- **Every result was a call of its own**, and every call sends the whole conversation again.
- **The dispatching model was not told what not to hand over**, nor that looking at a running job costs it tokens and changes
  nothing.

## Decision

**Model and effort**

- **A dispatch can choose both** (`model`, `effort`), and so can a job that continues another (another model only in a new
  session). They are put into the job's definition snapshot, so nodes of every version honour them, and analysis tells the
  results apart.
- **Order: the dispatch, the definition, the newest suitable one.** For Codex that is the `gpt-<version>-sol` with the highest
  version in Codex's own list (`model/list`), without hidden ones; for Claude Code its alias `sonnet`. Codex is asked while
  the job is prepared, on the machine it runs on: a new model counts from the next job on, without a restart, and a
  machine that has it first does not attract every job.
- When Codex cannot list its models, the last list counts; without one, or without a Sol in it, Codex decides as before.
  With a model provider of the user's own nothing is chosen: its models have other names.
- **A session keeps its model.** A job that goes on in the session of an earlier one gets the model that one ran with, also
  when there is a newer one.
- **Nodes report the models** and their efforts. A dispatch that names one that no machine lists fails at once and says
  what there is. A model that only the configuration names is not refused: Codex may run one it does not list.
- `list_agents` says which connected machines can run each agent.

**Results together.** `report_checks` takes several results and replaces `report_check`. Each is checked, recorded and
answered on its own, so one mistake costs none of the others. The agent is told to settle quick checks together, and to
report what it has before it starts something slow: what is reported stays when the job is cut short. The state of the
repository is read once per call.

**What the dispatching model is told.** The MCP server's instructions say when a short command of its own is the better way,
to give one machine one job, not to look at a running job, and to go on with `continue_job`. They stay below 2 KiB,
where clients cut them.

## Consequences

- Protocol 1.6: `models` and `automaticModel` per runtime, both optional. A hub of 1.5 ignores them. A node of an older
  version still runs jobs without a model with Codex's default until it is upgraded.
- **A behaviour change:** a job without a model no longer follows `model` in the user's `~/.codex/config.toml`. To keep
  that, name it in the agent's definition.
- The choice by name depends on how OpenAI names its models. When the pattern does not match any more, Codex's default is used,
  which costs more but works; `qarig status --nodes --json` shows `automaticModel: null` then.
- Whether a model follows the instructions can only be seen with real ones. The tests cover what is said, not what is done.

## Alternatives considered

- *Codex's default model*: the most expensive one.
- *A cheap model for execution, with a plan from a better one*: it was faster and far cheaper on easy questions, but once
  copied a number wrongly. Results that need checking again are not cheaper.
- *Choosing the model on the hub when the job is dispatched*: the job would wait for the one machine that is up to date.
- *How long similar jobs took before, as help for choosing*: commands and machines change too much for it to tell anything.
- *Keeping `report_check` beside the new tool*: agents can call only tools that are listed, and two tools for one thing
  cost tokens in every request.
