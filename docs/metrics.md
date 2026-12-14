# Prometheus metrics

[← Back to README](../README.md)

`GET /metrics` serves Prometheus text format. Like `/health` it is open by default; set `settings.metrics_token` (or `LLMHERD_METRICS_TOKEN`) to require `Authorization: Bearer <token>`.

```yaml
scrape_configs:
  - job_name: llmherd
    scrape_interval: 15s
    static_configs:
      - targets: ["llmherd-host:11435"]
    # authorization: { credentials: "<token>" }   # when metrics_token is set
```

**Labels:** `client` (registered client name, unregistered `X-User-ID`/`ip-…`, or `unverified:<name>`), `model` (as requested; `unknown` for names no backend lists, `none` for model-less requests), `backend` (`host:port`), `endpoint` (route template). `client` and `model` keep at most 200 distinct values each; beyond that they read `other`.

| Metric | Type | Labels |
|---|---|---|
| `llmherd_requests_total` | counter | client, model, endpoint, outcome (`ok` `client_gone` `backend_error` `timeout` `blocked` `hidden_model` `queue_full` `overloaded`) |
| `llmherd_backend_responses_total` | counter | client, model, backend, code |
| `llmherd_tokens_total` | counter | client, model, backend, kind (`prompt` / `completion`) |
| `llmherd_request_bytes_total` / `llmherd_response_bytes_total` | counter | client, model (, backend) |
| `llmherd_client_key_requests_total` | counter | client, key_id, key_label |
| `llmherd_client_key_tokens_total` | counter | client, key (label, else id), kind |
| `llmherd_queue_wait_seconds` | histogram | client, model |
| `llmherd_time_to_first_byte_seconds` / `llmherd_request_duration_seconds` | histogram | model, backend |
| `llmherd_time_to_first_token_seconds` | histogram | client, model, backend — dispatch to the first generated token (streams), or the backend's prompt time (non-streamed responses that report it) |
| `llmherd_generation_seconds_total` / `llmherd_generation_tokens_total` | counter | client, model, backend — decode time and the tokens generated in it |
| `llmherd_prompt_seconds_total` / `llmherd_prompt_eval_tokens_total` | counter | client, model, backend — prefill time and the prompt tokens evaluated (cache hits excluded) |
| `llmherd_affinity_decisions_total` | counter | result — `hit` (a conversation stayed on its backend) / `moved` (it went elsewhere) |
| `llmherd_cache_scheduling_total` | counter | action — `held_back` (a KV-cache-cold conversation gave its turn to a cache-hot one), `reserved_first` (a session's follow-up went ahead of other waiting users inside its slot reservation), `slot_held` (a finished turn kept its slot free for the session's follow-up), `hold_used` (the follow-up took its held slot), `hold_expired` (the hold ran out first) or `new_deferred` (a large first prompt gave way to a cache-hot turn) |
| `llmherd_low_sessions_total` | counter | action — `admitted` (a low session started on a quiet backend), `denied` (a low session was parked: backend busy now or over the last 30 min), `evicted` (a waiting normal-or-above request evicted a running low session) |
| `llmherd_audit_scanned_total` / `llmherd_audit_dropped_total` | counter | turns the security audit judged; turns its queue had no room for (the audit fell behind rather than hold anything) |
| `llmherd_audit_flags_total` | counter | kind (`injection` `exfil` `recon` `privesc` `harm`) — suspicious-activity flags raised; mark-only, nothing was ever blocked |
| `llmherd_audit_backend_down_seconds_total` | counter | seconds the audit backend was not answering and the audit ran scanner-only |
| `llmherd_generation_speed_tokens_per_second` | histogram | model, backend — one observation per finished request |
| `llmherd_queue_depth`, `llmherd_queue_oldest_seconds` | gauge | client, model — waiting requests and the age of the oldest |
| `llmherd_requests_in_flight`, `llmherd_client_fair_share_score` | gauge | client |
| `llmherd_active_requests`, `llmherd_active_oldest_seconds`, `llmherd_active_generated_tokens`, `llmherd_active_prefilling`, `llmherd_active_generation_seconds` | gauge | client, key, model, backend — requests in progress right now (live speed = generated tokens / generation seconds) |
| `llmherd_backend_free_slots` | gauge | backend — requests it could start now (0 while offline or loading a model) |
| `llmherd_backend_max_concurrency` | gauge | backend, source — its capacity; `source` is `detected` (slots the backend reports) or `config` |
| `llmherd_model_max_concurrency` | gauge | model — `models[].max_concurrent_requests` |
| `llmherd_client_info` | gauge (=1) | client, registered, disabled, vip, boost |
| `llmherd_backend_up`, `llmherd_backend_requests_in_flight`, `llmherd_backend_max_concurrency`, `llmherd_backend_models`, `llmherd_model_loaded`, `llmherd_backend_model_requests_in_flight` | gauge | backend (, api_type / state / model) |
| `llmherd_model_control_operations_total` | counter | backend, model, action, result |
| `llmherd_clients`, `llmherd_blocked`, `llmherd_model_policy_rules`, `llmherd_model_policy_mode`, `llmherd_queued_bytes`, `llmherd_request_log_dropped_total`, `llmherd_build_info`, `llmherd_start_time_seconds` | various | — |

**Cache waste.** `llmherd_cache_waste_seconds_total` (counter; client, model, backend) is the prefill time lost re-evaluating a conversation's context after it was evicted from a backend's KV cache. The waste share is `rate(llmherd_cache_waste_seconds_total[5m]) / rate(llmherd_prompt_seconds_total[5m])`; only backends that report per-request prefill telemetry contribute.

**Tokens** are counted live while a response streams (each chunk carrying generated text counts one, so runs in progress show up in `tokens_total` and the `active_*` gauges), then topped up to the exact figure when the response ends. The exact figure is read from the end of each response: OpenAI/llama.cpp `usage`, Ollama `prompt_eval_count`/`eval_count`, and for llama.cpp streams (which send no `usage` unless asked) the final chunk's `timings` (`cache_n + prompt_n` prompt, `predicted_n` completion). Other OpenAI-style streams only carry usage when the client asks for it (`"stream_options": {"include_usage": true}`); without it nothing is counted for that request.

**Speed** uses the backend's own timings when it reports them (llama.cpp `timings.prompt_ms` / `predicted_ms`, Ollama `prompt_eval_duration` + `load_duration` / `eval_duration`). Otherwise generation time is measured from the first streamed token to the end of the response. Per-stream decode speed is `rate(generation_tokens_total) / rate(generation_seconds_total)`, the speed one user sees; `rate(tokens_total{kind="completion"})` is a backend's total throughput across parallel streams.

Useful queries:

```promql
sum by (client) (rate(llmherd_requests_total{outcome="ok"}[5m]))          # requests/s per client
sum by (model) (rate(llmherd_tokens_total{kind="completion"}[5m]))         # generated tokens/s per model
sum by (client, model) (increase(llmherd_tokens_total[24h]))               # daily usage matrix
histogram_quantile(0.95, sum by (le, client) (rate(llmherd_queue_wait_seconds_bucket[5m])))
sum by (outcome) (rate(llmherd_requests_total{outcome!="ok"}[5m]))         # failures by kind
sum by (backend) (rate(llmherd_generation_tokens_total[5m])) / sum by (backend) (rate(llmherd_generation_seconds_total[5m]))  # tok/s per stream
histogram_quantile(0.95, sum by (le, backend) (rate(llmherd_time_to_first_token_seconds_bucket[5m])))   # TTFT p95
```
