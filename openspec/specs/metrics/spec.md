# metrics Specification

## Purpose

What the proxy exports for Prometheus — extended with the lease scheduler's own observability.

## Where it lives

`src/metrics.rs`, fed from `src/scheduler/`.

## Requirements

### Requirement: Prometheus endpoint with optional token

`GET /metrics` SHALL serve Prometheus text format and stay outside the proxy-key auth rule; `settings.metrics_token` (or `LLMHERD_METRICS_TOKEN`) SHALL make it require `Authorization: Bearer <token>`, empty meaning open.

#### Scenario: Token guard bites

- **WHEN** `metrics_token` is set and a scraper calls `/metrics` without the bearer token, then with it
- **THEN** the keyless scrape gets `401` and the tokened scrape gets `200`

### Requirement: Label caps protect cardinality

The `tenant` and `model` label values SHALL each keep at most 200 distinct values, later ones collapsing to `other`, and label values SHALL be Prometheus-escaped.

#### Scenario: Churning identities do not explode the series set

- **WHEN** more than 200 distinct tenants report traffic
- **THEN** the surplus renders under `other` instead of new series

### Requirement: Token usage is read from every response shape

Token counts SHALL be taken from OpenAI `usage`, Ollama `prompt_eval_count`/`eval_count`, and llama.cpp stream `timings` when present; while a stream runs each chunk carrying generated text SHALL count as one live estimate, topped up to the exact figure when the response ends.

#### Scenario: Ollama stream reports exact usage at the end

- **WHEN** an Ollama generation finishes and reports eval counts
- **THEN** the counters hold the exact prompt/completion totals, not the estimate

### Requirement: Scheduling decisions are observable

The metrics SHALL expose the scheduler's own signals: affinity outcomes (`hit`/`moved`), cache-scheduling actions (`held_back`/`reserved_first`), queue depth and oldest-wait gauges, per-tenant in-flight and fair-share score, per-backend capacity with its `source` (`detected`/`config`), and per-model concurrency limits.

#### Scenario: Sticky routing can be tuned from the numbers

- **WHEN** operators read `llmherd_affinity_decisions_total`
- **THEN** hit-vs-moved ratios are available per outcome to guide `sticky_lag`

### Requirement: Cache waste is reported where it can be attributed

A `cache_waste_seconds` counter SHALL account prefill time lost to KV-cache evictions, contributed only by backends reporting per-request prefill telemetry, and SHALL render alongside the prompt totals the waste ratio divides by.

#### Scenario: Uninstrumented backends stay silent

- **WHEN** a backend reports no prefill telemetry
- **THEN** it contributes no waste series

### Requirement: Token usage is tallied per user, key, model and backend on disk

The proxy SHALL accumulate each served generation's input, output and cache-served prompt tokens into a usage ledger keyed by user (the queue identity), key label, model and backend; the ledger SHALL be persisted next to the activity journal, reloaded at startup, and SHALL NOT reset on a restart or an update; identities beyond its cardinality caps SHALL fold into `other`.

#### Scenario: Totals survive a restart

- **WHEN** a generation reporting 100 prompt tokens (40 newly evaluated) and 30 completion tokens is served and the proxy then restarts
- **THEN** the usage counted for that user, key, model and backend still includes 100 in (60 cached) / 30 out

#### Scenario: Cached tokens are the share the backend skipped

- **WHEN** a backend reports it evaluated only part of the prompt it was sent
- **THEN** the ledger counts the full prompt as input with the unevaluated remainder as cached (0 when the backend reports no split)

#### Scenario: Distinct backends and key labels stay distinct

- **WHEN** one user's requests are served by two backends under two key labels
- **THEN** each user × key × model × backend combination keeps its own tally so any grouping can sum across the rest

#### Scenario: Requests without usage add nothing

- **WHEN** a request is refused before dispatch, fails before any backend response, or its response carries no token counts
- **THEN** the ledger gains no tokens for it

### Requirement: Lease scheduler metrics are exported

Per engine and priority class the proxy SHALL export: waste for the configured windows and `waste_of_busy`, waste split by cause and `throttle_cost`, warm-estimate accuracy, queue wait p50 and p95, evictions with their stall seconds, steals with the rate of lenders returning before `expected_return_at` (prediction-miss rate), top decode tok/s, and slot utilisation split by ACTIVE, HELD, PARKED and FREE.

#### Scenario: Waste visible in Prometheus

- **WHEN** the operator scrapes /metrics after a lease-mode engine ran for an hour
- **THEN** waste windows, per-state slot utilisation and eviction counters are present with engine and class labels
