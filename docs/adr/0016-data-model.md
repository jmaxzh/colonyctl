# 0016. Data model for analysis: request-grain usage, raw archive, experiments

- Status: Accepted, amended by [0023](0023-m1b-claude-code-telemetry-and-usage.md) (telemetry is the usage of record
  for Claude Code; its transcripts are archived, not parsed)
- Date: 2026-12-22
- Amends: [0008](0008-data-capture-and-storage.md)

## Decision
- Usage has one row per API request, deduplicated by `(source, request_id)`, with normalised token classes; cumulative
  totals are kept separately for reconciliation only.
- Nodes archive each agent's raw output byte for byte; derived rows record parser version and source offset;
  `colonyctl reprocess` rebuilds them.
- Tables for attempts, turns, evaluations (append-only), cases, experiments, assignments, a dated price book and node
  snapshots. Each attempt records an environment fingerprint and quota snapshots.
- Experiments: assignments are generated and persisted before dispatch; variants of a case run in blocks on the same
  node; `exp check` tests for sample-ratio mismatch.
- Privacy: allow-listed telemetry attributes, account HMACs with a per-installation key, secret replacement on the node,
  configurable retention, `purge`.
- v0.1 has no Parquet export; DuckDB, pandas and Polars read the SQLite database directly.

## Consequences
Analysis-ready data from the first release, at the cost of a larger schema that is versioned as a public contract.
