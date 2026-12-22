# 0007. Launch the user's own `claude` CLI instead of the Agent SDK

- Status: Accepted
- Date: 2026-12-21

## Context
Anthropic's Agent SDK documentation states that, unless previously approved, third-party developers may not offer
claude.ai login or rate limits for their products, including agents built on the Agent SDK. The ACP adapter for
Claude is built on the Agent SDK.

## Decision
The Claude Code runtime launches the user's installed `claude` CLI in headless stream-json mode. colonyctl never
initiates a login and never reads or stores credentials. Users who prefer API billing can configure an API key for
their own CLI. `doctor` warns when `ANTHROPIC_API_KEY` would silently switch the CLI to API billing.

## Consequences
Authentication is entirely the CLI's responsibility. Whether the policy fully covers self-hosted open-source
schedulers is not stated explicitly; the README documents our approach.
