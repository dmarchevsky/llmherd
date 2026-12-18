# slot-leases Specification

## Purpose

When a turn may run on a lease-scheduled engine: a slot is leased to a session for a whole run, survives tool waits, and is taken back only when the gain beats the re-prefill cost. Five priority classes interact through lease finding, throttling, and eviction; every queued request can say why it waits.

Class names in this capability name the policy decision fields, never a bare label: "class ≤ requester" means the victim's `level` ≤ the requester's `level`; "never `top`" means no victim at or above the requester's level or holding the matching capability.

## Where it lives

`src/scheduler/` (new module: engine and lease state, ranking, finding, policy application, prediction, prefill gate) driven from the dispatch loop in `src/dispatcher.rs`; turn-boundary events arrive from the response stream handling there.

## Requirements

### Requirement: Slot lease state machine

Every slot of a lease-scheduled engine SHALL hold one lease in one of four states: `FREE` (no lease; resident KV may be warm), `ACTIVE` (the holder's turn is generating), `HELD` (holder in a tool wait, carrying `expected_return_at` and a hard deadline, from `default_tool_timeout_s` when no timeout is known), or `PARKED` (run ended or deadline passed; protected for `park_grace_s[class]`). Normal transitions keep the holder's KV warm; steal, preemption, eviction and disconnect end the lease.

#### Scenario: Tool wait keeps the lease

- **WHEN** a turn of a leased session completes with tool calls
- **THEN** the lease becomes `HELD` with `expected_return_at` and `hard_deadline = started_at + timeout + network_grace_s`, the single turn timeout from the tool-wait prediction, and the slot counts as busy for other admissions

#### Scenario: Hard deadline parks the lease

- **WHEN** a `HELD` lease passes its hard deadline
- **THEN** the lease becomes `PARKED`: the holder's next turn takes it back under the parked-holder rule, and once its grace passes a queued request may take the slot

#### Scenario: Disconnect frees the lease

- **WHEN** the harness of a leased session disconnects
- **THEN** the lease becomes `FREE`; `resident_session` stays set until another session leases the slot or the warm estimate marks it cold

### Requirement: Parked holder takes back its own lease

A session whose lease is `PARKED` and not yet taken SHALL be treated as a lease holder: its next turn re-leases that slot without queueing, subject only to top throttling, the prefill gate, and — when the turn is a run start of a yielding class (`low`, `background`) — its admission rules. After the park grace passes, the slot may be taken by another request under the finding order.

#### Scenario: Return inside grace skips the queue

- **WHEN** a normal session sends its new run while its lease is PARKED within grace and another request is queued for that slot
- **THEN** the holder's turn takes its own slot and the queued request stays waiting

#### Scenario: Parked low run still passes admission

- **WHEN** a parked `low` session sends a new run start while its engine fails low's admission
- **THEN** the run waits at its throttle boundary even though its parked lease is untouched

### Requirement: Session states

Each session SHALL be tracked in one of four states: `ACTIVE` (a turn is in flight on the engine), `TOOL_WAIT` (the last response had tool calls; the next turn returns with results), `IDLE` (the last turn had none; the run ended), `QUEUED` (a request arrived and waits at the proxy). Run-start detection SHALL use `IDLE`.

#### Scenario: Idle means the next prompt starts a run

- **WHEN** a session in `IDLE` sends a request
- **THEN** it is a run start, whatever lease state its slot holds

### Requirement: Event-driven scheduling pass

After every event that touches an engine (request, response, streaming progress, disconnect) the scheduler SHALL run one pass on it, and a timer SHALL fire at the nearest deadline or grace expiry so time-based transitions happen without traffic. Each pass updates load signals, expires leases, applies top handling, marks evictions, dispatches lease holders' turns, ranks and dispatches the rest, then runs every give-up path — `429` answers and error events per the harness give-up rules.

#### Scenario: Expiry without traffic

- **WHEN** a `HELD` lease's deadline passes while no request arrives
- **THEN** the park timer fires, the lease becomes `PARKED`, and a queued request may take the slot

### Requirement: Queue ranking

Queued requests without a lease SHALL be ranked by, in order: higher policy `level` first; a mid-run continuation before a run start within a class; warm before cold; lower weighted tenant usage (`tenant_usage / fairness_weight` within the request's `fairness_group`) first; then arrival time. A run start is a request from a new session or one whose previous response had no tool calls — including when the session still holds a `PARKED` lease.

#### Scenario: Mid-run ranks above new run

- **WHEN** a mid-run turn and a new-run turn of the same class wait for one slot
- **THEN** the mid-run turn takes the slot

#### Scenario: Warm beats fairness

- **WHEN** a cold request of a tenant with less usage and a warm request of a busier tenant of the same class contend for one slot
- **THEN** the warm request dispatches first

#### Scenario: New prompt after run end is a run start

- **WHEN** a session whose last response had no tool calls sends a new prompt while holding a PARKED lease
- **THEN** the request is a run start: it faces admission and yields to mid-run turns of its class; a request whose body answers a tool call (last message a tool result) is instead mid-run

### Requirement: Slot finding order

A queued request needing a slot SHALL take the first acceptable candidate: a `FREE` slot (preferring one whose resident KV is the requester's, else the oldest resident KV); a `PARKED` lease past its grace or within grace of a lower class (lowest class, then oldest park); a `HELD` lease that passes the steal test; otherwise it stays queued and a lower-ranked request MAY still take a slot this one may not.

#### Scenario: Warm resident wins the free slot

- **WHEN** two `FREE` slots exist and one still holds the requester's KV
- **THEN** the requester leases that slot instead of a cold one

#### Scenario: A cheaper request fits while a pricier one waits

- **WHEN** the top-ranked request may not steal any `HELD` lease but a lower-ranked one may
- **THEN** the lower-ranked request is granted the slot

### Requirement: Steal test bounds lease taking

A request SHALL take a `HELD` lease of session v (never `top`, class ≤ requester) only when `T_rem(v) ≥ k · T_stall(ctx_v) + T_min_steal`, with k = 0 for a higher class taking a `low` or `background` hold, k = `k_high` (2) for `high` against `normal`, and k = `k_same` (5) within a class. `background` SHALL never take a `HELD` lease. `T_stall(P) = P / measured prefill rate`.

#### Scenario: Short wait is not stealable

- **WHEN** a `normal` session in a tool wait is expected back in 60 s with a 60k context and another `normal` waits
- **THEN** the waiting request keeps its place because 60 s < 5 × 60 + 30 s

#### Scenario: Background never steals

- **WHEN** a background request waits and a background peer's HELD lease looks long enough
- **THEN** the lease is not stolen and the request stays queued

### Requirement: Borrowed leases return the slot

A stolen lease SHALL be marked `borrowed_from = v`. When v returns: if any engine slot is `FREE` or reclaimable by v's class, v SHALL take it and the borrower keeps its slot; otherwise v SHALL rank first among queued requests of its class and reclaim the borrowed slot at the borrower's next turn boundary, the borrower going cold and re-queued mid-run. The lender's penalty SHALL be capped at one re-prefill plus at most the remainder of one borrower turn.

#### Scenario: Lender reclaims at the turn boundary

- **WHEN** v returns with no free slot and the borrower's turn is generating
- **THEN** v is first in its class queue and takes the slot when that turn ends, the borrower re-queued mid-run and cold

### Requirement: Anti-thrash guards

A session re-admitted after an eviction SHALL be immune from steal for `evict_immunity_s` (600 s); the immunity does not exempt it from `low`/`background` eviction. Each engine SHALL keep an eviction budget of `max_evictions_per_10min` (3) counted over scheduler evictions and steals alike, not applied to `top`; while exhausted, contending requests wait instead of evicting.

#### Scenario: Budget blocks a fourth eviction

- **WHEN** an engine already evicted 3 non-top sessions within 10 minutes and one more slot contention appears
- **THEN** the contending request stays queued with stall reason `eviction_budget`

#### Scenario: Immunity covers steal only

- **WHEN** a recently re-admitted `background` session is a cheap eviction victim for a normal contender
- **THEN** it is evicted normally; only steal requests decline it with `victim_immune`

### Requirement: Top takes any slot

A `top` session without a lease SHALL take the first available: a `FREE` slot; any lower-class `PARKED` (grace ignored); a lower-class `HELD` (background, low, normal, high; holder evicted at once); a lower-class `ACTIVE` (preempted at the end of its turn, top waits). Within a tier the smallest `ctx_tokens` goes first. `top` SHALL never preempt an equal or higher level, its `HELD` lease SHALL never be stolen, and after run end its slot stays reserved for `top_park_s`.

#### Scenario: Top preempts at the turn boundary

- **WHEN** all slots are `ACTIVE` with lower-class turns and a top request arrives
- **THEN** the chosen holder finishes its current turn and the top request leases the slot; no generation is cut mid-turn

#### Scenario: Top park holds the slot

- **WHEN** a top session's run ends
- **THEN** its lease stays reserved for `top_park_s` (900 s) against every lower-class request

#### Scenario: All slots at top level

- **WHEN** every slot is leased at `top` level or above
- **THEN** the new top request queues, ranked by tenant fairness within the level

### Requirement: Top throttles lower levels at the turn boundary

While any `top` turn is `ACTIVE` on the engine, every lower-level session's next turn SHALL wait at the proxy and no lower-level prefill SHALL start; `top_throttle` applies as `exclusive` (default) or `cap:n`. Turns already running finish; leases and caches stay. During a `top` tool wait lower work may run when `T_rem(top) ≥ top_release_min_s`, and a lower prefill only when `T_stall(P) ≤ T_rem(top) − top_prefill_margin_s`. Several top sessions share the engine normally.

#### Scenario: Engine goes quiet for top

- **WHEN** a top turn is generating and lower sessions' turns finish
- **THEN** their following turns wait at the proxy until the top turn ends or its tool wait releases the engine

### Requirement: Low and background admission

`low` and `background` runs SHALL start or resume only while their admission holds, checked at every run start: `low` — B ≤ H, L_short < S/2, L_long(τ) < S/2; `background` — no `normal`-or-higher turn ACTIVE, B ≤ H and both averages < S/4. Cold adds a stall bound: `background_prefill_max_stall_s` for `background`; for `low`, `low_prefill_max_stall_s` unless no `normal`-or-higher turn is ACTIVE, which waives it. Throttled means no new run and no resumption; current-run turns continue.

#### Scenario: Load signals

- **WHEN** an admission check runs
- **THEN** B counts ACTIVE and HELD leases; L_short is a 60 s EWMA of B; L_long is a bank of 5–60 min EWMAs; τ is the smallest bank value ≥ clamp(2 × typical run duration, class range) — typical duration an EWMA of the session's past runs, `default_run_s` when unknown (low 5–30 min, background 10–60 min); a `low` contender counts in B and L and so can throttle background at the run boundary

#### Scenario: τ follows the typical run

- **WHEN** a low session's typical run duration is 4 minutes
- **THEN** τ = 10 min (the smallest bank value ≥ 8 min)

#### Scenario: Busy engine shuts background out

- **WHEN** a `normal` turn is generating and a background run tries to start
- **THEN** the run stays at its throttle boundary with stall reason `higher_active`

#### Scenario: Burst of short sessions does not lock the gate

- **WHEN** ten 5 s runs pass through an idle engine in an hour
- **THEN** L_long barely moves and background admissions remain allowed

#### Scenario: One-slot engine

- **WHEN** an engine has a single slot (H = 0)
- **THEN** `low` runs only when the engine is empty and was busy less than half the time, and `background` only below a quarter

### Requirement: KV headroom margin

A `low` or `background` run SHALL be admitted only when its new reservation (cold: context plus max_tokens; warm: expected growth) fits the engine's KV headroom minus a per-class margin `kv_margin[c] = max(floor, (1 + slack) × Σ expected growth of warm normal-or-higher sessions)`; otherwise only if every conversation the LRU model would forget is permitted: `low` may forget only `low` or `background` conversations, `background` only `background`. Fallback mode skips the KV rule.

#### Scenario: Margin protects warm normal growth

- **WHEN** a background run's reservation would eat the headroom reserved for warm higher sessions' expected growth
- **THEN** the run waits with stall reason `kv_headroom` unless only background conversations would be forgotten

#### Scenario: Low may forget background

- **WHEN** a low run fits only if a warm background conversation is forgotten
- **THEN** the run is admitted; if the model would forget a warm normal conversation instead, it waits

### Requirement: Eviction conditions, victim and resume

`low` SHALL be evicted on slot contention with a normal-or-higher request; `background` also on compute contention (a normal-or-higher turn ACTIVE and B_act > H). Conditions recheck at the evictee's turn boundary (immediately if in a tool wait); if cleared, nothing happens. One victim per contending request, lowest class first. A `low` contender never triggers `background`'s eviction. Eviction does not remove the cache: a session resumes warm while the warm estimate holds, else cold.

#### Scenario: Exactly one victim per contender

- **WHEN** a third normal request arrives to an engine holding two normal and two low sessions on 4 slots
- **THEN** exactly one low session is evicted at its turn boundary and the other keeps its lease

#### Scenario: What slot contention means

- **WHEN** eviction conditions are checked
- **THEN** slot contention is a queued request finding no `FREE` slot and no `PARKED` lease it may take while some slot is leased to a session of lower level

#### Scenario: Victim order

- **WHEN** a contender must evict and candidates span classes and states
- **THEN** the victim is the lowest class, preferring one in a tool wait, then the smallest context, then the latest run start

#### Scenario: Cleared conditions cancel eviction

- **WHEN** a session marked for eviction reaches its turn boundary after the contention ended
- **THEN** the eviction is dropped and the session keeps its lease

### Requirement: Tool-wait prediction

At a response with tool calls the proxy SHALL predict the wait: timeout = the `X-Tool-Timeout` of the request that produced this response, else `default_tool_timeout_s` (600 s); base = a per-(session, tool) median with ≥3 samples, else the per-tool global median, else `default_short_s`; `T_pred = min(timeout, base)`; T_rem grows with elapsed time (Lindy, `lindy_factor`) capped at the deadline. Completed waits are recorded per session and per tool; disconnects and deadline passes are not.

#### Scenario: Long-tool-prone session raises the base

- **WHEN** a session has any past wait over `long_threshold_s` (120 s) and the timeout reaches it
- **THEN** base rises to `ratio × timeout`, ratio the session's median observed-over-timeout share of its long waits (0.5 default)

#### Scenario: Unknown tool gets the short default

- **WHEN** a session runs a tool with no history and no timeout header
- **THEN** the prediction is 5 s and the hard deadline comes from `default_tool_timeout_s`, so a dead harness cannot pin a slot forever

#### Scenario: Long wait grows its estimate

- **WHEN** a predicted 5 s wait has been running 40 s within a 300 s timeout
- **THEN** T_rem is 40 s (Lindy growth over the elapsed time, under the deadline cap) so the lease can be judged for stealing

### Requirement: Prefill gate

Dispatches whose uncached prompt exceeds `prefill_small_tokens` SHALL pass a per-engine gate: one prefill at a time, ordered by rank; blocked while a `top` turn is ACTIVE (unless the prefill is top; during a top tool wait only within its margin rule); for unboosted `low`/`background` only when no normal-or-higher turn is ACTIVE or the stall is under `low_prefill_max_stall_s`. A gated request keeps its slot assignment; after `prefill_gate_max_wait_s` it passes anyway, except under the top rule.

#### Scenario: Big prefill serialized

- **WHEN** two cold sessions with 100k prompts are admitted together
- **THEN** their prefills run one at a time on that engine, ordered by rank

### Requirement: Low boost when starved

A `low` session SHALL be boosted to `normal` for exactly one run when its last run started more than `low_boost_after_s` (4 h) ago and a run-start request is queued. The boost is decided at run start, stored on the run, dropped at run end, and resets the clock. A boosted run is still preempted by `top` and ignores `X-Max-Queue-Seconds`. `background` is never boosted. Tenant usage is charged to the group of the unboosted decision.

#### Scenario: Starved low gets one normal run

- **WHEN** a low session whose last run began 5 h ago queues a new run
- **THEN** that run ranks and is protected as `normal`, and the next boost needs another full period

### Requirement: Stall reasons on queued requests

Every queued request SHALL carry exactly one stall reason — the first check that kept it from dispatch in the latest pass, under the fixed check order of the scenario below — with the numbers behind it. A previously evicted request additionally carries `evicted_at`. The dashboard API SHALL expose code, label and numbers per waiting request.

#### Scenario: One reason with numbers

- **WHEN** a low request waits because the busy-slot average exceeds its limit
- **THEN** it reports `load_high` with B, L_short, L_long(τ) and the limit, and no second reason

#### Scenario: The fixed check order

- **WHEN** a pass declines to dispatch a queued request
- **THEN** the reason is the first failing check in: `engine_unavailable`; `top_throttle`; admission (`load_high`, `higher_active`, `cold_prefill_too_long`, `kv_headroom`); finding (`no_slot`, `slot_held_for_return`, `slot_parked`, `eviction_budget`, `victim_immune`, `waiting_turn_end`); prefill gate (`prefill_gate_top`, `prefill_gate`); `queued_behind`

#### Scenario: Fixed order decides between checks

- **WHEN** a request is blocked by both a running top turn and a failing admission
- **THEN** it reports `top_throttle`, the earlier check, and not the admission reason

### Requirement: Turn-boundary discipline

No scheduler action SHALL interrupt a turn mid-generation: eviction, preemption, steal reclaims and throttling take effect at turn boundaries. A turn of a lease holder SHALL be forwarded immediately, subject only to top throttling, the prefill gate, and — when the turn is a run start of a `low` or `background` session — its admission rules.

#### Scenario: Running turn finishes first

- **WHEN** a lower session is marked for eviction while its turn is generating
- **THEN** the generation completes and only then is the lease released
