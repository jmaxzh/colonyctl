# 0022. M1a review decisions: rejection backoff, Windows session 0, killing the hub; adoption and hub checks in M1b

- Status: Accepted, amended by [0024](0024-m1b-hub-hardening.md) (the pause on every node also ends when the node
  that showed the loss is lost, and is stored; the form of the hub's proof)
- Date: 2026-12-22
- Amends: [0019](0019-m1a-interface-review.md)

## Context

A review of M1a after the integration findings ([ADR 0021](0021-m1a-integration-findings.md)) left seven items:

1. A node that keeps rejecting a job for a temporary reason (a disk above its watermark, a device its owner keeps
   using) got the job back at every heartbeat, about every 15 s: each round a new attempt, lease epoch, `start_job`,
   resource probe and `job_rejected` event, thousands of times a day per job. Separately, heartbeats run no probe
   commands, so they report a resource that has a probe as `unknown`; the hub replaced its resource states with every
   heartbeat's, so the next heartbeat would wipe the `busy` a probe had just reported, and a job that needs that device
   would be sent to the node anyway. This cannot happen yet: the M1a hub sends no `probe` (probes come with M2,
   architecture §15), so no probe result reaches it.
2. In Windows session 0 (a node started over SSH or as a service) Codex's sandboxed commands time out (spike S1). Only
   `node_info` and `doctor` looked at the session, so such a node accepted `read-only` and `workspace-write` jobs whose
   every command then timed out, and the job ended as a confusing `agent_error`.
3. The durability tests ended the hub inside the test process. A database transaction in progress still ran to its
   end there, because it runs synchronously, so a transaction cut off halfway, which a killed process leaves, was never
   tested.
4. A heartbeat can make the hub adopt an attempt it does not know (protocol §7.2, ADR 0019): the job only has to exist,
   be unfinished and have no other live attempt. The rule is meant for a hub restored from a backup, but it asks for no
   sign of a restore, so a node, or an agent that reads its node's token (architecture §10), can take over any queued
   job by reporting it, also one whose requirements that node does not meet, and then report events for it.
5. When a node shows at `authenticate` that the hub lost state (protocol §7.1), the hub pauses new work on that node
   only. Until that node is reconciled, the hub can give a job that the node still runs, but that is queued in the
   restored database, to another node.
6. API clients do not check that what listens on `127.0.0.1:<api_port>` is the hub (api.md §2). While the hub is down,
   another system user on the same machine can listen on that port and receive the API token from the CLI, the MCP
   server or `doctor`.
7. Browsers send the board's cookie to every port on `127.0.0.1` and `localhost`, so a server that another system user
   runs there receives it when the browser opens one of its pages.

## Decision

**Done in M1a.**

- **Repeated temporary rejections back off** (protocol §7.3). The first temporary rejection (`resource_busy`,
  `capacity`, `draining`, `disk_full`) still keeps the node away from the job until its next heartbeat or probe
  result. From the second one of the job by the same node in a row, the job also waits before it is offered to that
  node again: 15 s after the second, doubling with each further one, at most 10 minutes, counted from the latest
  rejection; heartbeats during the wait do not end it. The count comes from the job's attempts on that node: a
  rejection by that node for another reason, or an attempt it accepts, starts the count again; rejections by other
  nodes do not count. The scheduler's pass every second offers the job once the wait is over.
- **A heartbeat's `unknown` does not overwrite a probe result** (protocol §8.1). The hub keeps a `free`, `busy` or
  `missing` without `heldBy` that a probe result reported since the previous heartbeat; the heartbeat after that
  replaces it. Any state a heartbeat reports itself (`held`, the `busy` of an ended attempt's processes, `free`,
  `missing`) replaces it at once. The M1a hub sends no `probe`, so the rule is set now for the probes of M2 and does
  not act in M1a: there the hub sees a resource that has a probe as `unknown`, and a busy device is found by the node,
  which probes again at `start_job` and rejects the job with `resource_busy`, after which the backoff above applies.
- **A Windows node in session 0 refuses Codex jobs that need the sandbox** (architecture §11). The Codex runtime
  decides which permissions use Codex's sandbox, so it also checks the session: before it starts anything it refuses
  `read-only` and `workspace-write` jobs, and the node rejects them with `runtime_unavailable` and a detail that says
  why and what to do (start the node in the desktop session). The hub keeps that node away from the job until its
  `node_info` changes; with no other node the job ends as `infra_error` with that text. `full-access` jobs run
  without the sandbox and are not blocked by this check, but the detail does not suggest them: a node takes them only
  when its `max_permissions` allows `full-access`, which `colonyctl init` does not write (`workspace-write`), and
  `full-access` agents on the hub's machine can read the API token (architecture §10). The runtime also reports a
  warning, which reaches `node_info` and `doctor`. Outside Windows the session is always interactive and nothing is
  refused. The answer comes from the operating system unless the runtime's options set it: the test kit sets it to
  interactive, so tests behave the same over SSH, and one node-level test acts as a node in session 0. The quickstart
  test of the real binary, run in session 0, checks the refusal instead of running jobs.
- **Durability tests kill a hub that runs in a process of its own** (development.md §5.2). The test kit's `test-hub`
  program runs the hub in a process of its own, like `test-node` for the node. `TestCluster::start_with_hub_process`
  starts it, and `stop_hub(false)` and `restart_hub(false)` kill it hard (`TerminateProcess`, `SIGKILL`) and start it
  again on the same data directory while the node keeps running. During one job the durability test kills the hub
  twice while it applies the backlog that piled up while it was down (in transactions of up to 128 events) and drops
  the node's connection once while it applies one. It checks that each kill came after the hub stored part of the
  backlog and before it stored all of it, then compares `node.db` with `colonyctl.db`, checks that `fake-codex`
  started once and that no hub process or agent is left. A hub changed to store a batch in one transaction and apply it
  in a second one fails this test; the in-process test it replaces passed with the same change.

**Deferred to M1b.**

- **Adopting an attempt the hub does not know needs preconditions** (before more than one machine is supported). Besides
  the rule of ADR 0019 (the job exists, is unfinished and has no other live attempt), the hub adopts an attempt that a
  node reports only when all of these hold:
  - there is a sign that the hub lost state: the `authenticate` of that node's connection showed lost state or a
    changed node instance (protocol §7.1), or that node rejected that job with `stale_epoch` and has not been
    reconciled since;
  - the job's requirements match the node, by the same check the scheduler uses to choose nodes for the job;
  - the attempt's lease epoch is not above the `highestLeaseEpoch` that node reported in `authenticate`.

  Otherwise the hub sends `stop_job` with reason `lease_revoked`, as for any other attempt it does not know.
  M1a adds no exposure: it supports one machine, and agents on that machine run as the user who can read the API token,
  so they can already stop, cancel and dispatch any job through the API (architecture §10).
- **Lost state pauses new work on every node.** When a node shows that the hub lost state, the hub assigns no new work
  to any node, not only to that one, until that node is reconciled, and it adopts the unknown attempts that node
  reports in `authenticate` (under the rules above). One window remains and is documented: after a restore, a node
  that did not run the lost attempts can connect before the node that did. Nothing has shown the loss yet, so the hub
  can give such a job to the first node, and the job then runs twice. In M1a `colonyctl up` provisions one local node
  and `node install`, which adds other nodes, is not available yet, so there is no other node to give such a job to,
  neither in this window nor in the one of item 5.
- **API clients check the hub before they send the token.** The CLI, the MCP server and `doctor` send a random
  challenge to the health endpoint, which needs no credential, and send the API token only when the answer is
  `HMAC(token, domain string || challenge)`, where the domain string is a fixed string that names this use. Only a
  hub that holds this data directory's token can compute it. Until then api.md §2 and architecture §10 state that
  another system user on the same machine can take the port while the hub is down.

**Kept.**

- **The board's session stays an `HttpOnly; SameSite=Strict` cookie** (ADR 0019). The board is served with
  `frame-ancestors 'none'` and `X-Frame-Options: DENY`, so no other page can frame it, and sessions expire 24 hours
  after login. On a machine shared with other system users, a server of another user on `127.0.0.1` or `localhost`
  receives the cookie when the browser opens one of its pages, and can read jobs and stop or cancel them until the
  session ends; api.md §2 says so. Sessions are kept in the hub's memory only, so they also end when the hub restarts;
  `colonyctl board` prints a new login link.

## Consequences

- A node that stays busy or short of disk space rejects a job at most once every 10 minutes once the wait has grown;
  the job can reach that node up to 10 minutes after the cause is gone, while other nodes can take it at once.
- On Windows a node started over SSH or as a service runs only `full-access` Codex jobs, and with the `node.toml` that
  `colonyctl init` writes (`max_permissions = "workspace-write"`) none at all; the others end as `infra_error` with
  `runtime_unavailable` and the reason, instead of `agent_error` after timeouts.
- The durability tests need the `test-hub` binary (`cargo build -p colonyctl-testkit --bins`; `cargo test --workspace`
  builds it).
- Until M1b, a node, or an agent that reads its node's token, can take over a queued job by reporting it in a
  heartbeat, and a hub that lost state can give a job that a node still runs to another node. Both must be closed
  before M2 adds more machines; the plan lists them under M1b (architecture §15).
- Until M1b, on machines shared with other system users, the API token can leak to a process that took the API port
  while the hub was down (api.md §2).

## Alternatives considered

- Backing off temporary rejections for every node, not per node: one busy node would delay the job on idle ones.
- Letting a session-0 node accept sandboxed Codex jobs and warn only: every command would still time out, and the
  job's end would not say why.
- Doing items 4 to 6 in M1a: on one machine items 4 and 5 add no exposure and item 6 is documented, so M1a is
  finished without them and M1b does them before M2 adds machines.
- Adopting unknown attempts only at `authenticate`, never at a heartbeat: a job rejected with `stale_epoch` is
  reconciled at the rejecting node's next heartbeat (ADR 0021), so it would wait until that node reconnects.
- Waiting after every start until every known node has connected before assigning work: it closes the remaining
  window of the pause, but one node that stays offline would stop all work.
- Checking which user owns the process that listens on the API port: it needs different system calls on each
  platform, while the challenge uses the token the client already has.
- Binding the board's credential to its origin (for example a token kept in `sessionStorage` and sent in a header):
  other ports would not receive it, but script on the board could read it, which `HttpOnly` prevents; ADR 0019 found
  it useful only together with peer-process checks, which are not built.
