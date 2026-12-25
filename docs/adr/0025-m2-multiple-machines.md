# 0025. M2: several machines — installing nodes, tunnels, repositories, quotas, restores, cleaning up

- Status: Accepted
- Date: 2026-12-24
- Amends: [0014](0014-security-boundary.md) and [0020](0020-m1a-integration-contract.md) (secrets stay in user-only
  files; no operating system credential store), [0019](0019-m1a-interface-review.md) and
  [0024](0024-m1b-hub-hardening.md) (a restored hub has a cutoff: jobs up to it are not run again)

## Context

Until M1b colonyctl runs on one machine, in the foreground. Using it on several raises questions the earlier decisions
left open:

- Nodes have to start by themselves, in the user's desktop session, and be upgraded without losing jobs or data.
- The hub has to reach them through SSH. After a silent network drop, a node's sshd keeps the dead session and its
  listening port (spike S6), and the tunnel cannot come back.
- One repository lies in a different place on every machine, so a dispatcher cannot name a path; and jobs that change
  code need a checkout of their own.
- Codex runs isolated from the user's plugins (architecture §4). Acceptance tests of graphical programs need exactly
  such a plugin, Codex's computer use.
- A node whose agent account has used up its quota still gets jobs, which then fail. A percentage alone does not tell:
  an account at 100 % may have credits and still run.
- After a restore from a backup, a job that ran and finished since the backup is still queued in the restored records.
  Its node has reported it and forgotten it, so nothing shows that it ran, and the hub runs it a second time.
- Nothing is ever removed. Worktrees with build output fill a small disk within days, and once the hub refuses files,
  nodes keep theirs for good.

## Decision

**Installing and starting nodes.**

- `node add` registers a node on the hub and writes its token to a user-only file, once. `node install` on the machine
  copies the program into the data directory, stores the token, registers the start at login and starts it.
  `node uninstall` undoes that and keeps the data. `node forget` revokes the token and stops offering the node jobs; its
  history stays, and its name can be registered again. Queued jobs that no other node can run then end with an
  explanation. `up --install` and `down` do the same for the hub. Tokens are read from a file or stdin, never from the
  command line, and never printed.
- The operating system's own means start the programs in the user's session: a scheduled task with a logon trigger on
  Windows, a LaunchAgent on macOS. On Linux colonyctl installs nothing; it runs in the foreground as before.
- On Windows a small launcher, `colonyctl-background.exe`, starts the program without a console window. It puts itself
  into a job object that ends every process in it when it closes, so ending the launcher ends the program and its
  agents, and it restarts the program after an unexpected exit, waiting longer each time. The task's own restart
  settings are not relied on.
- A program in the background writes its log to `logs/`, one file a day, kept for 7 days, and a status file with its
  version, process, session and whether it is ready. `doctor` and upgrades read that file instead of guessing.
- **Upgrading** is `node install` with the new program: it stops the old one, backs up the node's database, moves the
  old files aside, puts the new ones in place by renaming and starts them. If the new program does not become ready,
  program and database are put back together: a newer program has migrated the database, which the old one refuses to
  open. It refuses while the node prepares or runs jobs, which the node itself decides, unless forced; `node drain --wait` comes first.

**Tunnels.** The hub runs the system's `ssh` for every node with `[nodes.<name>] ssh`, forwarding only the node port, with
fixed options (no prompts, fail when the port cannot be forwarded, keep-alives). A destination for which the user's own
`ssh` configuration forwards other ports is refused, since `ssh` would open those too. A tunnel counts as up when `ssh` says
that the port is forwarded or when the node is connected. It is started again after 2 seconds, doubling to 60. The board
shows its state apart from the node's, so "no tunnel" and "tunnel, but no node program" look different. After a silent
drop the node's sshd has to end the dead session itself: `ClientAliveInterval 15` and `ClientAliveCountMax 3`. The
machine's owner sets them, `doctor` checks them; colonyctl changes no sshd configuration and ends no process of others.

**Repositories by name.** Every node registers its checkouts under a name (`[repos.<name>]`), the same name on every
machine. A workspace names the repository, never a path or a URL:

- `git_worktree`: the node fetches and creates a new worktree, detached, at a branch of the remote, a tag or a commit,
  or at the remote's default branch. This is the default for a repository, so jobs do not touch the owner's checkout.
- `repository`: the job runs in the registered checkout as it is.

The names a node registers are a requirement like any other; a node of an older version reports none. Checkouts and the
worktree root count as workspace roots, so a later job can use an earlier one's worktree as a `directory`. A fetch that
fails for now rejects the attempt with the new temporary reason `repo_unavailable`; an unknown branch is lasting. The
directory's name carries the lease epoch, so it never meets another job's or the user's own; one that exists and is
not recorded is refused, not overwritten.

A worktree is recorded, with the git process that creates it, before it exists. After a crash the node ends that git,
removes the unfinished directory and starts again when the hub sends the attempt again. That is safe because the launch
record (ADR 0015) says whether an agent ever ran in it: only a worktree whose attempt was never accepted is removed by
force. Fetching and creating run one at a time per repository, within 15 minutes and without prompts for credentials,
and only when the worktree's disk has enough free space.

**Choosing the node.** A dispatch may name one node (`node`). It is compared with the name the hub derived from the
node's token, before anything else and also when the hub adopts an attempt. An unknown name fails at dispatch; a node
that is offline, busy or out of quota makes the job wait and say for what.

**The user's own Codex plugins.** An agent may set `user_plugins`, and a node may allow it (`[policy]
allow_user_plugins`); both are off by default and both are needed. Such a job runs with every plugin and MCP server of
the machine's own Codex configuration. ChatGPT apps, which include payments, stay off, and the job fails if one is
active. It needs Codex and `full-access`: at lower levels Codex refuses plugin calls that need an approval. `user_plugins`
is left out of the definition's hash when it is off.

**Quotas.** Nodes ask Codex for its limits at start, after every job and every 10 minutes while idle, which costs no
quota. Snapshots also say whether the account has credits, whether it reached its spending limit and whether a window
belongs to the account's main limit; updates that carry only what changed are merged. The hub decides per runtime:

- Only windows of the main limit count, and only until they reset, or for 30 minutes when no reset time is known.
- At 100 % without credits, or at the spending limit, the node gets no job of that runtime until the reset.
- At 100 % with credits, it gets jobs, after every other node.
- Not knowing is no reason to wait. Claude Code has no such query, so its limits come from its last job.

**Draining.** `node drain` stops new jobs on a node until `node resume`. It is stored in a column of its own, so it
survives a restart of the hub and is not confused with a pause of the connection. `--wait` waits until no attempt runs
there.

**Restores from a backup.** What cannot be decided is not run again, as ADR 0015 says for attempts:

- A hub that finds it lost state, or is told so with `up --after-restore`, records a cutoff
  (`hub_meta.restore_cutoff_job`): the highest job id in use when it started with the restored database. It then waits
  to reconcile with every registered node, not only with the one that showed the loss (ADR 0024); a node offline beyond
  `lost_after_s` is not waited for.
- `--after-restore` does so before any node connects, and skips ahead with job ids and lease epochs, so that new ones
  never meet those given out after the backup. Without it the hub learns of the restore only when a node shows the
  loss, and the window ADR 0024 describes stays open until then; so the documentation tells whoever restores a backup to
  use it.
- A restored hub gives out job ids a second time, also after `--after-restore` when the same backup is restored twice.
  So every job also gets a random key at dispatch, which `start_job` carries and nodes report with the attempt. Attempts
  that nodes still run are adopted under the rules of ADR 0024, and only when the key is the job's: an old attempt is
  never taken for a new job with the same number. For an attempt without a key, from an older node, the job must not be
  newer than the cutoff.
- When the last node is reconciled, jobs up to the cutoff that are still queued, or assigned to a node that does not
  report them, end as `lost`, in the same transaction. The dispatcher decides whether to dispatch them again. Jobs after
  the cutoff wait and then run as usual.
- With `--after-restore` that is every such job. When only a node says that the hub lost state, it is the jobs that
  could have run on a node that showed the loss or was given up during the wait: a job that ran since the backup left
  its trace on such a node, and one node, or an agent that reads its token, must not be able to end every other node's
  jobs.

**A node registered again.** `node forget` and `node add` under another name, or another hub, with the same data
directory: the node notices the other token and starts a new stream. Events of the earlier registration are dropped, and
its epochs are reported as another registration's, so that they are neither used again nor taken for a loss. The hub's
own node gets a new token at every `up` and is exempt.

**Cleaning up.** Ages count from the end of the last job concerned; `0` keeps things for good.

| What | Removed when |
|---|---|
| job directories on nodes | after 7 days, once their files are uploaded; after 14 days (or the configured time, if that is longer) also when the hub never took them, with a note on the job |
| directories and worktrees of attempts that were never accepted | at once |
| uploaded files on the hub (raw output, transcripts, telemetry) | after 30 days; the database keeps steps, usage and results |
| worktrees colonyctl created | after 7 days, and only when no file in it is changed (compared by content) or untracked, every commit that was ever checked out in it can be reached from a branch or remote, no repository, worktree or mounted disk lies inside, it has no submodules, it still belongs to the registered repository, no job uses it or is about to, and no process of an earlier one may still run |

- A worktree that fails one of these conditions stays, and `doctor` lists it with the reason. Ignored files (build
  output) do not keep it; only the `.gitignore` files in the worktree say what is ignored, not the user's or the
  repository's private lists. Only directories the node recorded are ever removed.
- Something is old when two looks an hour apart both find it old. A clock that jumps ahead would otherwise make everything
  old at once, also job directories whose files were never saved.
- A worktree that is not where it was recorded is gone only while a marker file in the worktree root shows that the root
  is there, and not the empty directory its disk is mounted at.
- What an agent can write decides nothing: the `.git` file of a worktree must lead to the registered repository before git
  reads files with that repository's configuration.
- The node removes a worktree itself: it marks its record and renames the directory, which on Windows fails while a program
  uses it, then deletes it, without following links, and removes git's record of this one worktree last. An interrupted
  deletion goes on later. Not `git worktree prune`: it also drops the owner's worktrees whose disk is not there.
- Launch records are never removed with the directories: they are what keeps an attempt from running twice.
- The hub's limits per node and per job count only files it still has. A file it had no room for is asked for again
  every hour while there is room, for 14 days. When it refuses files, the board and `doctor` say so.

**Secrets.** Node tokens and the values of `${node:NAME}` stay in files only the user can read. The operating system's
credential store, announced for M2, is not built.

**Not in M2:** `self-update` (there is no release to download yet; comes with v0.1.0), asking nodes to probe devices
again between jobs (a device freed by its owner is noticed within 10 minutes), cgroups on Linux, connections over a LAN,
installing a node from the hub in one command, and `purge`.

## Consequences

- The node protocol becomes 1.2, the hub's schema 4 and the node's 3, all additive. Older nodes keep working and get no
  job that needs what they do not report.
- After a restore some jobs that never ran end as `lost` and have to be dispatched again. Restores are rare, and running
  a job twice is worse.
- An agent with `user_plugins` can do whatever the user's own plugins can. Both sides have to agree, and only agents that
  need it should set it.
- Raw output older than 30 days cannot be parsed again by `reprocess` unless `keep_files_days` is raised.
- Each machine needs two lines in its sshd configuration for tunnels to recover from a silent drop.

## Alternatives considered

- Telling old and new jobs with the same number apart by the cutoff alone: a second restart of the hub, or a second
  restore of the same backup, moves the cutoff past the new job.
- Moving unsent events of an earlier registration to the new one's stream: they name jobs and epochs of another hub, or
  attempts assigned to another node name.
- Hiding the console window with `conhost --headless`: undocumented, and security software treats it as suspicious.
- Letting the node end the stale sshd session: sshd's own keep-alive does it, and ending system processes of others is
  a risk.
- Paths per node in the dispatch, or sending the repository's URL: the dispatcher would have to know every machine, and a
  URL lets a dispatch decide what a node clones.
- Labels to choose a node: nodes report their own labels, so any node could claim to be the one that is meant.
- Allowing only one plugin: switching off every other configured plugin still left Codex loading some that no
  configuration names; two ways were tried.
- Deciding by the used percentage alone: it stops accounts that have credits.
- Running queued jobs again after a restore unless a node reports them: that is the double execution this decision
  removes, since nodes forget what was acknowledged.
- `git worktree remove`: when it meets a path that is too long or a file in use, it has already removed its own record, and
  the rest cannot be removed by trying again.
- Keeping cleaned-up files' rows out of the database: `artifacts` refer to them, and a removed file must still read as
  "was there".
