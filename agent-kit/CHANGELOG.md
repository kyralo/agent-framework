# Changelog

All notable changes to agent-kit are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Recoverable control sessions: control `hello` may carry a stable `session_id`;
  `hello_ack` returns `session_id` / `resumable` / `server { version, protocol,
  features }`. `agent.run` and `agent.resume` are idempotent by request id +
  payload hash; completed responses are cached (bounded 256 entries) and the
  base keeps a configurable grace window (`AGENT_KIT_CONTROL_GRACE_MS`, default
  30s) so Python/Java/TypeScript SDKs can reconnect with exponential backoff and
  replay the same request without re-running it. New `agent.attach` returns the
  cached result and replays events by `last_event_seq`; event frames carry an
  optional `seq`. Clients without `session_id` keep the legacy
  disconnect-shuts-down-base behavior.
- P0 process-level drills and baselines (`scripts/p0/`): `kill9_resume.py`
  SIGKILLs the base during an approval suspension and resumes from the sqlite
  checkpoint after restart; `control_blip_15s.py` cuts the control link for 15s
  through a userspace TCP proxy and verifies reconnect + same-request replay;
  `p0_baseline.py` measures 64 concurrent runs on one control connection
  (plaintext/TLS), a 10MiB tool result spilled to a blob reference, and a 1s
  control disconnect. `run_all.sh` runs all of them.
- Incremental history for remote `context.assemble`: when the context plugin
  declares `incremental_history`, appended history is sent as a `history_base` +
  suffix (namespaced `ctx:h*`, isolated from `llm:h*`); the SDK reconstructs the
  full list before invoking the business assembler. A cache miss returns
  `history_miss` and the engine resends one full snapshot. `ContextAssembler` /
  `TaskAwareAssembler` gained ctx-aware default methods; direct calls without a
  run id keep the full-history behavior.
- Blob storage can use a separate directory via `AGENT_KIT_BLOB_DIR` (default
  `<AGENT_KIT_STATE_DIR>/blobs`). This allows putting only large, disposable
  tool-result blobs on tmpfs (e.g. `/dev/shm/agent-kit-blobs`) while sqlite
  checkpoints and event logs stay on durable storage.
- Remote `tracer` spans are now asynchronous: `span()` enqueues into a bounded
  queue (`AGENT_KIT_TRACER_QUEUE`, default 1024) and a background thread calls
  the plugin; a full queue drops the newest span and increments
  `agent_kit_tracer_dropped_total`. Slow observability plugins no longer block
  the model/tool hot path. The existing `stderr`/`otlp` tracers are unchanged.
- Transport hardening: TLS plugin connections on Unix run through a split I/O
  driver (non-blocking socket + `poll` + rustls read/write halves), enabling
  `max_in_flight > 1` instead of forced serial mode; `ping`/`pong` heartbeat
  (opt-in via `capabilities.heartbeat`, interval `AGENT_KIT_HEARTBEAT_MS`) closes
  half-open plugin links after two silent intervals; Python/TS/Java SDK entries
  reconnect with exponential backoff while the engine rebinds the same stable
  plugin handle in place (slot `Arc`s keep working across reconnects).
  Non-Unix TLS still falls back to serial.
- Control-plane concurrency on plaintext TCP: `agent.run`/`agent.resume` execute
  in independent threads while the control connection keeps reading, and
  `agent.cancel { run_id }` cooperatively stops a run at the next step boundary
  (SDKs expose `cancel()`). After the split I/O work, Unix TLS control
  connections get the same concurrency; only non-splittable streams stay serial.
- Model protocol v2b: `Message.parts` / `ToolResult.parts` content blocks (text,
  image, document, audio, reasoning+signature), `LlmDelta` streaming for text /
  reasoning / tool-call fragments, and `ToolCallDelta` in `llm.delta` events.
  OpenAI/Anthropic/Gemini adapters map images/documents/thinking and emit tool
  call deltas; Python/TS/Java SDK models and `DeltaEmitter` extended.
- Token/cost budgets: `limits.max_tokens_per_run` and `limits.max_cost_usd_per_run`
  are shared atomically across the whole run tree (async delegates included);
  cost is computed from `profile.pricing` (input/output/cached per 1k) and emitted
  as `llm_usage.cost_micros`; `RunState.used_tokens/used_cost_micros` make resume
  recompute the remaining budget.
- Model protocol v2a: `profile.model_params` (temperature/top_p/max_tokens/stop/
  tool_choice/reasoning_effort/parallel_tool_calls), `profile.output_schema`
  (JSON Schema validation with one correction turn), `Usage` breakdown and
  `finish_reason`/`structured` on `LlmResponse`, and `llm_usage` event fields
  `prompt_tokens`/`completion_tokens`/`cached_tokens`. OpenAI/Anthropic/Gemini
  adapters map params and usage; Python/TS/Java SDK models updated.
- Cross-run session history (`continue_session` + `SessionSnapshot`): the engine
  loads prior messages at start and writes the full turn back on success.
  Built-in `in_memory`/`file`/`sqlite` stores implement it; Python/TS/Java SDKs
  pass it through the control protocol. v1 is a full snapshot (no session lock /
  fork yet). Rust struct literals for `RunState`/`RunRequest` need the new field;
  serialized checkpoints and control payloads remain backward compatible.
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

### Fixed
- Docker/release builds on the stable toolchain (`rust:1.89-slim`): budget
  accounting uses stable `Atomic*::fetch_update` instead of the nightly-only
  `try_update`, which broke `cargo build --release` in the container.
- `agent.cancel` is honored across suspend/resume: `resume()` now reuses the
  suspended run's cancel flag and re-registers the run with the new budget
  (previously a fresh budget without the flag ignored cancellation, including
  cancellation requested while suspended). A root run cancelled by `agent.cancel`
  now reports "run cancelled" rather than the misleading "by parent".
- Python and Java `ControlClient` are now read-loop + pending-map based like
  Rust/TS: concurrent `run()` and in-flight `cancel(run_id)` no longer block
  behind a connection-wide lock or steal each other's response frames.
- TLS integration tests no longer depend on wall-clock overlap thresholds:
  concurrency is asserted from protocol ordering (two requests must reach the
  peer before either response), each test gets an isolated
  `AGENT_KIT_STATE_DIR`, and fake plugins no longer hold the connection lock
  while waiting to respond.
- `status_bar` is now actually delivered to the `llm.complete` payload (and to
  Python/TS/Java `LlmRequest`); previously it was only visible to `on_context`
  hooks. Adapters append it to the system prompt without polluting message history.
- Provider `total_tokens` now round-trips from all three SDKs/adapters into
  `LlmUsage`; the event is emitted even when usage is 0 so `duration_ms` is
  observable (was hard-coded to 0 on the main path).
- `ToolStarted`/`ToolFinished` carry `call_id`, `args_preview`, `result_preview`
  and `duration_ms`; denied/invalid/unknown tool calls now emit paired events and
  count toward tool metrics (previously they skipped `finish_call`).
- Tool arguments are validated against the tool's JSON Schema subset before
  `invoke`; malformed arguments become a model-readable error instead of reaching
  the implementation.
- With guardrails enabled, `llm_delta` is buffered until the `llm_output` check
  passes, so blocked content no longer streams to the frontend first.
- Documentation/test-count drift corrected (Rust 345 declarations / 340 run,
  Python 44, TS 28, Java 40; code-size claims calibrated).

## [0.1.0] - 2025-10-24

Initial public baseline: ReAct engine, 11-slot plugin pipeline, checkpoints,
budget/cancel, suspension/resume, team notes/inbox, eval/review gates,
three-language SDKs.
