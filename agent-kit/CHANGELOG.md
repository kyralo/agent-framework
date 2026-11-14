# Changelog

All notable changes to agent-kit are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- PostgreSQL `state_store` extension example (`sdk-python/examples/pg_state_store.py`).
- Delegate result verification (`delegate {verify:{profile,expect}}`), budget
  reclaim (`budget_reclaim`), layer-4 archive digest, BM25 + RRF hybrid retrieval.
- TLS plugin connections (serial mode), audit log, checkpoint versioning,
  event log/run_index decoupled from the checkpoint backend, `/healthz`,
  periodic blob journal GC.
- Detailed functional diagrams (modules / sequence / flow).

### Security
- Handshake read timeout cleared after hello (slow LLM/tool calls and idle
  connections no longer misdetected as disconnects).
- `git_diff` ref option-injection defense, dangling-symlink escape rejection,
  `code_search` symlink/size guards, UTF-8 boundary panic fixes, TLS config
  fail-closed, bounded output draining.

## [0.1.0] - 2025-10-24

Initial public baseline: ReAct engine, 11-slot plugin pipeline, checkpoints,
budget/cancel, suspension/resume, team notes/inbox, eval/review gates,
three-language SDKs.
