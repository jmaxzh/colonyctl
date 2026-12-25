# 0026. The project is called qarig and is made for acceptance on real machines

- Status: Accepted
- Date: 2026-12-24

## Context
The project started as "one agent dispatches work to agents on several machines". Used that way every day, it turned out
to have one job that other tools do not do well: trying a change on real Windows and Mac machines, where two jobs must
not get the same screen or phone. For general work side by side, desktop apps such as Orca are ahead and stay ahead.
The old name, colonyctl, was long and said nothing about any of this.

## Decision
- **Focus.** Acceptance on real machines: an agent changes code on one machine, another agent tries it on others and
  answers with a verdict and evidence. What makes such a run more complete comes first. The core stays general: nothing in
  the hub, the node or the protocol assumes that a job is an acceptance run.
- **Order.** First everything one acceptance run needs (a result per check, evidence on the dispatcher's machine,
  questions, messages, continuing a finished job, code that is not pushed); then what blocks runs (another agent when the
  quota is used up, dispatching from other machines, preparing the environment, noticing the owner at the screen); then
  more agents and packaging. Computer screens come before phones. Experiments, evaluations and the metrics catalogue,
  planned for M3, wait.
- **Not planned for now:** a team version, several hubs with an election, a tool of our own to operate user interfaces.
- **Name.** `qarig`: QA and rig, a test bench. The binary, the crates (`qarig-*`), the data directory, the configuration file
  (`qarig.toml`), the database (`qarig.db`), environment variables (`QARIG_*`), telemetry attributes (`qarig.*`), the names
  of the tasks registered with the system, the prefix of node tokens (`qnode1`) and the domain strings of hashes and
  proofs all changed with it, and so did the test vectors in [protocol.md](../protocol.md) and [api.md](../api.md).
- **No compatibility with the old name.** Nothing had been released. A data directory of colonyctl is neither read nor
  touched; whoever has one keeps it or deletes it.

## Consequences
- Older records and the [validation log](../validation.md) use the new name throughout, also where they describe what was
  done before the change. This is the one exception to not rewriting them ([README](README.md)).
- Hubs and nodes from before and after the change do not understand each other: their proofs differ. Replace both.
