# 0008. Data capture: four sources, raw archive, SQLite, Parquet via arrow

- Status: Accepted, amended by [0016](0016-data-model.md) (no Parquet export in v0.1)
- Date: 2026-12-21

## Context
Users want session analysis, cost analysis and A/B experiments. Each agent exposes data in several places: runtime
protocol events, OpenTelemetry (both Codex and Claude Code support it natively) and native transcripts.

## Decision
Capture all four sources (job records, protocol events, OpenTelemetry, native transcripts), linked by job ID, agent
session ID, node and agent-definition hash. Archive raw data unchanged; project it into SQLite; export Parquet with the
Apache `arrow`/`parquet` crates. Do not embed DuckDB.

## Consequences
- Re-parsing is always possible when vendor formats change.
- Users analyse exports with DuckDB, pandas or Polars.
- Embedding DuckDB was rejected because it compiles DuckDB's C++ from source, slowing builds and enlarging the binary.
- Identity fields (e.g. account e-mail in Codex telemetry) are stripped; data never leaves the user's machines.
