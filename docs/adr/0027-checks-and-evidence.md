# 0027. Checks: results one by one, evidence on the hub, a verdict that follows from them

- Status: Accepted, amended by [0031](0031-models-and-fewer-calls.md) (`report_checks` takes several results at once)
- Date: 2026-12-25
- Amends: [0015](0015-execution-semantics.md) (the verdict of a job with checks is the node's, not the agent's)

## Context

An acceptance run answers several questions, and a single verdict with a text hides which. The screenshots that would
settle a doubt lie on the test machine. Agents say "everything passed" when they left something out, and a run that is
stopped or whose machine goes down loses all it found out.

## Decision

- **Checks are declared at dispatch** (`checks`: id and title). The core knows no more about them; a job without checks
  works as before.
- **The agent reports each result with a tool while it works**: `report_check` of an MCP server the node itself serves, on
  `127.0.0.1` with a random URL per attempt. Both runtimes take a server by URL, so neither had to change; no helper
  process, no file protocol. The listener is separate from the telemetry receiver, which the owner can switch off.
- **A report is checked while the agent can still correct it**: unknown check, missing file, a failure without a word on the
  old version. Evidence is copied before the answer, and the result is committed with it. Nothing that was reported is lost
  with the agent, the node program or the hub.
- **The service has to be there.** Codex starts a turn also when an MCP server cannot be reached; the model just does not see
  the tool. The node therefore waits until the agent has asked for the tools, and ends the attempt as `infra_error` if it
  does not. "Nothing tested" would be the wrong answer.
- **What was left out is asked for once.** That turn only adds results: outcome, verdict and final message stay those of the
  turn before.
- **The node computes the verdict**, only when the agent completed its work: `failed` if a check failed that is not shown to
  fail in the old version too, else `blocked` if one is blocked or untested, else `passed`. The hub cannot do it: it would
  have to know that no result is still on its way. What each check stood at goes with `job_finished`, so a restored hub can
  say which details it lost.
- **Old problems are not held against the change**, but they are listed.
- **Whoever dispatched the job can change a result**, with a reason. The agent's result and the verdict the job ended with stay
  recorded; the changed verdict is a field of its own.
- **Files of agents are never run as the board.** The hub serves PNG, JPEG, WebP, GIF and text by their content, everything else
  as a download, all with a sandboxing content security policy. HTML and SVG are shown as text. The board's cookie opens
  evidence only, not raw output or transcripts.
- **Evidence may lie outside the working directory only for `full-access` agents**, which can read everything anyway, and never
  in a directory that holds qarig's or an agent's configuration. In a worktree of the job's own there is a place for it that
  git ignores.

## Consequences

- Protocol 1.3, hub schema 5, node schema 4. A node of an older version gets no job with checks.
- The prompt grows by the list of checks and how to report. Codex shows its model only the server's instructions until it looks
  for the tools, so both name the tool in full.
- Known secrets are masked in every file, as text of any encoding. What a picture shows is not searched; it stays on your
  machines.
