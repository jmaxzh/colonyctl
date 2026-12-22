# 0006. Adapt Paperclip's durable transport for hub ⇄ node delivery

- Status: Superseded by [0013](0013-sqlite-outbox-and-reconciliation.md)
- Date: 2026-12-21

## Context
Paperclip's runner (MIT, Rust) implements the delivery semantics we need: persist before send, cumulative
acknowledgements, atomic state files (temp file, fsync, rename, directory fsync), replay with original sequence numbers
after reconnect. Its runner as a whole is per-run, carries Paperclip business concepts and ships for macOS and Linux only.

## Decision
Adapt `runner-core/src/durable/` (state, transport and their recovery tests) into `crates/colonyctl-delivery`. Remove
launch tickets and per-frame encryption (we use TLS plus node tokens), Paperclip business messages and AWS
dependencies; make it symmetric for both directions; use our frame format.

## Consequences
Proven recovery logic and tests from day one. MIT notice kept; source commit recorded in `UPSTREAM.md`.
