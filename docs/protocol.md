# Node protocol

> Version 1.8. The protocol between the hub and the node programs
> ([architecture §6](architecture.md#6-node-protocol), ADRs [0013](adr/0013-sqlite-outbox-and-reconciliation.md),
> [0014](adr/0014-security-boundary.md), [0015](adr/0015-execution-semantics.md),
> [0017](adr/0017-adapter-points.md), [0019](adr/0019-m1a-interface-review.md),
> [0025](adr/0025-m2-multiple-machines.md)). It is public so that alternative transports (for example a bridge to
> another agent runner) can speak it without Rust. The Rust types live in the `qarig-protocol` crate (`node`
> module); the normative JSON Schemas are generated from them:
>
> - [`schemas/node-frame.json`](schemas/node-frame.json): frames from node to hub
> - [`schemas/hub-frame.json`](schemas/hub-frame.json): frames from hub to node
> - [`schemas/blob-status.json`](schemas/blob-status.json), [`schemas/blob-upload-query.json`](schemas/blob-upload-query.json),
>   [`schemas/blob-error.json`](schemas/blob-error.json): the blob endpoint

## 1. Conventions

- Every message is one WebSocket **text** frame holding one JSON object with a `type` tag.
- Field names are `camelCase`. Enum values and tags are `snake_case` (`job_finished`, `agent_error`), except values
  that come from configuration, which keep its spelling (`claude-code`, `workspace-write`).
- Timestamps are RFC 3339 strings in UTC. Each field says whose clock it is.
- Ids: job ids, attempt numbers, lease epochs, generations and sequence numbers are JSON integers; stream ids and
  instance ids are UUID strings; nonces, proofs, tokens, keys and SHA-256 digests are 64 lowercase hex characters.
- Receivers **ignore unknown fields**, also inside definition snapshots. Optional fields may be `null` or absent.
- New enum values, frame types and event kinds only appear with a new minor version, and a side only sends what the
  negotiated version defines (§5), with two exceptions: events are sent exactly as they were committed to the outbox,
  whatever version they reach (§6.4); and stable-core frames are sent before a version is negotiated (§5). Receivers
  therefore read enum values they do not know in stable-core frames as `unknown`, keep unknown event kinds, and keep
  events they cannot read (§6.4).
- An attempt is identified by `job`, `attempt` and `leaseEpoch` together. Lease epochs come from one hub-wide counter,
  so on a node the epoch alone identifies the attempt (§7).

### 1.1 Canonical JSON

Content hashes of JSON values (definition snapshots, dispatch idempotency, stored events) are computed over a
canonical form: no whitespace; object members sorted by the UTF-8 bytes of their keys; members whose value is `null`,
`[]` or `{}` left out (recursively, after their own members were left out); array elements kept in order; strings and
numbers written as `serde_json` writes them (only `"`, `\` and control characters escaped, other text as UTF-8;
integers in decimal). Leaving out empty members means that an optional field added by a later version does not change
the hash of a value that does not use it.

The definition snapshot hash is `SHA-256("qarig agent def v1" || 0x00 || canonical(definition))`. The node checks
it on the `definition` value **as received**, unknown fields included, before it parses the snapshot; a node that
re-serialised the parsed value would drop fields a newer hub added and compute a different hash.

**Test vector** (also in `crates/qarig-protocol/tests/roundtrip.rs`):

| Input `definition` | `{"runtime":"codex","model":"gpt-6.2-sol","effort":null,"instructions":"Test the login.","skills":[],"mcp":{},"permissions":"read-only","requires":{"resources":["phone"],"platform":null,"labels":[]},"verdict":"structured"}` |
|---|---|
| Canonical JSON | `{"instructions":"Test the login.","model":"gpt-6.2-sol","permissions":"read-only","requires":{"resources":["phone"]},"runtime":"codex","verdict":"structured"}` |
| Hash | `5a87e01941408f84c3c709c386f7b2ead0a8e3c3087a085ceb6e555a03121bf0` |

Environment fingerprints (`session_info.envFingerprint`, §8.3) are
`SHA-256("qarig env fingerprint v1" || 0x00 || canonical(envFingerprintJson))`. Test vector (also in
`roundtrip.rs`): the parts `{"inputs":[{"label":"codex-home/config.toml","missing":true,"sha256":null}],
"qarig":"0.1.0","git":{}}` have the canonical JSON
`{"inputs":[{"label":"codex-home/config.toml","missing":true}],"qarig":"0.1.0"}` and the fingerprint
`af70c40d5a451baeec11e97cff022c1c03af3aaa039d83bbcec97d3434f68061`.

## 2. Connection

- The node dials `ws://127.0.0.1:7601/v1/node`. Port 7601 is the only port forwarded through the SSH reverse tunnel the
  hub keeps to each node (`ssh -N -R 7601:127.0.0.1:7601 <node>`); the API port 7600 is never reachable from nodes.
  LAN mode with TLS comes after v0.1.
- The SSH tunnel (later TLS) provides confidentiality and integrity of the stream. The handshake below provides mutual
  authentication; it does not protect frames after the handshake against a party that can modify the stream.
- The hub refuses any HTTP or WebSocket request on 7601 that carries an `Origin` header (nodes never send one;
  browsers always do), keeps at most 16 unauthenticated connections and starts at most 10 handshakes per second; it
  closes further connections at once.
- Frames larger than 1 MiB are refused (§10). Both sides send WebSocket pings; a side that sees no frame and no pong
  for three heartbeat intervals closes the connection.
- Each handshake frame must arrive within 10 seconds of the previous one.
- The hub keeps **one connection per node**. When a node authenticates while it has another connection, the older one
  gets `rejected superseded`, whatever its stream.

## 3. Tokens and keys

A node token has the form

```text
qnode1.<id: 16 lowercase hex>.<secret: 64 lowercase hex (32 bytes)>
```

The hub creates it; `node install` reads it from a file or stdin, never from the command line, and stores it in a
user-only file. The `id` is public and tells the hub which node is connecting; the node's **name** comes from the hub's
record for that id, never from the node.

Both sides derive the authentication key

```text
K = SHA-256( "qarig node auth key v1" || 0x00 || secret )
```

The hub stores only `K` (and the id), not the token, and keeps `K` outside its database, in the user-only file
`<data dir>/secrets/node-keys`: the database is meant to be copied and analysed. `K` is still a credential: whoever
holds it can complete the handshake as either side. `node forget` and a new token replace it.

**One data directory, another registration.** A node keeps its token for as long as it is registered, so the node
remembers the id of the token its records belong to. When it starts with another one, its directory was registered anew:
forgotten and added under another name, or connected to another hub. What it holds for the earlier registration can reach
no one, and the new one must not take it for its own. So the node starts a new stream, drops the events it had not sent
(their files stay for 14 days), no longer reports those attempts, and reports neither their highest lease epoch nor
their highest job id, which the hub would take for a sign that it lost state (§7.1). The launch records stay, and
`authenticate.foreignLeaseEpoch` (1.2) names the highest epoch in them: the hub gives out only higher ones, so an epoch
still names one attempt on the node. To a hub of 1.1 the node reports it as `highestLeaseEpoch`. The hub's own node is the
exception: `qarig up` replaces its token at every start, and it stays the same registration. A node upgraded from a
version that remembered no token keeps its stream.

Every process that runs as the node's user, including the node's agents, can read the node token and impersonate the
node (architecture §10). The node checks what a hub asks of it against its policy (`node.toml`), whoever the hub is.

## 4. Handshake

```text
node                                                     hub
 │ hello {protocol, tokenId, nodeNonce, nodeInstance,      │
 │        bootId, streamId, generation, software}  ───────►│ look up K by tokenId (unknown → rejected auth_failed)
 │◄─────── challenge {protocol, hubInstance, hubNonce,     │
 │                    hubProof = MAC(K, T(hub))}            │
 │ verify hubProof; on failure close without answering      │
 │ authenticate {nodeProof = MAC(K, T(node)), highestSeq,  │
 │               ackedSeq, highestLeaseEpoch,               │
 │               highestJobId, foreignLeaseEpoch,           │
 │               info, running}                     ───────►│ verify nodeProof (failure → rejected auth_failed)
 │                                                          │ then: node disabled, generation, stream position,
 │                                                          │ supersede the older connection (§6.1, §7.1)
 │◄─────── welcome {node, protocol, lastAckedSeq,          │
 │                  acceptsNewWork, pausedReason,           │
 │                  heartbeatIntervalS, hubTime, blobToken, │
 │                  accountHmacKey}                         │
 │         or rejected {code, message, retryAfterS}         │
```

- **Nothing changes before both sides are authenticated.** The hub answers every known token id with `challenge`; it
  checks the node's state (disabled, generation, stream position) and supersedes an older connection only after it
  verified `nodeProof`, and answers with `rejected` instead of `welcome` when one of these fails. It updates its
  records (highest generation, instance, boot) only after authentication.
- The node verifies the hub's proof **before** it reveals its state (running attempts, node info, acknowledgement
  position). A process that grabs port 7601 on the node while the tunnel is down only sees what `hello` carries (token
  id, instances, boot id, stream id and generation), cannot hand out work, and cannot make the node change anything:
  a `rejected` that arrives before the node verified `hubProof` is not authenticated, so the node ignores its code and
  `retryAfterS` and reconnects after a backoff of at least 5 seconds. It never switches streams or stops reconnecting
  because of such a frame.
- After `hubProof` is verified, `rejected {code, message, retryAfterS}` means what its code says, and the hub closes
  the socket. Codes: `auth_failed` (unknown token id before `challenge`, wrong proof after `authenticate`; token ids
  are public, so saying which costs nothing and keeps a revoked token diagnosable), `unsupported_version`,
  `stale_generation`, `stale_stream`, `superseded`, `node_disabled`, `handshake_timeout`, `protocol_error`,
  `hub_shutting_down`. `retryAfterS` is at least 5; `null` means do not retry automatically. The hub only sends codes
  the version in `hello.protocol` defines; a code the node does not know reads as `unknown` and is handled through
  `retryAfterS`.
- `blobToken` (32 bytes from a CSPRNG, compared in constant time) authorises the blob endpoint (§9) for this node and
  the lifetime of this connection; it stops working when the connection closes or the token is revoked.
- `accountHmacKey` is the installation's key for account HMACs: the node turns agent account ids into
  `HMAC-SHA256(key, id)` before anything leaves it, so every node computes the same value for one account. The hub
  keeps it in the user-only file `<data dir>/secrets/account-hmac-key` (created on its first start) and sends it from
  protocol 1.1 on; with a negotiated version of 1.0 it is `null`.

### 4.1 Authentication transcript

`MAC` is HMAC-SHA256 with key `K`. `T(role)` is the following byte string, where `lp(x) = u32be(len(x)) || x`, strings
are UTF-8, nonces are their 32 raw bytes and UUIDs their 16 raw bytes (RFC 9562 byte order):

| # | Field | Encoding | Source |
|---|---|---|---|
| 1 | domain | `lp("qarig node auth v1")` | constant |
| 2 | role | `lp("hub")` for `hubProof`, `lp("node")` for `nodeProof` | constant |
| 3 | token id | `lp(tokenId)` | `hello` |
| 4 | node version | `u16be(major) \|\| u16be(minor)` | `hello.protocol` |
| 5 | hub version | `u16be(major) \|\| u16be(minor)` | `challenge.protocol` |
| 6 | node nonce | `lp(32 bytes)` | `hello.nodeNonce` |
| 7 | hub nonce | `lp(32 bytes)` | `challenge.hubNonce` |
| 8 | node instance | `lp(16 bytes)` | `hello.nodeInstance` |
| 9 | hub instance | `lp(16 bytes)` | `challenge.hubInstance` |
| 10 | boot id | `lp(bootId)` | `hello.bootId` |
| 11 | stream id | `lp(16 bytes)` | `hello.streamId` |
| 12 | generation | `u32be(generation)` | `hello.generation` |

Why it cannot be replayed or reflected:

- **Replay.** Each side contributes a fresh 32-byte nonce from a CSPRNG and only accepts a proof over its own nonce.
  A recorded `nodeProof` is useless against a new `hubNonce`; a recorded `hubProof` is useless against a new
  `nodeNonce`.
- **Reflection.** The role label is part of the MAC input, so a `hubProof` is never a valid `nodeProof` (an attacker
  posing as a node cannot have the hub compute the node's proof for it, and vice versa).
- **Cross-protocol and downgrade.** The domain string separates these MACs from any other use of `K`; both
  advertised versions, both instance ids and the stream position are bound, so a party in the middle cannot alter
  them without breaking both proofs.
- Proofs are compared in constant time.

**Test vector** (also in `crates/qarig-protocol/tests/auth_vector.rs`, computed independently):

| Input | Value |
|---|---|
| token | `qnode1.0123456789abcdef.000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` |
| versions | node 1.0, hub 1.0 |
| node nonce / hub nonce | 32 × `0x11` / 32 × `0x22` |
| node / hub instance | `00000000-0000-4000-8000-000000000001` / `…0002` |
| boot id | `7f3c2a10-5b9e-4d21-9c4e-2a1b3c4d5e6f` |
| stream id, generation | `00000000-0000-4000-8000-000000000003`, 7 |

| Output | Value |
|---|---|
| `K` | `2eaf673ed58eaffa6c9237b836e3bc91b3cbc1e8beea62941a627933e35337e7` |
| `T(hub)` (233 bytes) | `000000127161726967206e6f646520617574682076310000000368756200000010303132333435363738396162636465660001000000010000000000201111111111111111111111111111111111111111111111111111111111111111000000202222222222222222222222222222222222222222222222222222222222222222000000100000000000004000800000000000000100000010000000000000400080000000000000020000002437663363326131302d356239652d346432312d396334652d326131623363346435653666000000100000000000004000800000000000000300000007` |
| `hubProof` | `49ae77e57174c86e7cc2f2e0c72e838ce703e56bfdb69d8e6de66ae58cb890d0` |
| `nodeProof` | `b848e0f9c13450b55668382eb451dd8f9fa8f33b5a41a16eea76114640909694` |

## 5. Versions

- `PROTOCOL_VERSION` is `{major, minor}`. Minor versions only add (optional fields, frame types, event kinds, enum
  values). A major version may change commands and events incompatibly.
- The node sends its highest version in `hello`, the hub its own in `challenge`. If the majors match, the negotiated
  version is the lower minor and `welcome.protocol` carries it. If they differ, `welcome.protocol` is `null`.
- **Stable core.** `hello`, `challenge`, `authenticate`, `welcome`, `rejected`, the transcript, `event_batch` with its
  envelopes, and `ack` only ever change additively. Their enumerations (`RejectCode`, `PauseReason`) have an `unknown`
  value for receivers, which senders never send. A node with a different major version can therefore still
  authenticate and upload its backlog; it gets `acceptsNewWork: false` with `pausedReason: incompatible_version` and
  no commands. The hub stores all its events as raw JSON without applying them (§6.4). A node treats any pause
  reason it does not know as "paused" and keeps uploading.

### 5.1 What 1.1 adds

Version 1.1 (M1b) adds, all optional for receivers of 1.0:

| Where | Addition |
|---|---|
| `welcome` | `accountHmacKey` is sent (§4) |
| `node_info` | per runtime `capabilities {skills, telemetry, structuredVerdict}`; in the policy, `mcpCommands` entries may be arrays (a command and a required argument prefix), and `mcpUrls`, `mcpSecrets` (§8.1) |
| `collect` | the item `otel` (§8.2) |
| events | `session_info` and `usage_summary` (lifecycle); the `otel` event's content (`signal`, `records`, `truncated`; a placeholder in 1.0); `job_started.quotaStart`, `job_finished.quotaEnd`, `step.parentCallId`, `usage.record.requestIdDerived`, `rate_limit.snapshot.status` (§8.3) |

Each side keeps the other from seeing what the negotiated version does not define:

- The hub sends `accountHmacKey` and the `otel` collect item only when the negotiated version is 1.1 or later.
- A node of 1.0 reports no runtime `capabilities`, so the hub offers it no job whose agent has skills (`start_job`
  with `bundles`); with no other node such a dispatch fails with `unsatisfiable_requirements` (requirement `skills`).
- The node commits `session_info`, `usage_summary` and `otel` events only while the version it negotiated last is 1.1
  or later (before its first connection it commits them). Events already in the outbox are sent as they were
  committed (§6.4): a hub of 1.0 stores the new kinds as raw JSON.
- `authenticate` reaches the hub before the version is negotiated, but after `challenge` told the node the hub's
  version: the node sends `mcpCommands` array entries only when the version it negotiates with that hub is 1.1 or
  later, and leaves them out otherwise (such a hub then believes the commands are not allowed, which is the safe
  side). Optional fields need no such care: receivers ignore unknown fields.

### 5.2 What 1.2 adds

Version 1.2 (M2) adds, all optional for receivers of 1.1:

| Where | Addition |
|---|---|
| `node_info` | `repos [{name}]`, `userPlugins` (§8.1) |
| `start_job` | the workspace `git_worktree` as defined now (`repo` is a registered name, `ref` optional; the form of 1.1, with a path or URL and a `branch`, was never implemented) and the new workspace `repository` (§8.2); in the definition snapshot `userPlugins`, left out when `false`, so other definitions keep their hash (§1.1) |
| `start_job`, `running` in `authenticate` and `heartbeat` | `jobKey`, the job's random identity: the node keeps it with the launch and reports it with the attempt (§7.2) |
| `authenticate` | `foreignLeaseEpoch` (§3) |
| `job_rejected` | the reason `repo_unavailable` (§7.3) |
| `job_started` | `commit` (§8.3) |
| `rate_limit`, `heartbeat.rateLimits`, `quotaStart`, `quotaEnd` | in the snapshot `credits {hasCredits, unlimited}`, `spendLimitReached`, `main` (§8.3) |

- A node of 1.1 reports no `repos` and no `userPlugins`, so the hub offers it no job whose workspace names a
  repository and none whose definition sets `userPlugins` (which it would ignore, running the agent without its
  plugins). With no other node such a dispatch fails with `unsatisfiable_requirements` (requirement `repo` or
  `user_plugins`).
- A 1.2 node's snapshots are complete: it merges what an agent reports sparsely into what it knows of the window and the
  account before it sends them. For Codex, `limitId` is `primary` or `secondary` (`<limit>/primary` for a limit of its
  own), `spend` for the account's spending limit, and `account` when Codex reports credits without any window.
- A hub of 1.1 reads `repo_unavailable` as an unknown, hence lasting reason, so a node sends it `capacity` instead,
  which is temporary too; `detail` says what happened.

### 5.3 What 1.3 adds

Version 1.3 ([ADR 0027](adr/0027-checks-and-evidence.md)) adds checks, all optional for receivers of 1.2:

| Where | What |
|---|---|
| `node_info` | `checks`: whether agents on the node can report results. The hub gives a job with checks only to such a node (`unsatisfiable_requirements`, `checks`) |
| `start_job` | `checks`: `[{id, title}]`, at most 200, left out when empty |
| `check_result` | a new event (§8.3) |
| `job_finished` | `checks`: `[{id, status, baseline}]`, where each check stood at the end, `not_tested` for one without a result; left out when empty. When the agent completed its work, `verdict` follows from them |
| `collect` | the item `files`: the evidence that has not arrived, uploaded as `file` artifacts |

### 5.4 What 1.4 adds

Version 1.4 ([ADR 0028](adr/0028-questions-messages-and-continuing.md)) adds talking to agents and continuing jobs, all optional
for receivers of 1.3:

| Where | What |
|---|---|
| `node_info` | `continues`: whether the node can go on from an earlier job. The hub gives such a job only to such a node (`unsatisfiable_requirements`, `continue`) |
| `start_job` | `questionWaitS`: how long the agent may wait for an answer; left out: it cannot ask. `continues`: `{job, attempt, leaseEpoch, jobKey, newSession, ref, usage}`, the ended attempt whose directory, and unless `newSession` whose session, the job goes on with; `usage` are the tokens that session had used |
| `message` | a new command (§8.2), sent to nodes of 1.4 only |
| `question`, `question_answered`, `message_result` | new events (§8.3) |

A node that cannot record a `message` (a full disk) closes the connection, so that the sender hears that it failed.
A `message` is never sent again. The node records its id in the transaction that commits `message_result {state: received}` and
ignores an id it knows. When a node has connected again and the hub has applied its backlog, a message without any
`message_result` has failed.

For a job that continues, the node looks up `leaseEpoch` in its launch records. It rejects the attempt with `capacity` while the earlier
one has not ended, processes of it may still run, or another job works in its worktree; with `workspace_unavailable` when it has no
record of it, the worktree or the session is gone, or `ref` is given and files git knows are changed.

### 5.5 What 1.5 adds

Version 1.5 ([ADR 0029](adr/0029-local-code-and-files.md)) adds code and files of the dispatching machine, optional for receivers of 1.4:

| Where | What |
|---|---|
| `node_info` | `files`: whether the node takes them. The hub gives such a job only to such a node (`unsatisfiable_requirements`, `files`) |
| `start_job` | `code`: `{commit, base, requires, bundle}`, what to check out instead of a `ref`, also in the worktree of an earlier job. `files`: `[{name, sha256, size, directory, executable}]`. Both only with a `git_worktree` workspace |

- `code.bundle` is a git bundle that holds `commit` as `refs/qarig/snapshot` and builds on the commits `requires`. The node gets those from
  the remote (`workspace_unavailable` when it does not have them), fetches from the bundle into a ref below `refs/qarig/local/` in the registered
  repository, and refuses a bundle that holds another commit (`invalid_request`). It deletes the refs with the worktree.
- Each file goes to `.qarig/files/<name>` in the worktree, replacing one of that name. A directory comes as an archive under the rules for skill
  bundles (§9), without the need for a `SKILL.md`; its entries' modes say which files are programs. A `name` is one plain path component (§9).
- The node downloads them while it prepares the attempt, goes on with `Range` where a connection broke, and checks size and digest. What the hub does
  not have any more is `invalid_request`, too little room on the disk `disk_full`.

### 5.6 What 1.6 adds

Version 1.6 ([ADR 0031](adr/0031-models-and-fewer-calls.md)) adds what models a node's agents can use, optional for receivers of 1.5:

| Where | What |
|---|---|
| `node_info`, `probe_result` | per runtime `models`: `[{id, efforts, defaultEffort}]`, without hidden ones, left out when the node does not know them; `automaticModel`: the model of a job whose definition names none, left out when the CLI's own setting decides |

A definition in `start_job` without `model` leaves the choice to the node, which makes it while it prepares the attempt; the
model a session runs with is in `session_info`. The hub takes a node without `models` for one that may have any.

### 5.7 What 1.7 adds

Version 1.7 ([ADR 0032](adr/0032-waiting-for-a-person.md)), optional for receivers of 1.6:

| Where | What |
|---|---|
| `heartbeat.resources`, `probe_result.resources` | `locked`: the resource is the machine's desktop and `busy` because its screen is locked or another user's desktop is shown. Left out when `false` |

A node sends a heartbeat at once when that changes, and `node_info` when an agent was installed or logged in to since.

### 5.8 What 1.8 adds

Version 1.8 ([ADR 0033](adr/0033-commands-without-an-agent.md)), optional for receivers of 1.7:

| Where | What |
|---|---|
| `node_info` | `commands`: whether the node runs commands without an agent. The hub gives them only to such a node (`unsatisfiable_requirements`, `commands`) |
| `start_job` | a definition with the runtime `command`, whose `prompt` is the program and its arguments as a JSON array of strings |

## 6. Node → hub: the outbox

### 6.1 Streams, generations, sequence numbers

- Only one node program uses a data directory at a time: it holds an operating system file lock (`node.lock`) for its
  whole life and exits if it cannot take it. Only the lock holder recovers attempts left over from a crash.
- The node commits every event to a local SQLite outbox (WAL, `synchronous=FULL`) **before** sending it, in batches of
  up to 128 events or every 100 ms.
- **Stream** (`streamId`, UUID): created with the outbox. Sequence numbers (`seq`) are assigned in commit order,
  start at 1, strictly increase and are never reused within a stream.
- **Generation** (`generation`, u32): incremented in the outbox every time the node program starts. It tells stale
  connections of one stream apart: the hub keeps the highest generation per stream and, after authentication, rejects
  lower ones with `stale_generation`. It does not keep a second process off the data directory; the lock does.
- The hub inserts with `UNIQUE(node, stream_id, seq)`; duplicates are ignored, so resending is always safe. It stores a
  content hash with each event; a resent event whose hash differs means the node reused sequence numbers and is
  handled like a restored outbox (§7.1).

### 6.2 Sending and acknowledging

- `event_batch {streamId, generation, events: [{seq, nodeTime, bootId, movedFrom, event}]}` carries at most 128
  envelopes, and its encoded frame at most 1 MiB: batches are filled by size too. Events within a batch and across
  batches may be out of `seq` order: lifecycle events are sent before older telemetry and output (§6.3). One
  exception keeps a finished job complete: a `job_finished` (and the lifecycle events after it) waits until every
  earlier event of the same job has been sent on the connection, because the hub finishes the job and wakes waiters
  when it applies `job_finished`, and its final message and token totals come from those earlier events.
- After committing (state, events and progress in one transaction), the hub sends
  `ack {streamId, generation, uptoSeq}`: **every** event of the stream with `seq <= uptoSeq` is committed (or recorded
  as lost, §7.1). It is cumulative: the hub acknowledges up to the highest sequence number below which it has no gaps.
  Events received beyond a gap are kept and deduplicated when resent; a gap above the node's reported `ackedSeq` is an
  event still in flight and is only waited for.
- The node ignores acks for another stream or generation, and deletes acknowledged rows in chunks of at most 1,000.
  Its acknowledgement position (one below the smallest `seq` still in the outbox) is what it reports as
  `authenticate.ackedSeq`.
- `movedFrom {streamId, seq}` is set on events the node moved from an earlier stream (§7.1); the hub ignores a moved
  event it already has under its original position.
- Events about an attempt sent by a node the attempt is not assigned to (matched by job, attempt and lease epoch) are
  stored for audit but change no state.

### 6.3 Priorities, sizes and backlog limits

| Class | Event kinds | Send order | Under backlog pressure |
|---|---|---|---|
| lifecycle | `job_accepted`, `job_rejected`, `job_started`, `artifact`, `job_finished`, `dropped`, `session_info`, `usage_summary` | first | never dropped |
| telemetry | `usage`, `usage_totals`, `rate_limit`, `otel`, `notice` | second | replaced by `dropped` markers first |
| output | `step`, `turn_ended` (and unknown kinds) | last | text cut to a summary next (`truncated: true`) |

A dropped event keeps its `seq`: the node rewrites the row as `dropped {originalKind, originalBytes, job, attempt,
leaseEpoch}`, so the stream never has gaps the hub would wait for. Only rows the node has not sent yet are rewritten (or
cut): a sent row may already be in the hub, which would read a resent row with other content as a restored outbox
(§6.1). Raw output is archived separately, so steps and usage can be rebuilt with `qarig reprocess`. The backlog
limit and the disk watermark are `[node] max_outbox_bytes` and `min_free_disk_bytes` in `node.toml`.

No event is larger than 256 KiB serialised (§10). The node enforces it when it writes the outbox: output text is cut;
a telemetry event that is still too large is written as `dropped`; lifecycle events cannot exceed it, because their
free text (verdict summary, `error`, `detail`, `message`) is cut to 8 KiB per field and the event marked
`truncated`; `session_info.envFingerprintJson` is left out above 64 KiB (the event is then marked `truncated`).
Before writing, the node masks known secret values in every string and key of the event.

### 6.4 Events the hub cannot read or apply

- An event whose `kind` the hub does not know is stored and archived as raw JSON, never rejected, and acknowledged
  like any other.
- An event whose `kind` is known but which does not match its schema (for example an enum value from a later version,
  since the outbox keeps events as they were committed) is stored unapplied with its raw JSON and the error, and
  acknowledged. So is an event that violates a database constraint when the hub applies it: the hub applies each event
  in its own savepoint, so a failure rolls back that event only. Neither ever makes the hub close the connection; the
  hub raises a notice instead.
- A `job_finished` that could not be applied but whose `job`, `attempt` and `leaseEpoch` can be read ends the attempt
  as `infra_error` (the error names the problem), which releases its lease and wakes waiters; otherwise the attempt
  ends through reconciliation (§7.2: once acknowledged, the node stops reporting it, and `running | nothing` makes it
  `lost`). `qarig reprocess` can apply stored events again after an upgrade.
- When the protocol majors differ, the hub stores every event raw and applies none.

## 7. Reconciliation

The hub owns intent and history (assignments, leases, stop requests). The node owns execution facts (whether a process
runs, resource occupancy, how it ended). **On disagreement, execution facts win** until the hub has decided the end of
a job: once a job ended (for example `lost` because its node stayed offline beyond `[hub] lost_after_s`) and its
waiters were woken, its outcome stays, and a later report from the node is recorded on the attempt only. Hub commands
are never queued or replayed; on a new connection the hub re-sends what differs from its desired state. Within one
connection the WebSocket delivers every command, in the order the hub committed them (a `stop_job` never overtakes the
`start_job` of its attempt), so nothing is re-sent because of a heartbeat.

### 7.1 On every connection

After authentication, in this order:

| Situation | Rule |
|---|---|
| `authenticate.ackedSeq` > the hub's `acked_seq` for the stream | The node already deleted `(hub acked_seq, ackedSeq]` because a hub acknowledged them, so this hub lost them: it records the range in `node_stream_gaps`, raises its ack to `ackedSeq`, and has lost state (below). This is the only rule that records lost events. |
| `authenticate.highestLeaseEpoch` or `highestJobId` above what the hub has assigned | The hub has lost state (below). Values above 2^53 - 1, there or in `running`, are refused with `protocol_error`: raising the hub's counters to them would make them overflow. |
| The hub has lost state | It raises its job id and lease epoch counters above every value nodes report, replaces its instance id with a new one, records when and the restore cutoff (below), and pauses new work on this node (`reconciling`) until its view matches the attempts the node reports. Until it has reconciled with every node it assigns no new work to any (below). |
| the hub has received a higher `seq` on this stream than `authenticate.highestSeq` | The node's outbox was restored or copied: `rejected stale_stream`. The node starts a new stream (new `streamId`, generation 1), moves its unsent events to it with new sequence numbers and `movedFrom` set, and reconnects. The same applies when a resent event's content differs from what the hub stored. |
| `rejected stale_generation` (after authentication) | Another process already spoke for this stream with a higher generation. Since the data directory is locked, that was an earlier run of this node program; the node starts a new stream as above and reconnects. |
| `welcome.lastAckedSeq` (at least `ackedSeq`) is below the node's highest seq | the node treats it as an `ack` (deletes the rows up to it), resends every event after it, then continues |
| `welcome.lastAckedSeq` is `null` | the hub has nothing from this stream: the node sends its whole outbox |
| `hubInstance` differs from the one the node last saw (new hub data directory, or the hub found it lost state) | the node keeps everything and resends from `lastAckedSeq`; the hub pauses new work on this node (`reconciling`) until its view matches the reported attempts (and on every node when the hub has lost state, as above) |
| `nodeInstance` differs from the one the hub knows | the hub pauses new work on this node (`reconciling`); attempts it believed running on the old instance become `lost` once the new instance reports it does not run them |

**Lost state pauses new work on every node** ([ADR 0022](adr/0022-m1a-review-decisions.md),
[ADR 0024](adr/0024-m1b-hub-hardening.md), [ADR 0025](adr/0025-m2-multiple-machines.md)). After a restore from a backup
any node may still run jobs that are queued in the hub's records, or have run them and forgotten them; another node
given such a job would run it a second time. So the hub keeps a set of nodes to reconcile with in its database
(`hub_meta.reconcile_pending`, [data model §3.5](data-model.md#35-nodes-and-operations)): the node that showed the loss
and every other enabled node it has not reconciled with since it started, written in the transaction that records the
loss. It assigns no new work to any node while the set is not empty; a restarted hub reads the set and keeps pausing. The API shows it: every node has `acceptsNewWork: false` and `pausedReason: reconciling`, and the board
snapshot's `hubPaused` names the nodes the hub waits for (api.md §5). `welcome` and `config` still carry only each
node's own pause; the hub simply sends no `start_job`. A node leaves the set when:

- the hub has reconciled with it: its backlog is applied and the attempts it reports are compared (§7.2), on this or a
  later connection. If the database fails meanwhile, the hub tries again at the node's next heartbeat. A node of an
  incompatible version is not reconciled (§5), so it leaves the set only as below;
- it stayed offline beyond `[hub] lost_after_s` (counted from the hub's start at the earliest, and only while the hub
  runs: not while its machine sleeps, since no node can come back then) and its live attempts
  ended as `lost`. These include the attempts it
  reported in the `authenticate` that showed the loss: the set keeps them with the node's `highestLeaseEpoch`, and the
  hub records them under the adoption rules (§7.2) before it ends the node's attempts, so their jobs, queued in the
  restored records, end as `lost` too instead of going to another node while the node may still run them. For this,
  the requirements are checked against the node's latest `node_info` whether or not the node is enabled now and
  without labels: an operator may have disabled the node or moved a label since it took the job, and neither stops
  it from running the job. Jobs that end `lost` are not assigned again; without this, one node that never returns
  would stop all work.

**Jobs from before the restore are not run again.** The hub records a cutoff (`hub_meta.restore_cutoff_job`): the
highest job id in use when it started. A later loss only raises it, and a node in the set that shows the loss does not
change it: that is the loss already recorded, also when the hub was restarted since. For jobs up to the cutoff the
records do not tell whether they ran since the backup, for later ones they do.

A job that ran since ran on a node that shows the loss itself, because the hub acknowledged what the node reported about
it, or on one that is not there to show it. So the hub keeps the nodes that **may have run jobs**
(`hub_meta.restore_may_have_run`): those that showed the loss, came back with a new instance during the wait, or were
given up while it waited. With `--after-restore` the loss is certain and it is every node. A single node's claim
therefore ends only jobs that this node could have run:

- While the set is not empty, an attempt of a job up to the cutoff that the hub has as live on such a node, and that the
  node does not report on a new connection, ends as `lost`; `start_job` is not sent again for it. The node may have
  rejected it since the backup, and another node run the job.
- When the last node leaves the set, every job up to the cutoff that is still queued and that one of these nodes could
  run ends as `lost`, in the same transaction. A node could run a job if it met the requirements of §7.2, without labels,
  by anything it reported to offer since the job was dispatched, or if it never reported anything. The error says why;
  the dispatcher decides whether to dispatch it again.
- The hub may give out a job id again that was in use between the backup and the restore. The attempt a node reports
  under it belongs to the old job, which its key tells (§7.2).

A node that was away longer than `lost_after_s` and shows the loss after the hub was restarted once more raises the
cutoff to the jobs of that start: what is still queued from before it and this node could run then ends as `lost` too.

**`qarig up --after-restore`** does all this at the start, before any node can connect: it records the cutoff, puts
every enabled node into the set, and skips 100,000 job ids and lease epochs, so that new ones never meet those given out
between the backup and the restore. Without it the hub learns of the restore only when a node shows the loss, and a node
that shows none can connect first and be given a job that another one ran. Whoever restores a backup therefore starts
the hub once with it.

### 7.2 Running attempts

The node reports its attempts in `authenticate.running` and in every heartbeat (`{job, attempt, leaseEpoch, phase,
process, sessionId, stopRequested}`), from the moment it receives `start_job` (phase `preparing`) until the hub
acknowledged their `job_finished`. The hub compares them only with the attempts it assigned to **this** node, matching
job, attempt and lease epoch, and only after the node's backlog is drained (so that `job_finished` events in the
backlog are applied first).

| Hub believes | Node reports | Action |
|---|---|---|
| assigned (no `job_accepted` yet) | nothing, on a new connection | re-send `start_job` (same attempt and epoch); while the hub reconciles after a restore and the job is from before it, the attempt is `lost` instead (§7.1) |
| assigned (no `job_accepted` yet) | nothing, on the same connection | none: `start_job` is in flight or the node is about to report `preparing` |
| assigned or running | the attempt | none; the hub adopts the node's phase |
| running, or launching | nothing, no `job_finished` | the attempt is `lost` (the node would have reported its end) |
| stopping, and the node never sent `job_accepted` | nothing (connected, backlog in) | the job finishes as `stopped`; its lease is released and the stop request's effect is `stopped`. A `job_accepted` or `job_started` that arrives later is handled by the "finished" row. |
| stopping, after `job_accepted`, no `job_finished` | nothing | the attempt is `lost` |
| any live phase | the node stays offline beyond `lost_after_s` | the attempt is `lost`, also when stopping and never accepted: the node may have accepted it while it was unreachable |
| stopping | the attempt, `stopRequested: false` | re-send `stop_job` |
| finished, or the attempt was superseded | the attempt | send `stop_job` with reason `lease_revoked`; the end is recorded but changes no state |
| nothing | an attempt of a job that exists, is unfinished and has no other live attempt, with all of the conditions below | adopt it: record the attempt (its number and epoch as reported), raise the job's attempt count and the counters above them; the job takes the reported phase. This happens after a restore from a backup in which the job was still queued. |
| nothing | any other attempt the hub does not know | send `stop_job` (`lease_revoked`) |

Besides the row above, the hub adopts an attempt it does not know only when all of these hold; otherwise it revokes it
([ADR 0022](adr/0022-m1a-review-decisions.md), [ADR 0024](adr/0024-m1b-hub-hardening.md)):

- **A sign that the hub lost state**: this connection's `authenticate` showed lost state or a changed node instance
  (§7.1); or the node showed lost state at an earlier connection and is still among the nodes the hub waits to
  reconcile with (§7.1), as when it reconnects before its backlog was in and its new `authenticate` shows nothing new;
  or this node rejected the job with `stale_epoch` (§7.3) and the hub has not reconciled with it since.
- **The node meets the job's lasting requirements**, by the check the scheduler uses to choose nodes for the job
  (runtime, resources present, platform, labels, permissions, MCP commands, URLs and secrets, skills, workspace roots,
  from the node's latest `node_info`), without what changes from moment to moment (free capacity, busy or leased
  resources). For a node that is gone (§7.1) the check leaves out labels and whether the node is enabled.
- **It is an attempt of this job**: the `jobKey` the node reports with it equals the job's. Every job gets 128 random
  bits when it is dispatched, `start_job` carries them, and only the nodes that got the job know them; the API does not
  show them. The job id alone does not tell: a hub restored from a backup gives the same ids out again. An attempt
  without a key (a node of 1.1, or launched before its upgrade) is adopted only if the job is not newer than the last
  restore: its id is not above the restore cutoff (§7.1), if there is one.
- **The attempt's lease epoch is not above the `highestLeaseEpoch`** of this connection's `authenticate`, or of the
  `authenticate` that showed the loss while the hub waits to reconcile with the node.

Without them a node, or an agent that reads its node's token (architecture §10), could take over any queued job by
reporting it in a heartbeat, also one whose requirements that node does not meet, and then report events for it.

Events need no key: they apply only to an attempt the hub has for this node with the same lease epoch, job and attempt
number, and that names one attempt also after a restore. The hub gives a node an epoch only while it is connected, that
is after `authenticate` raised the counter above every epoch in the node's records; so what the hub has under an epoch is
either the assignment the node knows, from before the backup, or an attempt it adopted by its key. Likewise a node that
gets a `start_job` with an epoch it knows, but with another key, does not take it for the attempt it ran.

### 7.3 Commands, phases and rejections

- Every job command (`start_job`, `stop_job`, `collect`) carries `job`, `attempt` and `leaseEpoch`. A node rejects
  `start_job` with `stale_epoch` when it knows a higher epoch for the job, and ignores `stop_job` and `collect` for
  attempts it does not know at all or for another epoch.
- **Phases on the node**: `preparing` (from `start_job`: re-probe resources, fetch bundles, prepare the working
  directory, compute the launch plan, resolve secrets; nothing runs) → `launching` (committed in one transaction with
  `job_accepted`) → `running` (`job_started`) → `stopping` → `ended`. `job_rejected` is only possible while preparing;
  after `job_accepted` only `job_started` and `job_finished` follow. A failure after `job_accepted` but before the
  process starts ends the attempt with `job_finished` (`infra_error`, `exit.end = not_started`).
- **At most once per attempt.** Before spawning, the node commits `launching(job, attempt, leaseEpoch)`; after
  spawning it records the process id and start time. Every agent process carries the attempt's marker
  (`QARIG_ATTEMPT=<node instance>-<lease epoch>`) in its environment. After a crash, an attempt found in
  `launching`, `running` or `stopping` is ended (its recorded process tree killed; without a recorded pid, the
  processes carrying its marker) and reported `lost` once its process tree is confirmed gone. Nothing is retried
  automatically; a retry is a new attempt with a new epoch.
- **Repeated `start_job`** (same job, attempt and epoch): while the attempt is preparing or runs, and while the hub has not
  acknowledged its `job_rejected`, the node ignores it;
  once it ended, the node sends its `job_finished` again with a new sequence number. It never starts an attempt twice.
- **`stop_job` while preparing**: the node cancels the preparation and sends `job_finished` with outcome `stopped`
  and `exit.end = not_started` (never `job_rejected`, which would requeue the job).
- **Rejections** are handled by reason:

  | Reason | Hub |
  |---|---|
  | `resource_busy`, `capacity`, `draining`, `disk_full`, `repo_unavailable` (1.2) | temporary: back to the queue (`waitingFor.reason = rejected`); not offered to this node again until its next heartbeat or probe result. From the second such rejection of the job by this node in a row, the job also waits before it is offered to this node again: 15 s after the second, doubling with each further one, at most 10 minutes, counted from the latest rejection; heartbeats during the wait do not end it. A rejection by this node for another reason, or an attempt it accepts, starts the count again; rejections by other nodes do not count. Otherwise a node whose disk stays above its watermark, or whose device its owner keeps using, would get the job back and reject it at every heartbeat |
  | `resource_missing`, `runtime_unavailable`, `runtime_not_logged_in`, `policy_denied`, `unsupported_option`, `workspace_unavailable`, `invalid_request`, and reasons it does not know | lasting for this node: back to the queue, but not offered to this node again until its `node_info` changes; when no eligible node remains, the job finishes as `infra_error` with the error `<reason>: <detail>` |
  | `stale_epoch` | the hub's view is older than the node's (the node ran a later attempt of the job, which the hub lost, for example after a restore): no requeue. The job waits (`waitingFor.reason = rejected`) and is offered to no node, not even another one, until the hub has reconciled with the rejecting node (§7.2, at its next heartbeat or connection). A later attempt the node still runs is then adopted (under the conditions of §7.2); otherwise the job is assigned again with a new attempt and epoch |

- **Ending a process tree.** `job_finished` is sent once the process tree is confirmed gone. If the node cannot end it
  by its deadline (a process stuck in the kernel, a group member it may not signal), it still sends `job_finished`,
  with `treeGone: false`; the hub records the outcome as usual and raises a warning, and the node keeps reporting the
  attempt's resources as `busy` until the remaining processes are gone. On Unix, Codex's commands always run in a
  process group or session of their own; they are found by the attempt marker in their environment, and only a
  process that drops it is not tracked; cgroups on Linux are a later option.

## 8. Frames

### 8.1 Node → hub

| `type` | Queued? | Content |
|---|---|---|
| `hello` | no | §4 |
| `authenticate` | no | §4 |
| `heartbeat` | latest only | `nodeTime`, `bootId`, `running`, `resources` (state `free`/`held`/`busy`/`missing`/`unknown`, `heldBy`), `freeDiskBytes`, `rateLimits`, `outbox` statistics, `draining`. Sent every `heartbeatIntervalS`; the hub estimates clock skew from it. Heartbeats run no probe commands: a resource that has a probe is `unknown` unless an attempt holds it (`held`) or processes of an ended attempt still run (`busy`). |
| `node_info` | latest only | OS, interactive session, detected runtimes (each with `capabilities {skills, telemetry, structuredVerdict}` from 1.1; missing or `false` means not supported, so a node of 1.0 supports none), resources, labels, `maxParallel`, the node's policy (allowed runtimes, maximum permissions, inline definitions, `mcpCommands`, `workspaceRoots`, and from 1.1 `mcpUrls` and `mcpSecrets`), and from 1.2 `repos` and `userPlugins`. An `mcpCommands` entry is a command, allowed with any arguments, or (from 1.1) an array of a command and the argument prefix every allowed invocation starts with (§5.1). `mcpUrls` are prefixes of the URLs of streamable HTTP MCP servers the node allows, compared after parsing: scheme, user, host and port equal, and the path equal to the prefix's or continuing it after a `/`. `mcpSecrets` are the `${node:NAME}` names MCP servers may refer to in `env` and `headers`. Both are empty unless the owner lists entries, and missing (a node of 1.0) means none. `repos` are the names of the repositories registered in `node.toml` (`[repos.<name>]`), never their paths; the same name on several nodes means the same repository. The checkout of each and the node's `worktree_root` are listed in `workspaceRoots` like any other root, so a directory workspace may lie in them (for example an earlier job's worktree) and the hub needs no path rule of its own for them. `userPlugins` says that the owner allows agents that use the machine's own Codex plugins (`[policy] allow_user_plugins`) |
| `event_batch` | from the outbox | §6 |
| `probe_result` | latest only | the answer to `probe`, which the hub does not send yet. The hub keeps a `free`, `busy` or `missing` without `heldBy` from it until the node's second heartbeat after it: the first one's `unknown` for that resource does not replace it, since heartbeats run no probe commands. Any other state a heartbeat reports replaces it at once. |

### 8.2 Hub → node

| `type` | Content | Node answers with |
|---|---|---|
| `challenge`, `welcome`, `rejected` | §4 | |
| `ack` | §6.2 | |
| `start_job` | `job`, `task`, `attempt`, `leaseEpoch`, `agent` (the immutable definition snapshot with its hash, §1.1; secrets stay `${node:NAME}`), `workspace` (`directory`, or from 1.2 `git_worktree` or `repository`, below), `prompt` (≤ 512 KiB, passed on stdin), `bundles` (blob refs to fetch first), `resources`, `timeoutS`. The encoded frame is at most 1 MiB; the hub refuses a dispatch that would exceed it. | `job_accepted` or `job_rejected`, then `job_started`, steps, `job_finished` |
| `stop_job` | `job`, `attempt`, `leaseEpoch`, `reason` (`requested`, `timeout`, `lease_revoked`), `graceS` | `job_finished` |
| `collect` | `job`, `attempt`, `leaseEpoch`, `items` (`raw_output`, `transcript`, and from 1.1 `otel`: the raw requests the node's telemetry receiver archived, uploaded once the attempt's endpoint is closed, as `otlp.bin` in the format of [data model §3.2](data-model.md#32-what-happened-inside-an-attempt)). The hub sends `collect {raw_output, transcript, otel}` (the items the negotiated version defines) when it applies the `job_finished` of an attempt whose process started (`exit.end` other than `not_started`), and again on every new connection and every hour, while it has room for files, for the node's attempts that ended in the last 14 days, with the items whose artifact has not arrived (per item the newest 100 such attempts, so attempts that never get one, such as those without telemetry, do not keep a recent one from being asked again; `transcript` only for attempts with a session). The node carries out a `collect` for an attempt whose collection is in progress after it, ignores one for an attempt whose job directory it has removed, uploads nothing for an item it has nothing for, and skips an item it does not know (one of a later version, read as `unknown`) while it still uploads the others. For `transcript` it also sends the per-request usage the runtime reads from the uploaded files (Codex: the rollout's `token_usage_record` lines, source `codex_rollout`), as `usage` events and one `usage_summary` per source, before the `artifact` events; this includes attempts that ended before the node read transcripts. | uploads, `usage` and `usage_summary` for transcripts, then `artifact` events |
| `message` | 1.4. `job`, `attempt`, `leaseEpoch`, `message` (a UUID), `question` (the question it answers; `null`: a message of the sender's own accord), `text` (≤ 32 KiB) | `message_result` events, and `question_answered` for an answer |
| `probe` | `probeId`, `resources` (empty = all), `runtimes` | `probe_result` |
| `config` | `acceptsNewWork`, `pausedReason`, `heartbeatIntervalS` | |

Workspaces:

| `kind` | Fields | The agent runs in |
|---|---|---|
| `directory` | `path` | an existing directory on the node, under one of its `workspaceRoots` (§10) |
| `git_worktree` | `repo`, `ref` (optional) | a new worktree of the registered repository `repo`: the node fetches the repository, then checks `ref` (a branch of the remote, else a tag of it, else a commit id; `null`: the remote's default branch) out detached. A fetch that fails for now (network, credentials, a lock, a timeout) rejects the attempt with `repo_unavailable`; a `ref` that does not exist with `workspace_unavailable` |
| `repository` | `repo` | the registered checkout itself, as it is; nothing is fetched |

`repo` is a registered name (`[a-z0-9][a-z0-9._-]{0,63}`), never a path or a URL.

The node checks `start_job` against its policy using the snapshot's content only: runtime, permission level, workspace
(`workspace_roots`, §10), the user's plugins (`allow_user_plugins`), each MCP server's command with its arguments
(`mcp_commands`), URL (`mcp_urls`) and the secrets it refers to (`mcp_secrets`), all refused with `policy_denied` and a
detail naming the server and the list. Skills need a runtime that reports them (otherwise `unsupported_option`). The
runtime may refuse too: Claude Code refuses a `workspace-write` job with `policy_denied` when the settings it would load
let the job edit outside its workspace (architecture §4), and a `${` in an MCP server's command, arguments or URL with
`unsupported_option`. Because a hub holding `K` can send anything, the policy is what bounds it; the snapshot's `inline`
flag only matters for an honest hub.

### 8.3 Events (`event_batch` envelopes, tagged by `kind`)

Every event about an attempt carries `job`, `attempt` and `leaseEpoch` (optional on `rate_limit`, `otel`, `notice` and
`dropped`, which may not belong to one). Fields marked 1.1 are optional; receivers of 1.0 ignore them.

| `kind` | Class | Content |
|---|---|---|
| `job_accepted` | lifecycle | `job`, `attempt`, `leaseEpoch`; `launching` is committed |
| `job_rejected` | lifecycle | `reason`: `resource_busy`, `resource_missing`, `runtime_unavailable`, `runtime_not_logged_in`, `policy_denied`, `unsupported_option`, `stale_epoch`, `capacity`, `draining`, `workspace_unavailable`, `disk_full`, `invalid_request`, from 1.2 `repo_unavailable` (§7.3); `detail` (≤ 8 KiB), `truncated` |
| `job_started` | lifecycle | `sessionId`, `process {pid, startTime}`, `runtimeVersion`, `workingDirectory`, `transcriptPath`, `model`; 1.1: `quotaStart` (the latest `RateLimitSnapshot` the node holds of each window of the runtime's account); 1.2: `commit` (the full object id the node checked out for a `git_worktree` workspace) |
| `step` | output | `job`, `leaseEpoch`, `step {attempt, seq, nodeTime, source {offset, length} in protocol.ndjson, parserVersion, truncated, turnId, payload}`; payload kinds `thinking`, `message`, `tool_call`, `tool_result`, `file_change`, `plan`, `usage`, `error`, `lifecycle`; 1.1: `step.parentCallId` (the `callId` of the tool call that started the subagent the step belongs to) |
| `turn_ended` | output | `turnId`, `status` (`completed`, `interrupted`, `failed`, `quota_exhausted`), `error` (≤ 8 KiB), `truncated` |
| `usage` | telemetry | one record per API request: `source`, `requestId` (deduplication key with `source`), `modelRequested`, `modelServed`, `inputUncached`, `cacheRead`, `cacheWrite`, `output`, `reasoning`, `rawUsageJson` (≤ 16 KiB, otherwise `{"truncatedBytes": N}`); 1.1: `requestIdDerived` (`true` when the node built the id itself because the vendor gave none; left out when `false`) |
| `usage_totals` | telemetry | cumulative totals, for reconciliation only |
| `rate_limit` | telemetry | `limitId`, `plan`, `windowMinutes`, `used`/`limit` or `usedPercent`, `resetsAt`; 1.1: `status` (`allowed`, `allowed_warning`, `rejected`; values of later versions read as `unknown`); 1.2: `credits {hasCredits, unlimited}` (what the account can use beyond its plan), `spendLimitReached`, `main` (`true` for a window of the account's main limit, `false` for one of a limit of its own, for example of a single model). All are `null` when the vendor does not say |
| `otel` | telemetry | 1.1: `signal` (`logs`, `metrics`, `traces`), `records [{name, time, attributes, value, body}]` (`time` the record's own timestamp, `attributes` already filtered against the node's allow-list: account ids and e-mail addresses never leave the node, `value` a metric data point's number, `body` a small JSON value), `truncated`. One event holds some records of one export request; the node splits larger ones. In 1.0 a placeholder (`signal`, opaque `body`) that no node sent |
| `artifact` | lifecycle | `artifactKind` (`raw_output`, `transcript`, `otel`, `file`), `name` (a display name: one path component, never used as a file name), `sha256`, `size`, `mediaType` |
| `job_finished` | lifecycle | `outcome` as the node saw it, `verdict` report (summary ≤ 8 KiB), `exit {code, signal, end}`, `stopRequested`, `durationMs`, `error` (≤ 8 KiB), `treeGone`, `truncated`; 1.1: `quotaEnd` (as `quotaStart`, at the end). Releases the lease and wakes waiters. The hub decides the job's outcome; when a stop and a finish race, this report wins and the stop is recorded separately. |
| `notice` | telemetry | `level`, `code`, `message` (≤ 8 KiB), `job`, `attempt`, `leaseEpoch` (for example an unknown CLI version) |
| `dropped` | lifecycle | §6.3 |
| `session_info` | lifecycle | 1.1. What the node learnt about the attempt's agent session: `sessionId`, `cliVersion`, `model` (the model that serves the session), `billingMode` (`subscription`, `api`; values of later versions read as `unknown`), `accountHmac` (64 hex: `HMAC-SHA256(welcome.accountHmacKey, account id)`), `envFingerprint` (64 hex: `SHA-256("qarig env fingerprint v1" \|\| 0x00 \|\| canonical(envFingerprintJson))`, §1.1, computed over the whole object also when it is left out), `envFingerprintJson` (an object, ≤ 64 KiB serialised, otherwise left out and `truncated: true`), `activeMcp [{name, status}]`, `truncated`; all but `job`, `attempt`, `leaseEpoch` optional. Sent whenever the node learns something new, possibly several times per attempt: later non-null fields replace earlier ones. Two producers: the attempt's runtime, once its session reported itself (all fields but `accountHmac` when the agent gives no account id, with the environment fingerprint of [architecture §9.6](architecture.md#96-confounders)), and the telemetry receiver (`accountHmac`, below). Every `session_info` carries the attempt's session id once the node knows it. A separate event rather than fields of `job_started`, because Claude Code's `system/init` may arrive only after the first prompt and its account id only with telemetry |
| `usage_summary` | lifecycle | 1.1. `source` (a usage source), `records` (how many `usage` records of that source the node sent for the attempt), `dropped` (how many it had to drop): the source is complete for the attempt. Sent by the node for `codex_rollout` after it uploaded the attempt's rollout (`collect {transcript}`; the records read from it are committed just before, the `artifact` event just after) and for `otel` when it closes the attempt's telemetry endpoint, if the runtime reads usage from telemetry. Sent again, with the same records, when the hub asks for the transcript again. It overtakes the records (lifecycle before telemetry), so the hub waits until it holds `records` rows, counting `dropped` markers of `usage` events, before it reconciles ([data model §4](data-model.md#4-usage-one-row-per-api-request)) |
| `check_result` | lifecycle | 1.3. The agent reported a check: `report` (its number in the attempt, from 1; the highest of a check counts), `check` (id), `title` (only for a check the agent added), `status` (`passed`, `failed`, `blocked`, `not_tested`), `baseline` (for `failed`: `passed`, `failed` or `not_compared` in the version before the change), `observation` (≤ 4 KiB), `evidence` (≤ 20 entries `{name, description, sha256, size, mediaType}`), `commit` and `changedFiles` of the working directory. Committed together with the node's record of the files, before the agent gets its answer. The files follow as `artifact` events of kind `file`, also while the attempt runs |
| `question` | lifecycle | 1.4. The agent asked something: `question` (its number in the attempt, from 1), `text`, `tried` (≤ 32 KiB each). One is open at a time |
| `question_answered` | lifecycle | 1.4. The agent got the answer: `question`, `waitedMs`. The attempt's timeout is that much later. A question that is open when the attempt ends stays unanswered, without an event |
| `message_result` | lifecycle | 1.4. `message`, `state`: `received` (the node has it), then `delivered` (the agent has it), `failed` (it does not, and will not) or `unknown`; `detail` says why |

The node's telemetry receiver ([architecture §9.1](architecture.md#91-sources-and-keys)) produces `otel` events: one per
export request it accepted on an attempt's endpoint, split into several when it would exceed the event limit. A record
is a log record (`name` its `event.name` attribute, else its event name), a metric data point (`value` a gauge's or
sum's value, or a histogram's or summary's sum, with `{count, min, max}` or `{count}` as `body`) or a span (`time` its
start, `body` `{durationMs}`). `attributes` are the resource's and then the record's attributes that the runtime's
allow-list names ([data model §3.3](data-model.md#33-usage-quota-and-telemetry)), never `user.email`, `user.id`,
`user.account_id`, `user.account_uuid`, `organization.id` or `enduser.*`. Strings are cut to 4 KiB, a log record's body
is kept only where the runtime allows it and when it is at most 1 KiB, and a record that alone exceeds the event limit
loses its attributes and body; any of these marks the request's events `truncated`. The same records may give `usage`
events (source `otel`; where the agent gives no request id, the id is `<session id>:<position>` with
`requestIdDerived`) and one `session_info` with `accountHmac`, and `sessionId` if the node knows it, sent when the
endpoint closes, once every record arrived, if the node knows an account id and `welcome.accountHmacKey`. When the
records name different account ids (another local user may have sent some, architecture §10), the node sends no
`accountHmac` but a `notice` with code `telemetry_accounts_differ`. The endpoint closes 10 s after the attempt ended;
then the node sends `usage_summary {source: otel}` if the runtime reads usage from telemetry. These events may arrive after the attempt's `job_finished`.

### 8.4 Where the hub's columns come from

| Hub column (`qarig.db`) | Filled from | Version |
|---|---|---|
| `attempts.session_id`, `pid`, `process_start_time`, `runtime_version`, `working_directory`, `node_started_at_ms` | `job_started` | 1.0 |
| `sessions.transcript_path`, `sessions.model`, `sessions.cli_version` | `job_started` | 1.0 |
| `attempts.outcome` | the hub's decision (§7) | 1.0 |
| `attempts.node_outcome`, `verdict`, `verdict_summary`, `exit_*`, `process_end`, `error`, `stop_requested`, `duration_ms`, `tree_gone` | `job_finished` | 1.0 |
| `steps.*` | `step` | 1.0 |
| `turns.*`, `steps.turn` | `turn_ended`, `step.turnId` | 1.0 |
| `usage_requests.*`, `usage_totals.*` | `usage`, `usage_totals` (Codex rollout records from M1b); `role` from the record's source, the job's runtime and (1.1) `requestIdDerived`, then for Codex telemetry `role` and `matches` from reconciliation ([data model §4](data-model.md#4-usage-one-row-per-api-request)) | 1.0 |
| `attempts.usage_reconciled`, `attempts.usage_mismatch_json` | computed by the hub from the attempt's `usage`, `usage_totals`, `usage_summary`, `job_finished` and `dropped` markers of `usage` events, whenever one of them arrives | 1.1 |
| `rate_limits.*` | `rate_limit` | 1.0 |
| `rate_limits.status` | `rate_limit.snapshot.status` | 1.1 |
| `rate_limits.has_credits`, `unlimited_credits`, `spend_limit_reached`, `main_limit` | `rate_limit.snapshot.credits`, `spendLimitReached`, `main` | 1.2 |
| `attempts.git_commit` | `job_started.commit` | 1.2 |
| `artifacts.*` | `artifact` | 1.0 |
| `steps.parent_call_id` | `step.parentCallId` | 1.1 |
| `otel_events.*` | `otel`, one row per record | 1.1 |
| `usage_sources.*` | `usage_summary` | 1.1 |
| `sessions.cli_version`, `sessions.model`, `sessions.billing_mode`, `sessions.account_hmac`; `attempts.env_fingerprint`, `attempts.env_fingerprint_json` | `session_info` (later non-null fields replace earlier ones; the session row is created if `job_started` did not; the fields of one that arrives before the row exists are applied when it is created) | 1.1 |
| `rate_limits.account_hmac` | not filled yet: no field of 1.1 carries it | — |
| `attempts.quota_start_json`, `attempts.quota_end_json` | `job_started.quotaStart`, `job_finished.quotaEnd` | 1.1 |
| `attempts.concurrent_jobs` | computed by the hub when the attempt ends, and again when an account HMAC arrives later: other attempts on the same `account_hmac` that overlapped it on the hub's clock, on any node (only the hub sees every node; [data model §3.1](data-model.md#31-work-tasks-jobs-attempts)) | 1.1 |

## 9. Blob endpoint

Large payloads (skill bundles, raw output archives, transcripts) never travel in frames. They are content-addressed by
SHA-256 and served over HTTP on the node port, with `Authorization: Bearer <welcome.blobToken>`:

| Method and path | Body | Answer |
|---|---|---|
| `GET /v1/blobs/{sha256}/status` | | `BlobStatus {sha256, state: missing \| partial \| complete, received, size}` |
| `PUT /v1/blobs/{sha256}?job=J&attempt=A&leaseEpoch=E&kind=K&offset=N&size=S` | the bytes from `N`, at most 8 MiB | `BlobStatus` |
| `GET /v1/blobs/{sha256}` | | the content; `Range` is supported |

- Uploads name the attempt they belong to (`kind` is optional). The hub accepts them only if that attempt is assigned
  to the node the token belongs to, and counts the bytes against the job's and the node's budgets (`413 too_large`
  when exceeded, or when the hub's disk is almost full).
- The hub removes uploaded files some time after the last attempt they belong to ended (`[hub] keep_files_days`, found by
  two looks an hour apart), never within a day of answering `complete` for them. A removed blob counts against no budget, its status is `missing`, a
  download answers `410 expired`, and it can be uploaded again. Skill bundles are not removed.
  Files the dispatching machine sent (`start_job.code`, `start_job.files`) are kept as long after the last job dispatched with them.
- Uploads are resumable and kept per node until verified: ask for the status, then send chunks starting at
  `received`. `offset` must equal `received` (otherwise `409 offset_mismatch` with the current status) and `size` must
  be the same in every chunk (`409 size_mismatch`). One node's partial upload never affects another's.
- When all bytes have arrived, the hub verifies the digest: a mismatch discards the upload (`422 digest_mismatch`);
  a match makes the blob `complete`. Uploading a complete blob again is a no-op. Abandoned partial uploads are removed
  after a timeout and count against the hub's disk watermark until then.
- Errors have the body `BlobError {code, message, status}`; codes `unauthorized` (401), `offset_mismatch` and
  `size_mismatch` (409), `too_large` (413), `digest_mismatch` (422), `not_found` (404), `expired` (410), `timeout` (503: a chunk did not
  arrive within 128 s, at least 64 KiB/s; retry from the status). Clients treat codes they do not know as `unknown` and
  rely on the HTTP status.
- Uploads of different blobs never wait for each other; only chunks of the same blob of the same node are taken one at
  a time.
- Downloads need the digest, which a node only learns for its own uploads and the bundles of its `start_job`
  commands; restricting downloads to exactly those is optional hardening.
- The node fetches every blob in `start_job.bundles` while preparing the attempt, before accepting it, with
  `GET /v1/blobs/{sha256}`, checks its size and digest, and caches it by digest, so it fetches a bundle once however
  many attempts use it. A bundle it cannot fetch now (no connection, `401`, `5xx`) rejects the attempt with
  `capacity` (temporary); one the hub does not hold (`404`), one larger than 64 MiB, or bytes that do not match reject
  it with `invalid_request` (lasting). The node unpacks each skill into the job directory and refuses a bundle that
  holds anything but regular files and directories with plain relative paths, more than 4096 files, or no `SKILL.md`
  at its root (`invalid_request`, development §4). A plain path has no component that names another file on Windows
  (`:`, a trailing dot or space, a device name such as `CON` or `nul.txt`), whatever the node's platform; skill names
  follow the same rule.

## 10. Limits

| Limit | Value |
|---|---|
| Frame | 1 MiB (also the encoded `start_job`, checked at dispatch) |
| Events per batch | 128, and the frame limit |
| Event (serialised envelope) | 256 KiB |
| Free text of a lifecycle or notice event (verdict summary, `error`, `detail`, `message`) | 8 KiB per field (then cut, `truncated: true`) |
| Inline step text | 64 KiB per field (then cut, `truncated: true`) |
| Path in an event | 4 KiB |
| Plan step | 100 entries of 1 KiB |
| `rawUsageJson` | 16 KiB (then `{"truncatedBytes": N}`) |
| `session_info.envFingerprintJson` | 64 KiB serialised (then left out, `truncated: true`) |
| Inline prompt | 512 KiB |
| Blob | 4 GiB |
| Skill bundle | 64 MiB packed and 4,096 files; the hub refuses to pack a larger skill (the agent's configuration fails at start and at dispatch), and the node refuses to unpack one |
| Files that go along with a job | 32; 2 GiB per file and for the bundle of `code`, a directory as a skill bundle; `code` builds on at most 64 commits |
| Blob chunk | 8 MiB |
| Handshake step | 10 s |
| Unauthenticated connections / handshakes per second | 16 / 10 |
| Reconnect delay after `rejected` | at least 5 s |
| Per job and per node | blob bytes limited by the hub (16 GiB per job, 64 GiB per node, not configurable yet; only what is still stored counts, and the hub removes old files by age, `[hub] keep_files_days`); a new upload is also refused while it, plus what unfinished uploads still have to send, would leave less than 1 GiB free on the hub's disk; on the node `[node] max_outbox_bytes` (backlog) and `min_free_disk_bytes` (disk watermark) |
| Directory workspaces | only under `[policy] workspace_roots` (default: none), never overlapping the node's data directory, qarig's configuration or a runtime's configuration and credentials (`~/.codex`, `~/.claude`); paths are resolved (links, junctions, case) before the check; the agent then runs in, and `job_started.workingDirectory` reports, the plain form (on Windows without the `\\?\` prefix, which `cmd.exe` refuses); a directory whose plain form is longer than Windows programs accept without long path support (257 UTF-16 units) is refused as `workspace_unavailable` |
| messages, answers and questions | 32 KiB |
| evidence | 20 files per result, 256 MiB per file, 512 MiB per attempt; `observation` and descriptions 4 KiB |

## 11. Conformance

A bridge conforms when its frames validate against the schemas, it implements the handshake with the test vector above
(and the canonical JSON vector of §1.1), keeps an outbox with the stream, generation and acknowledgement rules of §6,
and follows the reconciliation rules of §7. The conformance test suite (planned with the hub and node implementation)
replays these scenarios against a candidate, among them:

- lifecycle events overtake older output, then the hub restarts before the gap is filled (no gap recorded, nothing
  deleted early);
- the hub is restored from an older backup (`ackedSeq` above the hub's ack: gap recorded, counters raised, instance
  replaced; old attempts adopted or stopped; no attempt runs twice);
- the node's outbox is restored from a snapshot (`stale_stream`);
- `start_job` repeated while preparing, while running and after the end;
- `stop_job` while preparing, and a stop when `start_job` was lost;
- an unauthenticated `rejected` from a process holding port 7601;
- an event that cannot be read, and one that violates a constraint, in the middle of a batch;
- a second node program on the same data directory.
