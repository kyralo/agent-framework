# Changelog

All notable changes to agent-kit are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- OpenTelemetry OTLP/HTTP JSON tracer (`tracer.builtin = "otlp"`; GenAI
  semantic-convention attributes; non-blocking background batching).
- MCP Streamable HTTP transport (`tools.builtin = "mcp"` + `config.url`):
  JSON/SSE responses, `Mcp-Session-Id`, chunked decoding, HTTPS with custom CA,
  and a fail-closed non-loopback HTTPS + token policy.
- First-class guardrails policy slot (12th slot): fail-closed, parallel checks at
  input / llm_output / tool_args / tool_result; built-in `rules` (deny substrings,
  tool names, length limits) and `Guardrail` SPI in all three SDKs.
- Anthropic Messages and Gemini generateContent adapters (Python reference,
  zero-dependency; tools + streaming).
- Dense-retrieval extension example (`agentkit.retrieval`: `Embedder`, vector
  index, `kb_add`/`kb_search` tools).
- Deployment-shape documentation (Rust thin mode / SDK subprocess / long-running
  serve / MCP HTTP), with the explicit no-FFI boundary.
- PostgreSQL `state_store` extension example (`sdk-python/examples/pg_state_store.py`).
- Delegate result verification (`delegate {verify:{profile,expect}}`), budget
  reclaim (`budget_reclaim`), layer-4 archive digest, BM25 + RRF hybrid retrieval.
- TLS plugin connections (serial mode), audit log, checkpoint versioning,
  event log/run_index decoupled from the checkpoint backend, `/healthz`,
  periodic blob journal GC.
- Detailed functional diagrams (modules / sequence / flow).

### Security
- Guardrails are fail-closed: guardrail errors/timeouts/unknown verdicts block;
  remote guardrails cannot silently allow traffic when unavailable.
- MCP HTTP rejects plaintext non-loopback endpoints and requires a bearer token
  or Authorization header; custom CA supported for private endpoints.
- Handshake read timeout cleared after hello (slow LLM/tool calls and idle
  connections no longer misdetected as disconnects).
- `git_diff` ref option-injection defense, dangling-symlink escape rejection,
  `code_search` symlink/size guards, UTF-8 boundary panic fixes, TLS config
  fail-closed, bounded output draining.

### Changed
- Slot count is now 12 (added `policy.guardrails`); manifests using the previous
  eleven slots remain compatible.
- Test suite flake fixes: process-level `AGENT_KIT_STATE_DIR` mutations are
  serialized; parallel-tool/multiplex assertions use observed concurrency instead
  of wall-clock thresholds.

## [0.1.0] - 2025-10-24

Initial public baseline: ReAct engine, 11-slot plugin pipeline, checkpoints,
budget/cancel, suspension/resume, team notes/inbox, eval/review gates,
three-language SDKs.
