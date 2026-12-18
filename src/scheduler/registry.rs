//! The production scheduler state (design D3): one [`EngineRuntime`] per
//! lease-mode engine, keyed by engine url, fed from `src/control.rs` (slot
//! probe → [`SchedulerRegistry::sync_backend`], telemetry poll and the
//! per-engine timer in the engine loop) and consulted by `src/dispatcher.rs`
//! before a request may occupy a lease-mode slot.
//!
//! One `std::sync::Mutex` per engine (the codebase's lock style), and the
//! scheduling pass runs to completion inside it. Fair-mode backends never
//! appear here: [`SchedulerRegistry::kind_of`] answers `Fair` for them and
//! their dispatch stays byte-identical.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::lock::LockExt;
use crate::scheduler::admit::{Admission, AdmissionView};
use crate::config::SchedulerMode;
use crate::scheduler::config::{resolve_scheduler, SchedulerKind, SchedulerSettings};
use crate::scheduler::engine::{Engine, SessionId};
use crate::scheduler::gate::PrefillGate;
use crate::scheduler::harness::PlaceBook;
use crate::scheduler::lease;
use crate::scheduler::pass::{
    schedule, FairnessLedger, PassHooks, PassOutcome, PassSink, QueuedRequest, Stall, StallReason,
};
use crate::scheduler::telemetry::{EngineTelemetry, SEED_PREFILL_TOK_S};
use crate::scheduler::top::TopControl;

/// One queued request's stall: the code and the numbers behind it.
type StallEntry = (StallReason, Vec<(&'static str, String)>);

/// A stall as the dashboard reads it: session, code, numbers.
pub type StallRow = (String, String, Vec<(&'static str, String)>);

/// Everything one lease-mode engine carries between events. All of it is
/// touched only under the one mutex.
pub struct SchedulerState {
    /// The engine's lease state (slots, sessions, queue).
    pub engine: Engine,
    /// Lease-seconds fairness ledger (per engine pool).
    pub ledger: FairnessLedger,
    /// The prefill gate for this engine.
    pub gate: PrefillGate,
    /// Top handling state.
    pub top: TopControl,
    /// Queue-place memory for retried skips (`Retry-After` + grace).
    pub places: PlaceBook,
    /// The one stall each queued request carries after the latest pass.
    pub stalls: HashMap<SessionId, StallEntry>,
}

impl SchedulerState {
    fn new(url: &str, slots: usize, settings: &SchedulerSettings) -> Self {
        SchedulerState {
            engine: Engine::new(url, slots, settings),
            ledger: FairnessLedger::new(),
            gate: PrefillGate::new(),
            top: TopControl::new(),
            places: PlaceBook::new(Duration::from_secs(settings.retry_place_grace_s)),
            stalls: HashMap::new(),
        }
    }
}

/// The pass hooks for production: top handling, admission with the current
/// KV view, and the prefill gate — the stages the library built behind hooks,
/// assembled for the live pass.
struct ProdHooks<'a> {
    top: &'a mut TopControl,
    adm: Admission,
    gate: &'a mut PrefillGate,
}

impl PassHooks for ProdHooks<'_> {
    fn top_handling(&mut self, engine: &mut Engine, now: Instant) {
        <TopControl as PassHooks>::top_handling(self.top, engine, now);
    }

    fn mark_evictions(&self, engine: &mut Engine, now: Instant) {
        self.adm.mark_evictions(engine, now);
    }

    fn top_throttle(
        &self,
        engine: &Engine,
        req: &QueuedRequest,
        now: Instant,
    ) -> bool {
        <TopControl as PassHooks>::top_throttle(self.top, engine, req, now)
    }

    fn admit_run_start(
        &self,
        engine: &Engine,
        req: &QueuedRequest,
        class: crate::scheduler::engine::Class,
    ) -> crate::scheduler::pass::Admit {
        self.adm.admit_run_start(engine, req, class)
    }

    fn prefill_gate(
        &mut self,
        engine: &Engine,
        req: &QueuedRequest,
        class: crate::scheduler::engine::Class,
    ) -> crate::scheduler::pass::Gate {
        let rate = SEED_PREFILL_TOK_S;
        self.gate
            .check(engine, req, class, Instant::now(), &|t| t / rate)
    }
}

/// The KV/rate reading admission runs on, refreshed from telemetry.
fn admission_view(telemetry: &EngineTelemetry) -> AdmissionView {
    AdmissionView {
        fallback: !telemetry.halogen(),
        no_kv_guard: false,
        headroom_tight: telemetry.headroom_tight(),
        kv_free_pct: telemetry.kv_free_pct.map(|p| p as f64),
        capacity_tokens: telemetry
            .cache
            .as_ref()
            .map(|c| c.pool_positions)
            .unwrap_or(0),
        ctx_tokens: 0,
        max_tokens: 0,
        warm_growth_high: 0.0,
        forget_classes: Vec::new(),
        prefill_tok_s: telemetry.rates.prefill_rate(),
    }
}

/// A pass run collected through a sink: grants and give-ups for the sessions
/// the callers watch.
#[derive(Default)]
struct SinkRun {
    grants: HashSet<SessionId>,
    give_ups: Vec<(SessionId, u16)>,
}

impl PassSink for SinkRun {
    fn dispatch(&mut self, session: &str, _slot: usize) {
        self.grants.insert(session.to_string());
    }
    fn stall(&mut self, _session: &str, _stall: Stall) {}
    fn give_up(&mut self, session: &str, status: u16, _nums: Vec<(&'static str, String)>) {
        self.give_ups.push((session.to_string(), status));
    }
}

/// One scheduling pass on one engine state: run it, refresh the stall map,
/// and report the outcome (grants are collected per caller around the call).
fn run_pass_state(
    st: &mut SchedulerState,
    view: &AdmissionView,
    now: Instant,
    sink: &mut SinkRun,
) -> PassOutcome {
    let mut hooks = ProdHooks {
        top: &mut st.top,
        adm: Admission::new(view.clone()),
        gate: &mut st.gate,
    };
    let out = schedule(&mut st.engine, &mut st.ledger, &mut hooks, now, sink);
    st.stalls = out
        .stalls
        .iter()
        .map(|(s, stl)| (s.clone(), (stl.reason, stl.nums.clone())))
        .collect();
    out
}

/// One lease-mode engine and its driver state.
pub struct EngineRuntime {
    /// The engine url (stable map key).
    pub url: String,
    /// The scheduler state behind the one mutex (codebase lock style).
    pub state: Mutex<SchedulerState>,
    /// The admission KV/rate view, refreshed by the engine loop's telemetry
    /// poll; passes read the last good copy, never a half-polled one.
    pub view: Mutex<AdmissionView>,
    /// The polled telemetry, owned by the engine loop task (awaited behind
    /// its own lock so the request path never blocks on a poll).
    pub telemetry: tokio::sync::Mutex<EngineTelemetry>,
    /// Whether the per-engine timer task has been spawned (spawn-once).
    timer_running: AtomicBool,
    /// Notified on every event so the engine timer wakes and re-arms.
    pub kicked: tokio::sync::Notify,
}

impl EngineRuntime {
    fn new(url: &str, slots: usize, settings: &SchedulerSettings) -> Self {
        EngineRuntime {
            url: url.to_string(),
            state: Mutex::new(SchedulerState::new(url, slots, settings)),
            view: Mutex::new(AdmissionView::fallback(SEED_PREFILL_TOK_S)),
            telemetry: tokio::sync::Mutex::new(EngineTelemetry::new(settings)),
            timer_running: AtomicBool::new(false),
            kicked: tokio::sync::Notify::new(),
        }
    }

    /// Poll one engine's telemetry (`/props`, `/slots`, `/cache` at the
    /// `telemetry_poll_s` cadence) and refresh the admission view. Called
    /// from the engine loop task; awaiting here never blocks the request
    /// path, which reads the last good view instead.
    pub async fn poll_telemetry(&self, client: &reqwest::Client, token: Option<&str>) {
        let now = Instant::now();
        let view = {
            let mut tel = self.telemetry.lock().await;
            let _ = tel.refresh(client, &self.url, token, now).await;
            admission_view(&tel)
        };
        *self.view.lock_or_recover() = view;
    }

    /// Run one scheduling pass with the last good view and a throwaway sink.
    pub fn run_pass(&self, now: Instant) -> PassOutcome {
        let view = self.view.lock_or_recover().clone();
        let mut st = self.state.lock_or_recover();
        run_pass_state(&mut st, &view, now, &mut SinkRun::default())
    }

    /// Sleep this long to the nearest lease/grace expiry (at most 5 s so the
    /// loop still refreshes telemetry on quiet engines).
    pub fn wake_after(&self) -> Duration {
        let st = self.state.lock_or_recover();
        st.engine
            .time_to_next_expiry(Instant::now())
            .unwrap_or(Duration::from_secs(2))
            .min(Duration::from_secs(2))
    }
}

/// One lease-mode request to admit for a pass: what the dispatcher knows
/// about it when its backend runs in lease mode.
pub struct GrantReq<'a> {
    /// Scheduler session identity (the proxy's session tag).
    pub session: &'a str,
    /// The priority class decided for this run.
    pub class: crate::scheduler::engine::Class,
    /// Whether this request starts a run (else it continues one).
    pub run_start: bool,
    /// Whether the warm estimate believes the prompt is cached.
    pub warm: bool,
    /// Uncached prompt tokens `P` (0 until measured).
    pub uncached_tokens: u64,
    /// `X-Max-Queue-Seconds` bound for a yielding run start.
    pub max_queue_s: Option<Duration>,
}

/// The scheduler registry: lease-mode engines keyed by url, owned by
/// `AppState`. `sync_backend` is the control loop's entry (slot probe →
/// `resolve_scheduler`); `kind_of` answers the dispatcher's per-backend
/// branch; [`Self::grant`] is the lease-mode admission seam for one request.
#[derive(Default)]
pub struct SchedulerRegistry {
    engines: Mutex<HashMap<String, Arc<EngineRuntime>>>,
    settings: Mutex<SchedulerSettings>,
    /// Off until the config carries scheduler settings; with it off every
    /// backend resolves `Fair` and dispatch is byte-identical to before the
    /// scheduler existed.
    enabled: AtomicBool,
}

impl SchedulerRegistry {
    /// A registry with default settings, disabled until switched on.
    pub fn new() -> Self {
        Self::default()
    }

    /// Switch lease mode on/off as a whole (config reload). Turning it off
    /// drops every engine so the fair path serves everything.
    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
        if !on {
            self.engines.lock_or_recover().clear();
        }
    }

    /// Whether lease mode is active anywhere.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Replace the settings (config reload). Existing engines keep their
    /// lease state; new passes read the new tunables.
    pub fn set_settings(&self, settings: SchedulerSettings) {
        *self.settings.lock_or_recover() = settings;
    }

    /// A settings snapshot.
    pub fn settings(&self) -> SchedulerSettings {
        self.settings.lock_or_recover().clone()
    }

    /// The mode one backend resolves: `Fair` when the registry is off;
    /// else `resolve_scheduler(configured, detected_slots)`.
    pub fn kind_of(
        &self,
        configured: Option<SchedulerMode>,
        slots: Option<u32>,
    ) -> SchedulerKind {
        if !self.enabled() {
            return SchedulerKind::Fair;
        }
        resolve_scheduler(configured, slots)
    }

    /// The slot probe's hook (control health round): keep or create the
    /// engine for `url` when it resolves to lease mode, drop it otherwise.
    /// Returns the resolved kind.
    pub fn sync_backend(
        &self,
        url: &str,
        configured: Option<SchedulerMode>,
        slots: Option<u32>,
    ) -> SchedulerKind {
        let kind = self.kind_of(configured, slots);
        let mut map = self.engines.lock_or_recover();
        match kind {
            SchedulerKind::Fair => {
                map.remove(url);
            }
            SchedulerKind::Lease => {
                let n = slots.unwrap_or(1) as usize;
                let settings = self.settings();
                if let Some(rt) = map.get(url) {
                    let mut st = rt.state.lock_or_recover();
                    if st.engine.s() != n {
                        // The slot count moved: the lease matrix is rebuilt
                        // fresh (same semantics as a proxy restart).
                        st.engine = Engine::new(url, n, &st.engine.settings);
                    }
                } else {
                    map.insert(
                        url.to_string(),
                        Arc::new(EngineRuntime::new(url, n, &settings)),
                    );
                }
            }
        }
        kind
    }

    /// The runtime for an engine, when it is in lease mode.
    pub fn get(&self, url: &str) -> Option<Arc<EngineRuntime>> {
        self.engines.lock_or_recover().get(url).cloned()
    }

    /// Whether this scheduler has state for the engine (lease mode or not).
    pub fn has(&self, url: &str) -> bool {
        self.engines.lock_or_recover().contains_key(url)
    }

    /// Lease-mode urls currently registered (engine timer loops, dashboard).
    pub fn urls(&self) -> Vec<String> {
        let mut v: Vec<String> = self.engines.lock_or_recover().keys().cloned().collect();
        v.sort();
        v
    }

    /// The dispatcher's per-request seam: register the session, run a pass,
    /// and answer whether this session may occupy a slot now. `Some(true)`
    /// means the scheduler leased a slot and dispatched the turn — the
    /// dispatcher forwards the request; `Some(false)` means it stays queued
    /// at the proxy (the stall map carries its one reason); `None` means the
    /// engine is not in lease mode (the fair path stays in charge).
    pub fn grant(&self, url: &str, req: &GrantReq<'_>) -> Option<bool> {
        let session = req.session;
        let rt = self.get(url)?;
        let now = Instant::now();
        let view = rt.view.lock_or_recover().clone();
        let granted = {
            let st = &mut *rt.state.lock_or_recover();
            st.engine.session_mut(session, req.class);
            let session = &session.to_string();
            st.engine
                .sessions
                .get_mut(session)
                .expect("session exists")
                .note_request(now, 0.0, req.warm);
            if !st.engine.queue.iter().any(|q| &q.session == session) {
                st.engine.queue.push_back(QueuedRequest {
                    session: session.to_string(),
                    tenant: session.to_string(),
                    fairness_group: "default".to_string(),
                    arrived_at: now,
                    mid_run: !req.run_start,
                    run_start: req.run_start,
                    warm: req.warm,
                    max_queue_s: req.max_queue_s,
                    reclaim: false,
                    uncached_tokens: req.uncached_tokens,
                    bypass_prefill_gate: req.class == crate::scheduler::engine::Class::Top,
                    boosted: false,
                });
            }
            let mut sink = SinkRun::default();
            run_pass_state(st, &view, now, &mut sink);
            sink.grants.contains(session)
        };
        rt.kicked.notify_waiters();
        Some(granted)
    }

    /// Response-complete event from the stream pump: tool calls hold the slot
    /// across the tool wait, none end the run. The pass runs right after.
    pub fn note_turn_end(
        &self,
        url: &str,
        session: &str,
        had_tool_calls: bool,
        ctx_tokens: u64,
        tool_timeout_s: u64,
    ) {
        let Some(rt) = self.get(url) else {
            return;
        };
        let now = Instant::now();
        let view = rt.view.lock_or_recover().clone();
        {
            let st = &mut *rt.state.lock_or_recover();
            if let Some(s) = st.engine.sessions.get_mut(session) {
                s.note_response(now, had_tool_calls, ctx_tokens);
            }
            if let Some(slot) = st
                .engine
                .slots
                .iter()
                .find(|sl| sl.session.as_deref() == Some(session))
                .map(|sl| sl.index)
            {
                if had_tool_calls {
                    lease::hold_for_tools(
                        &mut st.engine,
                        slot,
                        now,
                        tool_timeout_s as f64 / 2.0,
                        tool_timeout_s as f64,
                    );
                } else {
                    lease::end_run(&mut st.engine, slot, now);
                }
            }
            run_pass_state(st, &view, now, &mut SinkRun::default());
        }
        rt.kicked.notify_waiters();
    }

    /// The stall map snapshot for the dashboard: session → (code, numbers).
    pub fn stalls(&self, url: &str) -> Vec<StallRow> {
        let Some(rt) = self.get(url) else {
            return Vec::new();
        };
        let st = rt.state.lock_or_recover();
        let mut v: Vec<StallRow> = st
            .stalls
            .iter()
            .map(|(s, (r, n))| (s.clone(), r.code().to_string(), n.clone()))
            .collect();
        v.sort();
        v
    }

    /// Mark the timer task for `url` as started (spawn-once guard: `true`
    /// the first time, `false` afterwards).
    pub fn claim_timer(&self, url: &str) -> bool {
        self.get(url)
            .is_some_and(|rt| !rt.timer_running.swap(true, Ordering::SeqCst))
    }

    /// Run one pass on every engine and return the nearest wake-up across
    /// engines (a caller without per-engine loops can drive all of them).
    pub fn tick(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut next: Option<Duration> = None;
        for rt in self.engines.lock_or_recover().values() {
            rt.run_pass(now);
            rt.kicked.notify_waiters();
            next = Some(next.map_or(rt.wake_after(), |n| n.min(rt.wake_after())));
        }
        next
    }

    /// Evictions spent from the budget on one engine (dashboard counter).
    pub fn evictions_in_window(&self, url: &str) -> usize {
        self.get(url)
            .map(|rt| {
                let st = rt.state.lock_or_recover();
                st.engine.evictions_in_window(Instant::now())
            })
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SchedulerMode;
    use crate::scheduler::engine::Class;

    fn reg() -> SchedulerRegistry {
        let r = SchedulerRegistry::new();
        r.set_enabled(true);
        r
    }

    #[test]
    fn scheduler_fair_unchanged() {
        // Same backends, `scheduler: fair` config: the registry keeps its
        // hands off — kind_of says Fair, no runtime exists, and grant is a
        // no-op (`None`), so the fair dispatch path runs exactly as before.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://fair", Some(SchedulerMode::Fair), Some(4)),
            SchedulerKind::Fair
        );
        assert!(!r.has("http://fair"));
        assert_eq!(r.grant("http://fair", &GrantReq { session: "s1", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None }), None);
        assert!(r.urls().is_empty());
        // With the registry off entirely (no scheduler settings in the
        // config), even a slot-reporting engine reads Fair.
        let off = SchedulerRegistry::new();
        assert_eq!(off.kind_of(None, Some(4)), SchedulerKind::Fair);
        assert_eq!(off.sync_backend("http://e", None, Some(4)), SchedulerKind::Fair);
        assert!(!off.has("http://e"));
    }

    #[test]
    fn lease_admission_and_hold() {
        // Lease mode on a 1-slot engine: the first request is granted, the
        // second waits while the slot is ACTIVE, and a tool wait HELDS the
        // slot so its own session keeps it across the wait.
        let r = reg();
        assert_eq!(
            r.sync_backend("http://e", Some(SchedulerMode::Lease), Some(1)),
            SchedulerKind::Lease
        );
        assert!(r.has("http://e"));
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None }), Some(true));
        // a's turn is ACTIVE; b queues with a stall, no slot.
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: true, warm: false, uncached_tokens: 0, max_queue_s: None }), Some(false));
        let stalls = r.stalls("http://e");
        assert!(stalls.iter().any(|(s, _, _)| s == "b"), "b carries its stall");
        // a finishes its turn with tool calls: the slot HELDS; b still waits
        // (a tool wait keeps the lease), a's follow-up is granted directly.
        r.note_turn_end("http://e", "a", true, 600_000, 30);
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None }), Some(false));
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: false, warm: true, uncached_tokens: 0, max_queue_s: None }), Some(true));
        // a ends its run clean: the lease parks; the parked holder takes it
        // back within grace, and b waits for the park grace to pass.
        r.note_turn_end("http://e", "a", false, 1200, 600);
        assert_eq!(r.grant("http://e", &GrantReq { session: "a", class: Class::Normal, run_start: true, warm: true, uncached_tokens: 0, max_queue_s: None }), Some(true), "parked holder");
        assert_eq!(r.grant("http://e", &GrantReq { session: "b", class: Class::Normal, run_start: false, warm: false, uncached_tokens: 0, max_queue_s: None }), Some(false), "park grace");
        // The timer wake is a real duration, and tick runs every engine.
        let rt = r.get("http://e").unwrap();
        assert!(rt.wake_after() <= Duration::from_secs(5));
        assert!(r.tick().is_some() || r.urls().is_empty());
    }
}
