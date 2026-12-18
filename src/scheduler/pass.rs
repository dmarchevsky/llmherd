//! The event-driven scheduling pass: one `schedule` run per engine event
//! (request, response, streaming progress, disconnect) and per timer expiry
//! (spec `slot-leases`, "Event-driven scheduling pass").
//!
//! Order of one pass: update load signals → expire leases → top handling →
//! mark evictions → dispatch lease holders' turns → rank and dispatch the
//! queue → give-up answers. Stages that land in later slices sit behind hooks
//! that allow by default; the dispatcher wiring (slice 2.5) owns the tokio
//! timer and sleeps until [`next_wakeup`].

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};
use crate::scheduler::lease::{self, FindingBlock};
use crate::scheduler::telemetry::SEED_PREFILL_TOK_S;

/// One request waiting for a slot. The dispatcher builds it when a request
/// arrives (`run_start` from `is_run_start_with_body`, `warm` from the warm
/// estimate) and pushes it onto [`Engine::queue`].
#[derive(Clone, Debug)]
pub struct QueuedRequest {
    /// Session the request belongs to.
    pub session: SessionId,
    /// Tenant the request is billed to (fairness ledger key).
    pub tenant: String,
    /// Fairness group inside the tenant.
    pub fairness_group: String,
    /// When the request arrived at the proxy.
    pub arrived_at: Instant,
    /// A continuation of a live run (answers a tool call).
    pub mid_run: bool,
    /// A run start: new session, or the previous response had no tool calls —
    /// even when the session still holds a `PARKED` lease.
    pub run_start: bool,
    /// Whether the warm estimate believes the prompt is cached.
    pub warm: bool,
    /// `X-Max-Queue-Seconds` give-up bound, when the harness sent one.
    pub max_queue_s: Option<Duration>,
    /// Lender reclaim: ranks first within its class (spec "Borrowed leases
    /// return the slot", path 2).
    pub reclaim: bool,
}

/// Every stall code of the spec's fixed check order. `engine_unavailable`,
/// `top_throttle`, admission codes, the finding codes, the prefill-gate codes
/// and the `queued_behind` catch-all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StallReason {
    EngineUnavailable,
    TopThrottle,
    LoadHigh,
    HigherActive,
    ColdPrefillTooLong,
    KvHeadroom,
    NoSlot,
    SlotHeldForReturn,
    SlotParked,
    EvictionBudget,
    VictimImmune,
    WaitingTurnEnd,
    PrefillGateTop,
    PrefillGate,
    QueuedBehind,
}

impl StallReason {
    /// Code as the dashboard API reports it.
    pub fn code(self) -> &'static str {
        match self {
            StallReason::EngineUnavailable => "engine_unavailable",
            StallReason::TopThrottle => "top_throttle",
            StallReason::LoadHigh => "load_high",
            StallReason::HigherActive => "higher_active",
            StallReason::ColdPrefillTooLong => "cold_prefill_too_long",
            StallReason::KvHeadroom => "kv_headroom",
            StallReason::NoSlot => "no_slot",
            StallReason::SlotHeldForReturn => "slot_held_for_return",
            StallReason::SlotParked => "slot_parked",
            StallReason::EvictionBudget => "eviction_budget",
            StallReason::VictimImmune => "victim_immune",
            StallReason::WaitingTurnEnd => "waiting_turn_end",
            StallReason::PrefillGateTop => "prefill_gate_top",
            StallReason::PrefillGate => "prefill_gate",
            StallReason::QueuedBehind => "queued_behind",
        }
    }

    /// Human label for the stall badge.
    pub fn label(self) -> &'static str {
        match self {
            StallReason::EngineUnavailable => "engine unavailable",
            StallReason::TopThrottle => "engine reserved for top",
            StallReason::LoadHigh => "engine load too high",
            StallReason::HigherActive => "normal-or-higher work active",
            StallReason::ColdPrefillTooLong => "cold prefill would stall too long",
            StallReason::KvHeadroom => "no KV headroom",
            StallReason::NoSlot => "no slot free",
            StallReason::SlotHeldForReturn => "slot held for its return",
            StallReason::SlotParked => "slot parked for its holder",
            StallReason::EvictionBudget => "eviction budget spent",
            StallReason::VictimImmune => "victim is eviction-immune",
            StallReason::WaitingTurnEnd => "waiting for a turn end",
            StallReason::PrefillGateTop => "prefill waits behind a top turn",
            StallReason::PrefillGate => "prefill gate busy",
            StallReason::QueuedBehind => "queued behind higher work",
        }
    }
}

/// The one stall a queued request carries after a pass: first failing check,
/// with the numbers behind it.
#[derive(Clone, Debug)]
pub struct Stall {
    /// The first failing check.
    pub reason: StallReason,
    /// Tooltip numbers, label → value.
    pub nums: Vec<(&'static str, String)>,
}

/// Verdict of the admission hook for a yielding-class run start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admit {
    /// The run may start.
    Allow,
    /// The run waits, with this admission code.
    Deny(StallReason),
}

/// Verdict of the prefill-gate hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The prefill may start.
    Pass,
    /// The prefill waits, with this gate code.
    Block(StallReason),
}

/// Hooks for stages that land in later slices. Every default allows, so the
/// pass is complete for this slice's scope.
pub trait PassHooks {
    /// Top slot taking and park reservation — `top.rs`, slice 5.
    fn top_handling(&self, _engine: &mut Engine, _now: Instant) {}

    /// Mark evictions for contending requests — `admit.rs`, slice 6.
    fn mark_evictions(&self, _engine: &mut Engine, _now: Instant) {}

    /// Top throttling — `top.rs`, slice 5: may this request's next turn run
    /// while top work is on the engine? `true` = it waits.
    fn top_throttle(&self, _engine: &Engine, _req: &QueuedRequest, _class: Class) -> bool {
        false
    }

    /// `low`/`background` run-start admission — `admit.rs`, slice 6.
    fn admit_run_start(
        &self,
        _engine: &Engine,
        _req: &QueuedRequest,
        _class: Class,
    ) -> Admit {
        Admit::Allow
    }

    /// Prefill gate — `gate.rs`, slice 7: may this dispatch's prefill start?
    fn prefill_gate(&self, _engine: &Engine, _req: &QueuedRequest, _class: Class) -> Gate {
        Gate::Pass
    }
}

/// All hooks at their defaults: top/admission/gate stages not built yet allow.
pub struct AllowAll;

impl PassHooks for AllowAll {}

/// What the pass did, and the sink it did it to. The dispatcher (slice 2.5)
/// implements this over its SSE sessions; tests collect into a vec.
pub trait PassSink {
    /// Forward the session's turn to `slot` now.
    fn dispatch(&mut self, session: &str, slot: usize);

    /// The request waits with exactly this one stall reason.
    fn stall(&mut self, session: &str, stall: Stall);

    /// Give-up answer for a request past `max_queue_s` — the 429 + `Retry-After`
    /// and give-up error events land with `harness.rs`, slice 8. The stub only
    /// reports the intent; the request stays queued until then.
    fn give_up(&mut self, session: &str, status: u16, nums: Vec<(&'static str, String)>) {
        let _ = (session, status, nums);
    }
}

/// Decayed lease-seconds of one (tenant, fairness_group): the fairness stub
/// until `policy.rs` (slice 3) wires it end to end. Half-life decay means a
/// tenant that has been busy lately pays for it, and an idle tenant is back at
/// zero after a few half-lives.
#[derive(Clone, Debug)]
pub struct LeaseUsage {
    /// Decayed lease-seconds held so far.
    pub seconds: f64,
    /// When the value was last folded forward.
    pub last: Instant,
}

impl LeaseUsage {
    /// A tenant-group that has not leased yet.
    pub fn new(now: Instant) -> Self {
        LeaseUsage {
            seconds: 0.0,
            last: now,
        }
    }

    /// Fold the clock forward: `seconds ×= 0.5^(dt / half_life)`.
    pub fn decay_to(&mut self, now: Instant, half_life_s: f64) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt > 0.0 && half_life_s > 0.0 {
            self.seconds *= 0.5f64.powf(dt / half_life_s);
            self.last = now;
        }
    }
}

/// Lease-seconds per (tenant, fairness_group) with a half-life decay
/// (`fair_half_life_s`). Per engine *pool* per the design (D3); one engine's
/// pass reads and charges it.
#[derive(Clone, Debug, Default)]
pub struct FairnessLedger {
    entries: HashMap<(String, String), LeaseUsage>,
    weights: HashMap<String, f64>,
    clock: Option<Instant>,
}

impl FairnessLedger {
    /// An empty ledger.
    pub fn new() -> Self {
        FairnessLedger::default()
    }

    /// Seen entries, for tests and the dashboard.
    pub fn entries(&self) -> &HashMap<(String, String), LeaseUsage> {
        &self.entries
    }

    /// Set a fairness group's weight (default 1.0; `policy.rs` sets real
    /// weights in slice 3).
    pub fn set_weight(&mut self, group: &str, weight: f64) {
        self.weights.insert(group.to_string(), weight);
    }

    /// The group's fairness weight, never below a hair of zero.
    pub fn weight(&self, group: &str) -> f64 {
        self.weights.get(group).copied().unwrap_or(1.0).max(1e-9)
    }

    /// Charge `dt` since the last call to every busy (tenant, group): the
    /// ACTIVE + HELD holders. The dispatcher calls this whenever lease state
    /// moves; half_life_s is `fair_half_life_s`.
    pub fn charge_busy(&mut self, busy: &[(String, String)], now: Instant, half_life_s: f64) {
        let dt = self
            .clock
            .map(|c| now.saturating_duration_since(c).as_secs_f64())
            .unwrap_or(0.0);
        self.clock = Some(self.clock.map_or(now, |c| c.max(now)));
        if dt <= 0.0 {
            return;
        }
        for key in busy {
            let e = self
                .entries
                .entry(key.clone())
                .or_insert_with(|| LeaseUsage::new(now));
            e.decay_to(now, half_life_s);
            e.seconds += dt;
        }
    }

    /// The (tenant, group)'s decayed lease-seconds at `now`.
    pub fn usage(&mut self, tenant: &str, group: &str, now: Instant, half_life_s: f64) -> f64 {
        let e = self
            .entries
            .entry((tenant.to_string(), group.to_string()))
            .or_insert_with(|| LeaseUsage::new(now));
        e.decay_to(now, half_life_s);
        e.seconds
    }

    /// Weighted usage: `tenant_usage / fairness_weight` — the rank key's term.
    pub fn share(&mut self, tenant: &str, group: &str, now: Instant, half_life_s: f64) -> f64 {
        let usage = self.usage(tenant, group, now, half_life_s);
        usage / self.weight(group)
    }
}

/// The queue ranking key: higher `level` first, lender reclaims first in
/// class, a mid-run continuation before a run start, warm before cold, lower
/// weighted tenant usage first, then arrival. `rank_key` is exposed so the
/// dashboard and tests can reproduce the order.
pub fn rank_key(
    ledger: &mut FairnessLedger,
    engine: &Engine,
    req: &QueuedRequest,
    now: Instant,
) -> (u8, bool, bool, bool, u64, Instant) {
    let class = engine
        .sessions
        .get(&req.session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal);
    let half = engine.settings.fair_half_life_s as f64;
    let usage = (ledger.share(&req.tenant, &req.fairness_group, now, half) * 1_000_000.0)
        .clamp(0.0, u64::MAX as f64) as u64;
    (
        u8::MAX - class.level(),
        !req.reclaim,
        !req.mid_run,
        !req.warm,
        usage,
        req.arrived_at,
    )
}

/// Outcomes of one pass.
#[derive(Clone, Debug, Default)]
pub struct PassOutcome {
    /// Session → slot leases granted this pass.
    pub dispatched: Vec<(SessionId, usize)>,
    /// The one stall assigned to each request left queued, in queue order.
    pub stalls: Vec<(SessionId, Stall)>,
    /// Sleep this long to the next lease/grace expiry (engine timer).
    pub wake_after: Option<Duration>,
}

/// Sleep until the nearest deadline or grace expiry — the per-engine timer's
/// wake-up (no tokio task yet; slice 2.5 wires it).
pub fn next_wakeup(engine: &Engine, now: Instant) -> Option<Duration> {
    engine.time_to_next_expiry(now)
}

/// `T_stall` for finding and the steal test: tokens over the measured prefill
/// rate. The dispatcher passes `EngineRates::t_stall` once wired; until then
/// the seeded rate (1000 tok/s) is the number the spec's examples assume.
pub fn default_stall(tokens: f64) -> f64 {
    tokens / SEED_PREFILL_TOK_S
}

/// Run one scheduling pass on `engine` at `now`. See the module docs for the
/// order; every declined request gets exactly one stall reason.
pub fn schedule(
    engine: &mut Engine,
    ledger: &mut FairnessLedger,
    hooks: &dyn PassHooks,
    now: Instant,
    sink: &mut dyn PassSink,
) -> PassOutcome {
    let mut out = PassOutcome::default();
    // 1. Load signals forward.
    engine.note_lease_change(now);
    // 2. Time-based transitions: HELD past deadline → PARKED.
    lease::expire_leases(engine, now);
    // 3. Top handling (top.rs, slice 5).
    hooks.top_handling(engine, now);
    // 4. Mark evictions for contending requests (admit.rs, slice 6).
    hooks.mark_evictions(engine, now);

    if engine.s() == 0 {
        for req in engine.queue.iter() {
            stall(sink, &mut out, &req.session, StallReason::EngineUnavailable, vec![("slots", "0".to_string())]);
        }
        emit_stalls(sink, &out);
        out.wake_after = next_wakeup(engine, now);
        return out;
    }

    let stall_fn = default_stall;
    let mut queue: Vec<QueuedRequest> = engine.queue.drain(..).collect();

    // 5. Lease holders' turns go straight through, subject only to top
    //    throttling, the prefill gate, and — for a yielding-class run start —
    //    admission (spec "Turn-boundary discipline"). Parked holders take
    //    their own slot without queueing.
    let mut rest: Vec<QueuedRequest> = Vec::with_capacity(queue.len());
    let mut holders: Vec<QueuedRequest> = Vec::new();
    for req in queue.drain(..) {
        let held_or_parked = lease::parked_holder(engine, &req.session)
            .or_else(|| lease::held_holder(engine, &req.session));
        if held_or_parked.is_some() {
            holders.push(req);
        } else {
            rest.push(req);
        }
    }
    for mut req in holders.drain(..) {
        let slot = lease::parked_holder(engine, &req.session)
            .or_else(|| lease::held_holder(engine, &req.session))
            .expect("holder slot chosen above");
        match grant(engine, hooks, &mut req, slot, now, sink, &mut out) {
            Grant::Stalled => {
                rest.push(req);
            }
            Grant::Done => {}
        }
    }

    // 6. Rank the remaining queue and walk it in order: a cheaper request may
    //    take a slot the pricier one may not.
    let mut keyed: Vec<(u8, bool, bool, bool, u64, Instant, QueuedRequest)> = rest
        .drain(..)
        .map(|req| {
            let (a, b, c, d, e, f) = rank_key(ledger, engine, &req, now);
            (a, b, c, d, e, f, req)
        })
        .collect();
    keyed.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
            .then(a.4.cmp(&b.4))
            .then(a.5.cmp(&b.5))
    });

    let mut requeue: VecDeque<QueuedRequest> = VecDeque::new();
    let mut victims: Vec<QueuedRequest> = Vec::new();
    let mut dispatched_now = false;
    for (_a, _b, _c, _d, _e, _f, mut req) in keyed.drain(..) {
        let class = engine
            .sessions
            .get(&req.session)
            .map(|s| s.class)
            .unwrap_or(Class::Normal);
        // Fixed check order: top_throttle → admission → finding → gate.
        if hooks.top_throttle(engine, &req, class) {
            stall(
                sink,
                &mut out,
                &req.session,
                StallReason::TopThrottle,
                vec![("class", class.label().to_string())],
            );
            requeue.push_back(req);
            continue;
        }
        if req.run_start && class.is_yielding() && let Admit::Deny(code) = hooks.admit_run_start(engine, &req, class) {
            stall(
                sink,
                &mut out,
                &req.session,
                code,
                signal_nums(engine, &req.session),
            );
            requeue.push_back(req);
            continue;
        }
        match lease::find_slot(engine, &req.session, now, &stall_fn) {
            Err(block) => {
                let reason = if block.kind == FindingBlock::NoSlot && dispatched_now {
                    StallReason::QueuedBehind
                } else {
                    match block.kind {
                        FindingBlock::NoSlot => StallReason::NoSlot,
                        FindingBlock::SlotHeldForReturn => StallReason::SlotHeldForReturn,
                        FindingBlock::SlotParked => StallReason::SlotParked,
                        FindingBlock::EvictionBudget => StallReason::EvictionBudget,
                        FindingBlock::VictimImmune => StallReason::VictimImmune,
                        FindingBlock::WaitingTurnEnd => StallReason::WaitingTurnEnd,
                    }
                };
                stall(sink, &mut out, &req.session, reason, block.nums);
                requeue.push_back(req);
            }
            Ok(slot) => {
                let was_held_by_other = engine.slots[slot].state == LeaseState::Held
                    && engine.slots[slot].session.as_deref() != Some(&req.session);
                match grant(engine, hooks, &mut req, slot, now, sink, &mut out) {
                    Grant::Stalled => requeue.push_back(req),
                    Grant::Done => {
                        dispatched_now = true;
                        if was_held_by_other {
                            // Stolen lease: the dislodged lender waits mid-run
                            // for its turn back; it re-enters the queue now.
                            if let Some(victim) = engine.slots[slot].borrowed_from.clone() {
                                victims.push(displaced_request(engine, &victim, now));
                            }
                        }
                    }
                }
            }
        }
    }

    engine.queue = requeue;
    engine.queue.extend(victims);
    // 7. Give-up answers (harness.rs, slice 8): 429 + Retry-After and give-up
    //    error events. Stubbed — the answers themselves land with the hold.
    for req in engine.queue.iter() {
        if let Some(bound) = req.max_queue_s
            && now.saturating_duration_since(req.arrived_at) >= bound
        {
            sink.give_up(
                &req.session,
                429,
                vec![
                    ("waited_s", format!("{:.0}", now.duration_since(req.arrived_at).as_secs())),
                    ("max_queue_s", format!("{}", bound.as_secs())),
                ],
            );
        }
    }
    emit_stalls(sink, &out);
    out.wake_after = next_wakeup(engine, now);
    out
}

/// Send each session's final stall to the sink — one call per request.
fn emit_stalls(sink: &mut dyn PassSink, out: &PassOutcome) {
    for (session, st) in &out.stalls {
        sink.stall(session, st.clone());
    }
}

/// Record the one stall of a session: a later check in the same pass replaces
/// an earlier record, so each request leaves the pass with exactly one reason.
fn stall(
    _sink: &mut dyn PassSink,
    out: &mut PassOutcome,
    session: &str,
    reason: StallReason,
    nums: Vec<(&'static str, String)>,
) {
    out.stalls.retain(|(s, _)| s != session);
    out.stalls.push((session.to_string(), Stall { reason, nums }));
}

enum Grant {
    Done,
    Stalled,
}

/// Throttle → gate → dispatch checks for one grant attempt, on the holder
/// path and the queue path alike.
fn grant(
    engine: &mut Engine,
    hooks: &dyn PassHooks,
    req: &mut QueuedRequest,
    slot: usize,
    now: Instant,
    sink: &mut dyn PassSink,
    out: &mut PassOutcome,
) -> Grant {
    let class = engine
        .sessions
        .get(&req.session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal);
    if hooks.top_throttle(engine, req, class) {
        stall(sink, out, &req.session, StallReason::TopThrottle, vec![("class", class.label().to_string())]);
        return Grant::Stalled;
    }
    if req.run_start && class.is_yielding() && let Admit::Deny(code) = hooks.admit_run_start(engine, req, class) {
        stall(
            sink,
            out,
            &req.session,
            code,
            signal_nums(engine, &req.session),
        );
        return Grant::Stalled;
    }
    if let Gate::Block(code) = hooks.prefill_gate(engine, req, class) {
        stall(
            sink,
            out,
            &req.session,
            code,
            signal_nums(engine, &req.session),
        );
        return Grant::Stalled;
    }
    if engine.slots[slot].state == LeaseState::Held
        && engine.slots[slot].session.as_deref() != Some(req.session.as_str())
    {
        let stall_fn = default_stall;
        // The queue path reached here through finding, which already ran the
        // steal test; re-running it only settles the borrow bookkeeping. A
        // holder returning to its own HELD lease takes it directly.
        if lease::steal_lease(engine, &req.session, slot, now, &stall_fn).is_err() {
            stall(
                sink,
                out,
                &req.session,
                StallReason::SlotHeldForReturn,
                Vec::new(),
            );
            return Grant::Stalled;
        }
    } else {
        lease::dispatch_turn(engine, slot, &req.session, now);
    }
    out.stalls.retain(|(s, _)| s != &req.session);
    sink.dispatch(&req.session, slot);
    out.dispatched.push((req.session.clone(), slot));
    Grant::Done
}

/// The request of a session whose lease was taken under it (steal victim):
/// mid-run, cold (the new holder's prefill overwrites its KV).
pub fn displaced_request(engine: &Engine, session: &str, now: Instant) -> QueuedRequest {
    let sess = engine.sessions.get(session);
    QueuedRequest {
        session: session.to_string(),
        tenant: sess.map(|s| s.tenant.clone()).unwrap_or_default(),
        fairness_group: sess
            .map(|s| s.fairness_group.clone())
            .unwrap_or_else(|| "default".to_string()),
        arrived_at: now,
        mid_run: true,
        run_start: false,
        warm: false,
        max_queue_s: None,
        reclaim: false,
    }
}

/// The admission numbers a load reason carries: B, the two averages at the
/// session's τ and the limit (spec "One reason with numbers").
fn signal_nums(engine: &Engine, session: &str) -> Vec<(&'static str, String)> {
    let tau = engine
        .sessions
        .get(session)
        .and_then(|s| s.run.as_ref())
        .map(|r| r.tau_s)
        .unwrap_or(0.0);
    vec![
        ("B", engine.b().to_string()),
        ("H", engine.h().to_string()),
        ("L_short", format!("{:.2}", engine.l_short())),
        (
            "L_long_tau",
            if tau > 0.0 {
                format!("{:.2}", engine.l_long(tau))
            } else {
                "-".to_string()
            },
        ),
        ("limit_s_over_2", format!("{:.1}", engine.s() as f64 / 2.0)),
        ("S", engine.s().to_string()),
    ]
}

/// Convenience: the codes of a stall vector, for tests and the API layer.
pub fn stall_codes(out: &PassOutcome) -> Vec<(&str, &str)> {
    out.stalls
        .iter()
        .map(|(s, st)| (s.as_str(), st.reason.code()))
        .collect()
}
