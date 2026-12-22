# 0001. Record architecture decisions

- Status: Accepted
- Date: 2026-12-21

## Context
colonyctl is built in the open and will have contributors who were not present when decisions were made.

## Decision
Every significant decision gets a short ADR in `docs/adr/` with context, decision, consequences and rejected
alternatives. Superseding a decision means adding a new ADR and marking the old one "Superseded by NNNN".

## Consequences
Reviewers can ask "which ADR covers this?" for any structural change. ADRs are part of pull requests that change
architecture.
