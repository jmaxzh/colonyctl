//! Reliable delivery between hub and nodes: persisted outbox, cumulative acknowledgements, replay after reconnect, idempotent commands. Adapted from the Paperclip runner's durable transport (MIT) in M1.
//!
//! Status: placeholder created in M0; implementation starts in M1.
//! See `docs/architecture.md` for where this crate sits.
