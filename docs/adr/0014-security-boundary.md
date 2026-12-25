# 0014. Security boundary: separate ports, API tokens, mutual authentication, node policy

- Status: Accepted, amended by [0019](0019-m1a-interface-review.md) and [0025](0025-m2-multiple-machines.md) (secrets
  stay in user-only files, not in the OS credential store)
- Date: 2026-12-22

## Context
The first draft served the API, the board and the node protocol on one unauthenticated loopback port that SSH reverse
tunnels forward to every node, so any process on any node — including a prompt-injected agent — could dispatch jobs
everywhere and read all data.

## Decision
- The API, board and MCP backend listen on `127.0.0.1:7600` only and require a token stored in a user-only file; the
  board exchanges a one-time link for a `SameSite=Strict` cookie; Host and Origin are checked.
- The node protocol listens on its own port (7601), the only port tunnelled or exposed; hub and node authenticate each
  other with HMAC challenges; node identity comes from the token.
- MCP dispatches only named agents; inline definitions need an explicit CLI flag; agent text returned to orchestrators
  is marked untrusted; dispatch from inside a job is refused.
- Each node declares what it allows (`node.toml`): runtimes, maximum permissions, MCP command allow-list, inline
  definitions. Requests that cannot be honoured are refused, never approximated.
- Secrets live in the OS credential store, reach MCP servers through the environment only and are replaced before data
  leaves the node. The board renders Markdown with `react-markdown`, images as links, under a strict CSP.

## Consequences
Slightly more setup (a token file, a second port). Jobs on the same node remain mutually trusted, which is documented.
