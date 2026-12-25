# Security policy

qarig runs coding agents on your machines with real permissions, so we take security reports seriously.

## Reporting a vulnerability

Please **do not open a public issue**. Report privately through GitHub's
[private vulnerability reporting](https://docs.github.com/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)
("Report a vulnerability" on the repository's Security tab). Include what you found, how to reproduce it and the
impact you expect. We aim to acknowledge reports within 7 days.

## Scope

qarig is a pre-release; there are no supported versions yet. Reports about the design in
[docs/architecture.md](docs/architecture.md) — especially the trust boundary between the hub, nodes and agents
(ADR 0014) — are welcome.

Out of scope: vulnerabilities in the agent CLIs themselves (Codex, Claude Code, ACP agents) — please report those to
their vendors.

## Design principles we hold ourselves to

- The API listens on loopback only and requires a token; only the node protocol is ever exposed, with mutual
  authentication.
- Nodes enforce their own limits (allowed runtimes, maximum permissions, MCP command allow-list).
- qarig never handles agent login credentials and talks only to your own machines and to the remotes of the repositories you
  register. The agents it starts do more: Codex and Claude Code send prompts, code and what they see, screenshots included, to their providers.
