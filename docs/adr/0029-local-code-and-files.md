# 0029. Code that is not pushed, and files: what is tested is always a commit

- Status: Accepted
- Date: 2026-12-25
- Amends: [0025](0025-m2-multiple-machines.md) (what the node adds to the owner's repository; which commits keep a worktree)

## Context

Jobs could only test what the remote has. Whoever wanted to test a change first pushed it, or carried patches, git bundles,
installers and test scripts to the other machine by hand, and afterwards nobody could say which code a result was about.

## Decision

**Code** (`--local`)

- The working directory as it is now becomes **one commit**: the one checked out or, with uncommitted changes, a commit made of them on
  top of it. The job runs in a worktree at that commit, as for a `ref`. Patches would need a base, an order and a rule for conflicts, and
  a worktree with a patch in it looks like somebody's unfinished work.
- **The dispatching repository does not change.** The commit, its objects and its ref go into a temporary repository that borrows the real
  one's objects, and a copy of the index is updated. No hook runs.
- **The same content gives the same commit**: a fixed author and message, and the time of the parent. Two machines then test the same
  version, and the first result does not count as older.
- It travels as a git bundle with only what `origin` does not have, by the remote-tracking branches of the dispatching checkout. The node
  gets the commits it builds on from its own remote, by their ids. When they are gone there, the job fails and says what to do.
- The result says which commit was checked out, how many commits were not pushed and which files were not committed.
- **What would not arrive as it is here is refused**: submodules and other repositories in the directory, Git LFS, unresolved conflicts, names
  that git knows in another case, history a shallow clone does not have. Ignored files stay out; files git was told not to look at
  (`--assume-unchanged`, `--skip-worktree`, outside a sparse checkout) go along when they are changed.
- Line endings and the repository's own filters are applied as for a commit: what is tested is what a push would have given.
- The node keeps the commit under `refs/qarig/local/<worktree>/<lease epoch>/` in the registered repository, where no branch list, `git fetch`
  or `git push` meets it, as long as the worktree is there. Cleaning up takes those commits for safe, since the dispatching machine has them.
  Commits an agent made on top of them still keep the worktree.

**Files** (`--file`)

- A file, or a directory packed like a skill, goes into `.qarig/files/` in the job's worktree, which git ignores and every permission level
  lets the agent read. The prompt says what is there. `.git` is left out of directories: a repository inside keeps a worktree for good.
- **Only into worktrees qarig made**, never into a directory of the machine's owner.
- A job that continues can bring both again. The agent of the earlier job could have put links there, and no sandbox holds the node back:
  it writes only through directories it has checked to be directories, and replaces what is in the way without following it.

**On the way**

- The CLI and the MCP server upload to the hub before they dispatch, in chunks that can be repeated; the job names the digests. What the hub
  has is not sent twice. Nodes fetch from the blob endpoint and go on where a connection broke.
- The hub removes them `[hub] keep_files_days` after the last job that needed them, and after a day when no job was dispatched with them.

## Consequences

- Protocol 1.5, hub schema 7. Older nodes keep running jobs, but get none with code or files.
- Untracked files that are not ignored go along, a `.env` too. The CLI and the MCP tool name how many or which files are not committed.
- The commit of uncommitted changes is in no repository a person knows. The board shows its base and the number of changed files instead.
- Each job fetches its files again, also when it continues with the same ones: there is no cache on the node.
