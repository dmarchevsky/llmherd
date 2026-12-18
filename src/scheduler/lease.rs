//! The lease lifecycle: the state machine transitions, the slot finding
//! order, the steal test, borrowed leases and the anti-thrash guards
//! (spec `slot-leases`).
//!
//! Everything here is a pure function over [`Engine`] state plus a `now` —
//! no I/O, no timers. The dispatcher (slice 2.5) calls these from the stream
//! lifecycle; the per-engine timer calls [`expire_leases`] at
//! [`Engine::time_to_next_expiry`]. The `park grace` of a parked lease is held
//! in `Slot::hard_deadline`, so finding and expiry read the same clock.

use std::time::{Duration, Instant};

use crate::scheduler::config::SchedulerSettings;
use crate::scheduler::engine::{Class, Engine, LeaseState, SessionId};

/// Park grace for a class: how long a parked lease is reserved for its
/// holder's return. `top` reserves `top_park_s`; `low`/`background` park
/// without grace by default.
pub fn park_grace_s(settings: &SchedulerSettings, class: Class) -> u64 {
    match class {
        Class::Top => settings.top_park_s,
        Class::High => settings.park_grace_s.high,
        Class::Normal => settings.park_grace_s.normal,
        Class::Low => settings.park_grace_s.low,
        Class::Background => settings.park_grace_s.background,
    }
}

/// The session's class, `Normal` for a session the engine has not filed yet.
fn class_of(engine: &Engine, session: &str) -> Class {
    engine
        .sessions
        .get(session)
        .map(|s| s.class)
        .unwrap_or(Class::Normal)
}

/// Grant `session` the slot and start a turn on it (`ACTIVE`). Works from
/// `FREE`, from the holder's own `PARKED` lease (parked-holder rule) and from
/// the holder's `HELD` lease (tool-wait return). Sets the slot's resident KV
/// owner to the new holder — a previous resident's warmth dies here.
pub fn dispatch_turn(engine: &mut Engine, slot: usize, session: &str, now: Instant) {
    let ctx = engine
        .sessions
        .get(session)
        .map(|s| s.ctx_tokens)
        .unwrap_or(0);
    {
        let s = &mut engine.slots[slot];
        s.state = LeaseState::Active;
        s.session = Some(session.to_string());
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = None;
        s.resident = Some(session.to_string());
        s.ctx_tokens = ctx;
        s.borrowed_from = None;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
    }
    if let Some(sess) = engine.sessions.get_mut(session) {
        sess.state = crate::scheduler::engine::SessionState::Active;
        sess.slot = Some(slot);
    }
    engine.note_lease_change(now);
}

/// A turn of the holder ended with tool calls: the lease becomes `HELD`.
/// `timeout_s` is the tool-wait bound (the request's `X-Tool-Timeout`, else
/// `default_tool_timeout_s` — `predict.rs` later), `pred_wait_s` the predicted
/// wait (`T_pred`). The hard deadline is `now + timeout + network_grace_s`, so
/// a dead harness cannot pin the slot forever.
pub fn hold_for_tools(
    engine: &mut Engine,
    slot: usize,
    now: Instant,
    timeout_s: f64,
    pred_wait_s: f64,
) {
    let grace = engine.settings.network_grace_s as f64;
    {
        let s = &mut engine.slots[slot];
        s.state = LeaseState::Held;
        s.state_since = Some(now);
        s.expected_return = Some(now + Duration::from_secs_f64(pred_wait_s.max(0.0)));
        s.expected_wait_s = Some(pred_wait_s.max(0.0));
        s.hard_deadline = Some(now + Duration::from_secs_f64(timeout_s.max(0.0) + grace));
    }
    if let Some(sess) = s_session_mut(engine, slot) {
        sess.state = crate::scheduler::engine::SessionState::ToolWait;
    }
    engine.note_lease_change(now);
}

/// Park the slot's lease: run end or deadline pass. The park starts now and is
/// protected for `park_grace_s[class]` (spec "Park grace per class"); the
/// grace end rides in `hard_deadline` so the engine timer wakes on it.
pub fn park(engine: &mut Engine, slot: usize, now: Instant) {
    let class = match engine.slots[slot].session.as_deref() {
        Some(id) => class_of(engine, id),
        None => Class::Normal,
    };
    let grace = park_grace_s(&engine.settings, class);
    {
        let s = &mut engine.slots[slot];
        s.state = LeaseState::Parked;
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = Some(now + Duration::from_secs(grace));
        s.borrowed_from = None;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
    }
    engine.note_lease_change(now);
}

/// The holder's run ended (a response with no tool calls): its lease parks.
pub fn end_run(engine: &mut Engine, slot: usize, now: Instant) {
    park(engine, slot, now);
}

/// Move every `HELD` lease past its hard deadline to `PARKED` (spec "Hard
/// deadline parks the lease"). The timer pass calls this before finding, so a
/// park fires without traffic. Returns the slots that changed.
pub fn expire_leases(engine: &mut Engine, now: Instant) -> Vec<usize> {
    let expired: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Held)
        .filter(|s| s.hard_deadline.is_some_and(|d| d <= now))
        .map(|s| s.index)
        .collect();
    for idx in expired.iter() {
        park(engine, *idx, now);
    }
    expired
}

/// Release a slot to `FREE`. The holder's KV stays resident (`resident`) until
/// another session leases the slot or the warm estimate marks it cold.
pub fn release_slot(engine: &mut Engine, slot: usize, now: Instant) {
    {
        let s = &mut engine.slots[slot];
        s.resident = s.session.clone();
        s.session = None;
        s.state = LeaseState::Free;
        s.state_since = Some(now);
        s.expected_return = None;
        s.expected_wait_s = None;
        s.hard_deadline = None;
        s.borrowed_from = None;
        s.evict_marked = false;
        s.preempt_marked = false;
        s.reclaim_marked = false;
    }
    engine.note_lease_change(now);
}

/// The harness of a leased session disconnected: the lease becomes `FREE`, the
/// resident KV stays (spec "Disconnect frees the lease"). Returns the slot it
/// held. A session with no lease is a no-op returning `None`.
pub fn disconnect(engine: &mut Engine, session: &str, now: Instant) -> Option<usize> {
    let slot = engine
        .slots
        .iter()
        .find(|s| s.session.as_deref() == Some(session))
        .map(|s| s.index);
    if let Some(idx) = slot {
        release_slot(engine, idx, now);
    }
    if let Some(sess) = engine.sessions.get_mut(session) {
        sess.note_disconnect(now);
    }
    slot
}

/// The session's own `PARKED`, not-yet-taken slot: under the parked-holder
/// rule its next turn re-leases it without queueing.
pub fn parked_holder(engine: &Engine, session: &str) -> Option<usize> {
    engine
        .slots
        .iter()
        .find(|s| s.state == LeaseState::Parked && s.session.as_deref() == Some(session))
        .map(|s| s.index)
}

/// The slot's holder is returning from a tool wait (`HELD`): re-lease it.
/// A convenience over [`dispatch_turn`] for the returning-holder dispatch.
pub fn held_holder(engine: &Engine, session: &str) -> Option<usize> {
    engine
        .slots
        .iter()
        .find(|s| s.state == LeaseState::Held && s.session.as_deref() == Some(session))
        .map(|s| s.index)
}

fn s_session_mut(engine: &mut Engine, slot: usize) -> Option<&mut crate::scheduler::engine::Session> {
    let id = engine.slots[slot].session.clone()?;
    engine.sessions.get_mut(&id)
}

/// Remaining tool-wait time `T_rem` of a `HELD` lease at `now`, with Lindy
/// growth: `min(deadline - now, max(T_pred - elapsed, lindy_factor × elapsed))`.
/// A wait older than its prediction keeps growing (a 5 s prediction running
/// 40 s reads 40 s), capped at the hard deadline.
pub fn t_rem(engine: &Engine, slot: usize, now: Instant) -> Option<f64> {
    let s = engine.slots.get(slot)?;
    if s.state != LeaseState::Held {
        return None;
    }
    let since = s.state_since?;
    let elapsed = now.saturating_duration_since(since).as_secs_f64();
    let pred = s.expected_wait_s.unwrap_or(0.0);
    let lindy = engine.settings.lindy_factor;
    let grown = (pred - elapsed).max(lindy * elapsed);
    Some(match s.hard_deadline {
        Some(d) => d.saturating_duration_since(now)
            .as_secs_f64()
            .min(grown),
        None => grown,
    })
}

/// Why a steal was refused. `ClassBar` = class rule forbids it (victim at or
/// above the requester, or `top` victim); `BackgroundNever` = a background
/// requester never steals; `TooShort` = the steal test does not pay;
/// `VictimImmune` = the victim is inside `evict_immunity_s`; `Budget` = the
/// engine's eviction/steal budget is spent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StealBlock {
    ClassBar,
    BackgroundNever,
    TooShort,
    VictimImmune,
    Budget,
}

/// The steal factor `k` for `requester` taking a hold of `victim`, `None` when
/// the pair may never steal. k = 0 for a higher class over `low`/`background`,
/// `k_high` for `high` over `normal`, `k_same` within a class (and any other
/// permitted edge). `top` takes HELD leases through `top.rs` instead.
pub fn steal_k(settings: &SchedulerSettings, requester: Class, victim: Class) -> Option<u64> {
    if requester == Class::Background || victim == Class::Top || victim.level() > requester.level()
    {
        return None;
    }
    if victim == Class::Low || victim == Class::Background {
        return Some(0);
    }
    if requester == victim {
        return Some(settings.k_same as u64);
    }
    if requester == Class::High && victim == Class::Normal {
        return Some(settings.k_high as u64);
    }
    Some(settings.k_same as u64)
}

/// The steal test: a request may take session v's `HELD` lease only when
/// `T_rem(v) ≥ k · T_stall(ctx_v) + min_steal_s`. `stall(tokens)` is
/// `T_stall` (from `EngineRates::t_stall` or any measured-rate closure).
/// Checks run in the spec's fixed finding order: value, budget, immunity.
pub fn steal_test(
    engine: &Engine,
    requester: &str,
    victim_slot: usize,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<(), StealBlock> {
    let slot = engine.slots.get(victim_slot).ok_or(StealBlock::ClassBar)?;
    if slot.state != LeaseState::Held {
        return Err(StealBlock::ClassBar);
    }
    let victim = slot.session.clone().unwrap_or_default();
    let v_class = class_of(engine, &victim);
    let r_class = class_of(engine, requester);
    if r_class == Class::Background {
        return Err(StealBlock::BackgroundNever);
    }
    let k = steal_k(&engine.settings, r_class, v_class).ok_or(StealBlock::ClassBar)?;
    // Value first: a hold that is not worth stealing reads `slot_held_for_return`.
    let t_rem = t_rem(engine, victim_slot, now).unwrap_or(0.0);
    let ctx = engine
        .sessions
        .get(&victim)
        .map(|s| s.ctx_tokens)
        .unwrap_or(slot.ctx_tokens);
    let need = k as f64 * stall(ctx as f64) + engine.settings.min_steal_s as f64;
    if t_rem < need {
        return Err(StealBlock::TooShort);
    }
    if r_class != Class::Top && !engine.eviction_budget_left(now) {
        return Err(StealBlock::Budget);
    }
    if engine
        .sessions
        .get(&victim)
        .and_then(|s| s.immune_until)
        .is_some_and(|u| u > now)
    {
        return Err(StealBlock::VictimImmune);
    }
    Ok(())
}

/// Take a `HELD` lease after the steal test passes: the requester becomes the
/// holder, the slot is marked `borrowed_from = victim`, and a non-top steal
/// spends one eviction-budget unit. Returns the victim session — the caller
/// re-queues it mid-run.
pub fn steal_lease(
    engine: &mut Engine,
    requester: &str,
    victim_slot: usize,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<SessionId, StealBlock> {
    let victim = engine.slots[victim_slot]
        .session
        .clone()
        .unwrap_or_default();
    let requester_class = class_of(engine, requester);
    steal_test(engine, requester, victim_slot, now, stall)?;
    dispatch_turn(engine, victim_slot, requester, now);
    engine.slots[victim_slot].borrowed_from = Some(victim.clone());
    if let Some(v) = engine.sessions.get_mut(&victim) {
        v.slot = None;
    }
    if requester_class != Class::Top {
        engine.spend_eviction(now);
    }
    Ok(victim)
}

/// Where a lender's slot came back to (spec "Borrowed leases return the slot").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LenderReturn {
    /// Path 1: a `FREE` slot existed — the lender took it, the borrower keeps
    /// its borrowed slot (the borrow is settled).
    FreeSlot(usize),
    /// Path 2: no free slot — the borrower's slot was marked and the lender
    /// ranks first in its class queue; the reclaim fires at the borrower's
    /// next turn boundary.
    ReclaimAtBoundary(usize),
}

/// The lender `lender` is back after its lease was stolen. Returns how it got
/// its capacity back, or `None` when it never borrowed (no slot carries
/// `borrowed_from = lender`).
pub fn lender_returns(engine: &mut Engine, lender: &str, now: Instant) -> Option<LenderReturn> {
    let borrowed = engine
        .slots
        .iter()
        .find(|s| s.borrowed_from.as_deref() == Some(lender) && s.state != LeaseState::Free)
        .map(|s| s.index)?;
    if let Some(free) = engine
        .slots
        .iter()
        .find(|s| s.state == LeaseState::Free)
        .map(|s| s.index)
    {
        engine.slots[borrowed].borrowed_from = None;
        dispatch_turn(engine, free, lender, now);
        return Some(LenderReturn::FreeSlot(free));
    }
    engine.slots[borrowed].reclaim_marked = true;
    Some(LenderReturn::ReclaimAtBoundary(borrowed))
}

/// What a turn-boundary mark did when it took effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkEffect {
    /// The evicted session: the caller re-queues it (cold resume is decided
    /// by the warm estimate in `admit.rs`, slice 6).
    Evicted(SessionId),
    /// The borrowed slot went back to its lender; the caller re-queues the
    /// borrower mid-run and cold.
    Reclaimed {
        slot: usize,
        lender: SessionId,
        borrower: SessionId,
    },
    /// A marked preemption released the slot at the boundary (`top.rs` later
    /// fills in the new holder).
    Preempted(SessionId),
}

/// Apply the turn-boundary marks of one slot. Call this when the slot's turn
/// ends, after the response decided HELD/PARKED — never mid-generation
/// (spec "Turn-boundary discipline"). Reclaim applies before eviction: the
/// lender's claim is the whole reason the borrow existed.
pub fn apply_turn_marks(engine: &mut Engine, slot: usize, now: Instant) -> Vec<MarkEffect> {
    let mut effects = Vec::new();
    {
        let s = &engine.slots[slot];
        if s.reclaim_marked {
            let lender = s.borrowed_from.clone();
            let borrower = s.session.clone();
            if let (Some(lender), Some(borrower)) = (lender, borrower) {
                let lender_here = engine.sessions.contains_key(&lender);
                if lender_here {
                    effects.push(MarkEffect::Reclaimed {
                        slot,
                        borrower: borrower.clone(),
                        lender: lender.clone(),
                    });
                    if let Some(b) = engine.sessions.get_mut(&borrower) {
                        b.slot = None;
                        b.state = crate::scheduler::engine::SessionState::Queued;
                    }
                    engine.slots[slot].reclaim_marked = false;
                    dispatch_turn(engine, slot, &lender, now);
                    return effects;
                }
                engine.slots[slot].reclaim_marked = false;
                engine.slots[slot].borrowed_from = None;
            }
        }
    }
    let (evict, preempt) = {
        let s = &engine.slots[slot];
        (s.evict_marked, s.preempt_marked)
    };
    if evict {
        let holder = engine.slots[slot].session.clone();
        if let Some(h) = holder {
            let class = class_of(engine, &h);
            if class != Class::Top {
                engine.spend_eviction(now);
            }
            if let Some(sess) = engine.sessions.get_mut(&h) {
                sess.slot = None;
                sess.evicted_at = Some(now);
            }
            release_slot(engine, slot, now);
            effects.push(MarkEffect::Evicted(h));
        }
    }
    if preempt && engine.slots[slot].state != LeaseState::Free {
        let holder = engine.slots[slot].session.clone();
        if let Some(h) = holder {
            if let Some(sess) = engine.sessions.get_mut(&h) {
                sess.slot = None;
            }
            release_slot(engine, slot, now);
            effects.push(MarkEffect::Preempted(h));
        }
    }
    effects
}

/// An eviction just happened to `session`: stamp `evicted_at`. Its immunity
/// starts only on re-admission ([`note_readmitted`]) — before that it is not
/// a steal target anyway.
pub fn note_evicted(engine: &mut Engine, session: &str, now: Instant) {
    if let Some(s) = engine.sessions.get_mut(session) {
        s.evicted_at = Some(now);
    }
}

/// `session` was re-admitted after an eviction: it is immune from *steal* for
/// `evict_immunity_s` (never from `low`/`background` eviction — that path
/// ignores this mark).
pub fn note_readmitted(engine: &mut Engine, session: &str, now: Instant) {
    let immunity = engine.settings.evict_immunity_s;
    if let Some(s) = engine.sessions.get_mut(session) {
        s.immune_until = Some(now + Duration::from_secs(immunity));
    }
}

/// A stage of the finding order that refused the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindingBlock {
    /// Nothing leaseable exists (no slots at all, or only `ACTIVE` turns that
    /// non-top work may not touch).
    NoSlot,
    /// Every `HELD` candidate is worth more than the steal pays.
    SlotHeldForReturn,
    /// A `PARKED` lease is still inside its grace and not of a lower class.
    SlotParked,
    /// The steal would fit but the eviction/steal budget is spent.
    EvictionBudget,
    /// The only stealable victim is inside its re-admission immunity.
    VictimImmune,
    /// A marked eviction/preempt/reclaim will free a slot at its turn
    /// boundary — the request waits for that boundary.
    WaitingTurnEnd,
}

impl FindingBlock {
    /// Code as the dashboard API reports it (spec "Stall reasons").
    pub fn code(self) -> &'static str {
        match self {
            FindingBlock::NoSlot => "no_slot",
            FindingBlock::SlotHeldForReturn => "slot_held_for_return",
            FindingBlock::SlotParked => "slot_parked",
            FindingBlock::EvictionBudget => "eviction_budget",
            FindingBlock::VictimImmune => "victim_immune",
            FindingBlock::WaitingTurnEnd => "waiting_turn_end",
        }
    }

    /// Human label for the stall badge.
    pub fn label(self) -> &'static str {
        match self {
            FindingBlock::NoSlot => "no slot free",
            FindingBlock::SlotHeldForReturn => "slot held for its return",
            FindingBlock::SlotParked => "slot parked for its holder",
            FindingBlock::EvictionBudget => "eviction budget spent",
            FindingBlock::VictimImmune => "victim is eviction-immune",
            FindingBlock::WaitingTurnEnd => "waiting for a turn end",
        }
    }
}

/// The refusal plus the numbers behind it, ready for the stall payload.
#[derive(Clone, Debug)]
pub struct BlockInfo {
    /// Which stage refused.
    pub kind: FindingBlock,
    /// Tooltip numbers, label → value.
    pub nums: Vec<(&'static str, String)>,
}

impl BlockInfo {
    fn new(kind: FindingBlock) -> Self {
        BlockInfo {
            kind,
            nums: Vec::new(),
        }
    }
    fn num(mut self, label: &'static str, value: String) -> Self {
        self.nums.push((label, value));
        self
    }
}

/// Fixed priority among simultaneous finding refusals (spec "The fixed check
/// order", finding tier).
fn block_priority(kind: FindingBlock) -> u8 {
    match kind {
        FindingBlock::NoSlot => 0,
        FindingBlock::SlotHeldForReturn => 1,
        FindingBlock::SlotParked => 2,
        FindingBlock::EvictionBudget => 3,
        FindingBlock::VictimImmune => 4,
        FindingBlock::WaitingTurnEnd => 5,
    }
}

/// Walk the finding order for a queued request needing a slot: a `FREE` slot
/// (own resident KV first, else the oldest resident KV, else any free); a
/// `PARKED` lease past its grace or within grace of a lower class (lowest
/// class, then oldest park); a `HELD` lease that passes the steal test; else
/// stay queued with the first failing block. The request's own parked lease
/// is not a finding candidate — the caller handles it with
/// [`parked_holder`] before queueing logic applies.
pub fn find_slot(
    engine: &Engine,
    requester: &str,
    now: Instant,
    stall: &dyn Fn(f64) -> f64,
) -> Result<usize, BlockInfo> {
    if engine.slots.is_empty() {
        return Err(BlockInfo::new(FindingBlock::NoSlot));
    }
    let r_class = class_of(engine, requester);

    // 1. FREE slots: own resident KV, else the oldest resident KV, else any.
    let free: Vec<usize> = engine
        .slots
        .iter()
        .filter(|s| s.state == LeaseState::Free)
        .map(|s| s.index)
        .collect();
    if let Some(&pick) = free.iter().find(|i| {
        engine.slots[**i]
            .resident
            .as_deref()
            .is_some_and(|r| r == requester)
    }) {
        return Ok(pick);
    }
    if let Some((pick, _)) = free
        .iter()
        .filter_map(|i| {
            let s = &engine.slots[*i];
            s.resident.as_ref()?;
            Some((s.index, s.state_since.unwrap_or(now)))
        })
        .min_by_key(|(idx, since)| {
            (
                *since,
                engine.slots[*idx].resident.as_deref().unwrap_or("").to_string(),
            )
        })
    {
        return Ok(pick);
    }
    if let Some(&pick) = free.first() {
        return Ok(pick);
    }

    // 2. PARKED leases: past their grace, or within grace of a lower class.
    let mut parked_seen = false;
    let mut parked: Vec<(Class, Instant, usize)> = Vec::new();
    for s in engine.slots.iter().filter(|s| s.state == LeaseState::Parked) {
        if s.session.as_deref() == Some(requester) {
            continue;
        }
        parked_seen = true;
        let class = s
            .session
            .as_deref()
            .map(|id| class_of(engine, id))
            .unwrap_or(Class::Normal);
        let past_grace = s
            .hard_deadline
            .map(|d| d <= now)
            .unwrap_or(true);
        if past_grace || class.level() < r_class.level() {
            parked.push((class, s.state_since.unwrap_or(now), s.index));
        }
    }
    if let Some(idx) = parked
        .iter()
        .min_by_key(|(class, since, idx)| (*class, *since, *idx))
        .map(|(_, _, idx)| *idx)
    {
        return Ok(idx);
    }

    // 3. HELD leases passing the steal test.
    let mut steal_blocks: Vec<BlockInfo> = Vec::new();
    let mut stealable: Vec<(u64, usize)> = Vec::new();
    for s in engine.slots.iter().filter(|s| s.state == LeaseState::Held) {
        if s.session.as_deref() == Some(requester) {
            continue;
        }
        let v_class = s
            .session
            .as_deref()
            .map(|id| class_of(engine, id))
            .unwrap_or(Class::Normal);
        if steal_k(&engine.settings, r_class, v_class).is_none() {
            continue;
        }
        match steal_test(engine, requester, s.index, now, stall) {
            Ok(()) => stealable.push((s.ctx_tokens, s.index)),
            Err(b) => {
                let info = match b {
                    StealBlock::ClassBar | StealBlock::BackgroundNever => continue,
                    StealBlock::TooShort => BlockInfo::new(FindingBlock::SlotHeldForReturn)
                        .num(
                            "T_rem_s",
                            format!("{:.0}", t_rem(engine, s.index, now).unwrap_or(0.0)),
                        )
                        .num(
                            "need_s",
                            format!("{:.0}", steal_need(engine, s, r_class, stall)),
                        ),
                    StealBlock::Budget => BlockInfo::new(FindingBlock::EvictionBudget)
                        .num(
                            "spent",
                            engine.evictions_in_window(now).to_string(),
                        )
                        .num("max", engine.settings.max_evictions_per_10min.to_string()),
                    StealBlock::VictimImmune => {
                        BlockInfo::new(FindingBlock::VictimImmune).num(
                            "immune_s",
                            format!(
                                "{:.0}",
                                engine
                                    .sessions
                                    .get(s.session.as_deref().unwrap_or_default())
                                    .and_then(|v| v.immune_until)
                                    .map(|u| u.saturating_duration_since(now).as_secs_f64())
                                    .unwrap_or(0.0)
                            ),
                        )
                    }
                };
                steal_blocks.push(info);
            }
        }
    }
    if let Some((_, idx)) = stealable.into_iter().min_by_key(|(ctx, idx)| (*ctx, *idx)) {
        return Ok(idx);
    }

    // 4. Refusal: the first failing check in the spec's fixed order. A
    //    parked candidate that survived filtering already returned above,
    //    so a seen-and-unclaimed park here means "inside grace, not lower".
    let mut blocks: Vec<BlockInfo> = steal_blocks;
    if parked_seen {
        let grace = engine
            .slots
            .iter()
            .filter(|s| s.state == LeaseState::Parked && s.session.as_deref() != Some(requester))
            .filter_map(|s| s.hard_deadline)
            .min();
        blocks.push(
            BlockInfo::new(FindingBlock::SlotParked).num(
                "grace_left_s",
                grace.map(|d| format!("{:.0}", d.saturating_duration_since(now).as_secs_f64()))
                    .unwrap_or_else(|| "0".to_string()),
            ),
        );
    }
    if engine
        .slots
        .iter()
        .any(|s| s.evict_marked || s.preempt_marked || s.reclaim_marked)
    {
        blocks.push(BlockInfo::new(FindingBlock::WaitingTurnEnd));
    }
    if blocks.is_empty() {
        return Err(BlockInfo::new(FindingBlock::NoSlot));
    }
    blocks.sort_by_key(|b| block_priority(b.kind));
    Err(blocks.into_iter().next().unwrap())
}

/// The `k · T_stall + min_steal_s` bar for tooltip numbers.
fn steal_need(
    engine: &Engine,
    slot: &crate::scheduler::engine::Slot,
    requester: Class,
    stall: &dyn Fn(f64) -> f64,
) -> f64 {
    let v_class = slot
        .session
        .as_deref()
        .map(|id| class_of(engine, id))
        .unwrap_or(Class::Normal);
    let k = steal_k(&engine.settings, requester, v_class).unwrap_or(0);
    let ctx = slot
        .session
        .as_deref()
        .and_then(|id| engine.sessions.get(id))
        .map(|s| s.ctx_tokens)
        .unwrap_or(slot.ctx_tokens);
    k as f64 * stall(ctx as f64) + engine.settings.min_steal_s as f64
}
