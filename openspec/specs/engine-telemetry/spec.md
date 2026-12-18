# engine-telemetry Specification

## Purpose

What the proxy learns about each engine — slots, KV pool state, forgetful counters, measured prefill and decode rates — and how it turns that into a warm/cold belief per session that calibrates itself.

## Where it lives

`src/scheduler/telemetry.rs` (polling client, rate meters, cache model) beside the lease state in `src/scheduler/`; existing probes extend `src/control.rs`; response-timing parsing reuses `src/metrics.rs` / `src/stats.rs`.

## Requirements

### Requirement: Engine telemetry polling

For lease-mode engines the proxy SHALL read the slot count from `GET /props` first, else `GET /health`, per-slot progress from `GET /slots`, and KV state from halogen `GET /cache` (pool positions and usage, `evicted`, entry counts, `held_regions`, waiting counters), polling every `telemetry_poll_s` (2 s). The gauge `llamacpp:kv_cache_usage` SHALL be stored as `kv_free_pct`, used only when `/cache` is unreachable; `pool.dropped` and `pool.cold_resorts` SHALL not be used.

#### Scenario: Stale counters keep the last good values

- **WHEN** `/cache` answers with `stale_s` set because a long prefill is running
- **THEN** the proxy keeps the last good counters, marks the warm estimate uncertain, and does not treat the counters as fresh

#### Scenario: Cache counters drive admission

- **WHEN** `/cache` answers with `stale_s` set while a long prefill runs
- **THEN** `low`/`background` admissions treat KV headroom as tight and fail the KV rule with `kv_headroom`, while display and the warm model keep the last-good counters

### Requirement: Measured engine rates

The proxy SHALL keep per-engine moving averages of `prefill_rate` (tokens/s during a prefill) and `decode_rate[n]` (engine total tokens/s at n active decode streams), seeded with the spec's default table (1 stream ≈67, 2 ≈74, 4 ≈90 tok/s; prefill ≈1000), and SHALL use the measured values for every stall and cost computation.

#### Scenario: Measured rate replaces the default

- **WHEN** an engine consistently decodes 4 streams at 76 tok/s in total
- **THEN** cost computations use 76 rather than the seeded 90

### Requirement: Cache model and warm capacity

The proxy SHALL keep an LRU model of each engine's warm sessions with their `ctx_tokens` against `kv_capacity_tokens`, mimicking the engine's forgetting rule (`HALOGEN_CACHE_EVICT=2`: a conversation's newest entry stays until about its own length of other tokens were read; plain LRU in fallback). Warm capacity SHALL be `min(W_pool, W_entries)`: `pool.positions` over the average reservation in `warm_window_s`; `max_entries` over the measured entries per conversation (7 until measured).

#### Scenario: Reservation and window details

- **WHEN** capacity inputs are computed
- **THEN** a reservation is context plus max_tokens, averaged over conversations held in `warm_window_s`, and the model recomputes continuously

#### Scenario: Capacity inputs measured

- **WHEN** `entries` / `held_regions` reports 6 entries per conversation
- **THEN** W_entries divides `max_entries` by the measured value, not the assumed 7

#### Scenario: Entry limit binds

- **WHEN** `W_entries` is the smaller limit
- **THEN** the dashboard says the prompt-cache entry limit binds and suggests `HALOGEN_CACHE_ENTRIES ≈ e × W_pool` using the smallest R̄ of the last day

### Requirement: KV mode and capacity source

The cache model's `kv_capacity_tokens` SHALL come from halogen `pool.positions`, else the configured value, else one context per slot. Engines carry `kv_mode`: `shared_pool` (halogen, default) or `slot_bound`; under `slot_bound` a session stays warm only while its owning slot is unchanged and not re-leased to another session.

#### Scenario: Slot-bound engine warmth is per slot

- **WHEN** a session's owning slot on a `slot_bound` engine has been re-leased and it returns
- **THEN** it is cold — the shared-pool LRU window does not apply

### Requirement: Engine assumptions are read or warned

Values the engine reports at runtime (`total_slots`, `pool.positions`, `max_entries`) SHALL always be read, never assumed. For startup-script values the proxy cannot read, it SHALL warn on the dashboard when it sees the symptom: `HALOGEN_PROMPT_CACHE` ≠ 2 shows as `cache_n` repeatedly landing on multiples of the prefill chunk instead of the previous prompt's end; `HALOGEN_CACHE_EVICT` ≠ 2 shows as the warm estimate repeatedly scoring below its target despite capacity shrinks.

#### Scenario: Prompt-cache misfit surfaces

- **WHEN** hits repeatedly end at prefill-chunk multiples
- **THEN** the engine card says `HALOGEN_PROMPT_CACHE` may not be 2

#### Scenario: Forgetting-rule misfit surfaces

- **WHEN** warm accuracy stays below target after repeated shrinks
- **THEN** the engine card says `HALOGEN_CACHE_EVICT` may not be 2

### Requirement: Self-calibrating warm estimate

A session SHALL be believed warm only when all hold: its last request ended with a cache hit; the sessions served on the engine since then, plus this one, fit `kv_capacity_tokens`; and on halogen the `evicted` growth leaves it inside the model's warm window of `held_regions`. The proxy SHALL score every guess against the next request and adjust the assumed capacity one conversation at a time toward 90% accuracy, never below one context and never above the measured `min(W_pool, W_entries)`.

#### Scenario: Guess scored and capacity shrunk

- **WHEN** warm guesses miss more often than 10% of requests
- **THEN** the assumed warm capacity shrinks one conversation at a time until accuracy returns to about 90%, never below one context

#### Scenario: Partial recovery counts as a miss

- **WHEN** a scored request was served from cache for less than half its prompt
- **THEN** the guess counts as a miss and drives the shrink

#### Scenario: Grow back is capped

- **WHEN** `warm_calib_streak` consecutive correct guesses follow a shrink
- **THEN** capacity grows back one conversation per streak, never above the measured `min(W_pool, W_entries)`

#### Scenario: Evicted growth is cross-checked twice

- **WHEN** `evicted` has grown since the session's last turn
- **THEN** the session counts warm only if it is not among the LRU model's oldest conversations and is among the most recently used `held_regions` the model counts as warm; older ones beyond that count are cold

### Requirement: Fallback mode for uninstrumented engines

For an engine without halogen telemetry the scheduler SHALL run the same scheduling in fallback mode: slot count from config else 1; token counts from `usage` and proxy-measured time to first token; KV-usage checks skipped and counted as passing; the warm estimate from the cache model and timing alone.

#### Scenario: Plain llama.cpp engine schedules anyway

- **WHEN** a lease-mode engine (explicit `scheduler: lease`) answers `/props` but not `/cache`
- **THEN** admissions skip the KV headroom rule and warm/cold uses timing evidence only
