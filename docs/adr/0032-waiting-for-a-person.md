# 0032. What only a person can do: the job waits, says so once and starts by itself

- Status: Accepted
- Date: 2026-12-26
- Amends: [0025](0025-m2-multiple-machines.md) (when nodes look at their runtimes; what a declared resource means)

## Context

- **A locked screen cost a whole run.** An acceptance job was given a Mac whose screen was locked. Its agent tried for 89 seconds,
  used about 450,000 tokens, most of them cached, and could test nothing.
- **Logging in was not noticed.** A node looked at its agents only when it started. Somebody who installed or logged in to Codex
  afterwards still saw the job wait for a machine that is "offline".
- Whoever waits for such a job heard nothing: it was queued like any other.

## Decision

- **The desktop is not free while its screen is locked**, or while another user's desktop is shown. The node asks the operating
  system every three seconds and tells the hub at once when it changes. No agent is started, nothing is held, and the job
  starts within seconds of unlocking. The node looks again right before it starts the agent.
- **The resource named `screen` is the desktop**; `desktop = true` or `false` on a resource says otherwise. A job that does not ask for the
  desktop, such as a browser test without a window, runs while the screen is locked.
- **While a job has the desktop, the screen stays on; while any job runs, the machine does not fall asleep.** qarig asks the operating
  system for it as a video player does: no setting changes, and it ends with the job or the program. It cannot stop a closed lid,
  a screen saver with a password, or a person.
- **An agent that is missing or logged out is looked for every minute**, others every hour while the node is idle.
- **Who waits is told once** that a person is needed (`person_needed`), and what for: `screen_locked` or `logged_out`, and on which
  machine. The dispatching agent tells its user in their words. There is no time limit: waiting costs nothing, and the job can be
  cancelled.
- **An agent whose screen gets locked meanwhile** is told not to try to unlock it, and to report what is left as not tested. Continuing
  the job waits like any other.

## Consequences

- Protocol 1.7: `locked` in a resource's status, optional. A hub of an older version sees the screen as busy and waits as well; it
  just does not say why. Hub schema 8.
- Machines that used to run jobs on a resource named `screen` while locked do not any more. Where such jobs worked, they did not need
  the screen: leave `screen` out of what they require, or set `desktop = false`.
- On Linux qarig cannot tell whether the screen is locked, and nothing changes there.
- A computer that is shut down, or restarted and not logged in, still looks like any machine that is offline.

## Alternatives considered

- *Unlocking the screen*: needs the user's password.
- *Asking the user to switch off the lock*: it lets anybody who walks by use the machine. That is theirs to decide.
- *A probe command for the screen*: every user would have to write one, and a node does not run probes for heartbeats, so a job could wait ten
  minutes after unlocking.
- *Refusing the job*: the user would have to dispatch it again.
