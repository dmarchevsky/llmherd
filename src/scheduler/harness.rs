//! The harness-facing queue contract (spec `request-api`; tasks 8.1–8.2):
//! queue-control header parsing, the queue-hold decision a harness profile
//! drives, the give-up answers (`429 + Retry-After`, SSE error events) and
//! the queue-place memory a harness retry reuses.
//!
//! Profiles themselves parse in [`crate::scheduler::config`] (matching by
//! tenant label or `User-Agent`, built-in `pi` fallback). This module acts on
//! them: what bytes a waiting request gets and when. The dispatcher owns the
//! tokio plumbing (timers, the SSE pump); every decision here is pure and
//! test-driven with a virtual clock.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::scheduler::config::{HarnessProfile, HoldMode, SchedulerSettings};
use crate::scheduler::engine::Class;

/// The largest accepted header value for `X-Tool-Timeout` and
/// `X-Max-Queue-Seconds` (seconds); outside 1..=this the value is junk.
pub const MAX_HEADER_SECONDS: u64 = 86_400;

/// The SSE keepalive comment written while an early-headers hold waits.
/// A viewer that shows an agent session's stream renders comments, so the
/// wait is visible without front-end work.
pub const KEEPALIVE_FRAME: &[u8] = b": ka\n\n";

/// `X-Tool-Timeout: <seconds>`: the longest tool timeout the harness will
/// apply to a tool call answering this request's response. Missing,
/// malformed or out-of-range is junk — read as absent.
pub fn parse_tool_timeout(raw: Option<&str>) -> Option<u64> {
    parse_bounded_seconds(raw)
}

/// `X-Max-Queue-Seconds: <seconds>`: the bound on a `low`/`background` run
/// start's queue wait. Junk is ignored as if absent.
pub fn parse_max_queue_seconds(raw: Option<&str>) -> Option<u64> {
    parse_bounded_seconds(raw)
}

fn parse_bounded_seconds(raw: Option<&str>) -> Option<u64> {
    let secs: u64 = raw?.trim().parse().ok()?;
    (1..=MAX_HEADER_SECONDS).contains(&secs).then_some(secs)
}

/// The tool-wait bound for a response: the request's `X-Tool-Timeout`, else
/// the harness profile's override, else the global `default_tool_timeout_s`.
pub fn tool_timeout_s(
    header: Option<u64>,
    profile: &HarnessProfile,
    settings: &SchedulerSettings,
) -> u64 {
    header
        .or(profile.default_tool_timeout_s)
        .unwrap_or(settings.default_tool_timeout_s)
}

/// The effective `X-Max-Queue-Seconds` bound for a request: only a
/// `low`/`background` run start carries one (spec: the proxy ignores it for
/// other classes), and a boosted run ignores it entirely.
pub fn max_queue_bound(
    header: Option<u64>,
    class: Class,
    run_start: bool,
    boosted: bool,
) -> Option<Duration> {
    if boosted || !run_start || !class.is_yielding() {
        return None;
    }
    header.map(Duration::from_secs)
}

/// The resolved hold mode for one request: `stream_aware` reads the request's
/// own `stream` flag.
pub fn hold_mode_for(profile: &HarnessProfile, streaming: bool) -> HoldMode {
    profile.hold_mode.resolve(streaming)
}

/// What a queue hold does next. The dispatcher drives this from its
/// `select!` over {dispatch, keepalive tick, hold deadline, give-up}.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldStep {
    /// Send the `200` response headers now (early headers, at once).
    SendHeaders,
    /// Write one SSE keepalive comment (`: ka\n\n`) into the open stream.
    Keepalive,
    /// Wait quietly for the next timer (`late_headers`) or the next
    /// keepalive deadline (`early_headers`).
    Wait,
    /// The request dispatched: continue (early headers: stream into the same
    /// response; late headers: start streaming the real answer).
    Dispatch,
    /// Give up an early-headers hold: end the stream with an SSE error event.
    ErrorEvent,
    /// Give up a late-headers hold: answer `429 + Retry-After`.
    Answer429,
}

/// The hold state machine for one queued request. `advance` is pure: the
/// caller passes the elapsed clock, the machine stores only what happened.
#[derive(Clone, Debug)]
pub struct Hold {
    /// The resolved hold mode for this request.
    pub mode: HoldMode,
    /// Keepalive interval while an early-headers hold waits.
    pub keepalive: Duration,
    /// The hold deadline; `max_hold_s` does NOT apply to early-header holds.
    pub max_hold: Option<Duration>,
    /// Whether the `200` headers went out already.
    pub headers_sent: bool,
    /// When the last keepalive comment was written.
    last_comment: Option<Duration>,
}

impl Hold {
    /// A fresh hold for one request under `profile`.
    pub fn new(profile: &HarnessProfile, streaming: bool) -> Self {
        let mode = hold_mode_for(profile, streaming);
        Hold {
            mode,
            keepalive: Duration::from_secs(profile.keepalive_s.max(1)),
            max_hold: match mode {
                HoldMode::LateHeaders => Some(Duration::from_secs(profile.max_hold_s)),
                _ => None,
            },
            headers_sent: false,
            last_comment: None,
        }
    }

    /// Whether this hold is the early-headers kind (stream open while waiting).
    pub fn early(&self) -> bool {
        self.mode == HoldMode::EarlyHeaders
    }

    /// Is the hold past its deadline (late headers only)?
    pub fn past_hold(&self, waited: Duration) -> bool {
        self.max_hold.is_some_and(|m| waited >= m)
    }

    /// Decide the next step at `waited`, given the pass just said `give_up`
    /// (max_queue_s expired, engine removed, shutdown) or dispatch happened.
    /// `keepalive_due` is this hold's own timer having fired.
    pub fn advance(&mut self, waited: Duration, dispatch: bool, give_up: bool) -> HoldStep {
        if dispatch {
            return HoldStep::Dispatch;
        }
        if give_up {
            return if self.early() {
                HoldStep::ErrorEvent
            } else {
                HoldStep::Answer429
            };
        }
        match self.mode {
            HoldMode::EarlyHeaders => {
                if !self.headers_sent {
                    self.headers_sent = true;
                    self.last_comment = None; // the first comment rides the headers
                    return HoldStep::SendHeaders;
                }
                if self.last_comment.is_none_or(|t| waited.saturating_sub(t) >= self.keepalive) {
                    self.last_comment = Some(waited);
                    return HoldStep::Keepalive;
                }
                HoldStep::Wait
            }
            HoldMode::LateHeaders => {
                if self.past_hold(waited) {
                    return HoldStep::Answer429;
                }
                HoldStep::Wait
            }
            HoldMode::StreamAware => HoldStep::Wait, // resolved at new()
        }
    }

    /// Time to the next internal deadline: the keepalive tick (early) or the
    /// hold deadline (late). `None` = wait for an event only.
    pub fn next_timer(&self, waited: Duration) -> Option<Duration> {
        match self.mode {
            HoldMode::EarlyHeaders => match self.last_comment {
                None => Some(Duration::ZERO),
                Some(since) => {
                    Some(self.keepalive.saturating_sub(waited.saturating_sub(since)))
                }
            },
            HoldMode::LateHeaders => {
                let m = self.max_hold?;
                Some(m.saturating_sub(waited))
            }
            HoldMode::StreamAware => None,
        }
    }
}

/// `Retry-After` from the estimated time to the next free slot: whole
/// seconds, clamped 5–120 s (spec "Queue give-up answers with Retry-After").
pub fn retry_after_s(estimate_s: f64) -> u64 {
    if !estimate_s.is_finite() {
        return 30;
    }
    (estimate_s.round() as i64).clamp(5, 120) as u64
}

/// The JSON error body of a queue give-up: the stall reason rides along so
/// the harness (and the Logs page) can see why the wait ended.
pub fn give_up_body(status: u16, stall_code: &str, retry_after: u64) -> serde_json::Value {
    serde_json::json!({
        "error": {
            "message": format!("queue wait ended ({})", stall_code),
            "type": "rate_limit_error",
            "code": "queue_give_up",
            "queue_stall": stall_code,
            "retry_after": retry_after,
            "status": status,
        }
    })
}

/// The give-up answers the dispatcher sends: headers for a `429`
/// (`Retry-After` plus the stall code — the harness header is always
/// included) and the SSE error event that ends an early-headers stream.
///
/// * [`answer_429`] — the `(status, headers, body)` triple for a late-headers
///   hold or a `max_queue_s` skip.
/// * [`error_event`] — the SSE `event: error` frame for an early-headers hold.
///
/// ## Example
///
/// ```text
/// let (status, headers, body) = answer_429(30, "no_slot");
/// assert_eq!(status, 429);
/// // headers: [("Retry-After", "30"), ("X-Queue-Stall", "no_slot")]
/// assert_eq!(body["error"]["queue_stall"], "no_slot");
/// ```
pub fn answer_429(retry_after: u64, stall_code: &str) -> (u16, Vec<(String, String)>, serde_json::Value) {
    (
        429,
        vec![
            ("Retry-After".to_string(), retry_after.to_string()),
            ("X-Queue-Stall".to_string(), stall_code.to_string()),
        ],
        give_up_body(429, stall_code, retry_after),
    )
}

/// The SSE frame that ends an early-headers hold without a dispatch.
pub fn error_event(stall_code: &str, retry_after: u64) -> String {
    format!(
        "event: error\ndata: {}\n\n",
        give_up_body(429, stall_code, retry_after)
    )
}

/// The queue-place memory behind "a retry inside `Retry-After` + grace keeps
/// its place": when a request is skipped (429), its (session key, run
/// identity) earns a place worth `Retry-After + retry_place_grace_s`. A
/// matching retry claims it once; later requests join at the tail.
#[derive(Default)]
pub struct PlaceBook {
    grace: Duration,
    places: HashMap<(String, String), Instant>,
}

impl PlaceBook {
    /// A fresh book with `retry_place_grace_s` added to every answered
    /// `Retry-After`.
    pub fn new(grace: Duration) -> Self {
        PlaceBook {
            grace,
            places: HashMap::new(),
        }
    }

    /// Note a skip answer: the place lives until
    /// `now + retry_after + retry_place_grace_s`.
    pub fn note_skipped(&mut self, session: &str, run_id: &str, now: Instant, retry_after: Duration) {
        self.places
            .insert((session.to_string(), run_id.to_string()), now + retry_after + self.grace);
    }

    /// Claim a remembered place: `true` = the retry resumes at its old queue
    /// position (and the place is spent). An expired or absent place is false
    /// — the request joins at the tail.
    pub fn claim(&mut self, session: &str, run_id: &str, now: Instant) -> bool {
        let key = (session.to_string(), run_id.to_string());
        match self.places.get(&key).copied() {
            Some(deadline) if now <= deadline => {
                self.places.remove(&key);
                true
            }
            Some(_) => {
                self.places.remove(&key);
                false
            }
            None => false,
        }
    }

    /// Drop places whose window has passed (called from the per-engine tick).
    pub fn prune(&mut self, now: Instant) {
        self.places.retain(|_, deadline| *deadline > now);
    }

    /// Places currently held (tests, dashboard).
    pub fn len(&self) -> usize {
        self.places.len()
    }

    /// Whether no place is held.
    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }
}

/// The run identity a retry must repeat to claim its queue place: the
/// scheduler's session key plus what identifies the run start (its first
/// prompt's tag). The dispatcher builds it from the same `derive_session_key`
/// identity and the run-start marker.
pub fn run_identity(session_key: &str, run_start_marker: &str) -> String {
    format!("{session_key}\u{1}{run_start_marker}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::config::pi_profile;

    fn profile(mode: HoldMode) -> HarnessProfile {
        HarnessProfile {
            name: "mock".into(),
            match_label: None,
            match_user_agent: None,
            hold_mode: mode,
            keepalive_s: 15,
            max_hold_s: 60,
            retries: 3,
            retry_backoff_s: 2,
            provider_retries: false,
            default_tool_timeout_s: None,
        }
    }

    #[test]
    fn headers() {
        // X-Tool-Timeout / X-Max-Queue-Seconds: junk is absent, range 1..=86400.
        assert_eq!(parse_tool_timeout(Some("300")), Some(300));
        assert_eq!(parse_tool_timeout(Some(" soon ")), None);
        assert_eq!(parse_tool_timeout(Some("0")), None);
        assert_eq!(parse_tool_timeout(Some("86401")), None);
        assert_eq!(parse_tool_timeout(Some("86400")), Some(86_400));
        assert_eq!(parse_tool_timeout(None), None);
        assert_eq!(parse_max_queue_seconds(Some("60")), Some(60));
        assert_eq!(parse_max_queue_seconds(Some("soon")), None);
        assert_eq!(parse_max_queue_seconds(Some("-5")), None);

        // Timeout precedence: header, then profile override, then global.
        let s = SchedulerSettings::default();
        let p = pi_profile();
        assert_eq!(tool_timeout_s(Some(300), &p, &s), 300);
        assert_eq!(tool_timeout_s(None, &p, &s), s.default_tool_timeout_s);
        let mut p2 = p.clone();
        p2.default_tool_timeout_s = Some(120);
        assert_eq!(tool_timeout_s(None, &p2, &s), 120);
        assert_eq!(tool_timeout_s(Some(30), &p2, &s), 30);

        // X-Max-Queue-Seconds scoping: low/background run starts only, never
        // while boosted.
        let h = Some(60);
        assert_eq!(
            max_queue_bound(h, Class::Low, true, false),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            max_queue_bound(h, Class::Background, true, false),
            Some(Duration::from_secs(60))
        );
        assert_eq!(max_queue_bound(h, Class::Normal, true, false), None);
        assert_eq!(max_queue_bound(h, Class::High, true, false), None);
        assert_eq!(max_queue_bound(h, Class::Top, true, false), None);
        assert_eq!(max_queue_bound(h, Class::Low, false, false), None, "mid-run ignores it");
        assert_eq!(max_queue_bound(h, Class::Low, true, true), None, "boost ignores it");
    }

    #[test]
    fn hold() {
        // "429 timing with a mock profile": late_headers holds silence until
        // max_hold_s, then answers 429 + Retry-After before any dispatch.
        let late = profile(HoldMode::LateHeaders); // max_hold 60 s
        let mut h = Hold::new(&late, false);
        assert_eq!(h.mode, HoldMode::LateHeaders);
        for s in 1..60u64 {
            assert_eq!(
                h.advance(Duration::from_secs(s), false, false),
                HoldStep::Wait,
                "silent until the deadline"
            );
        }
        assert_eq!(
            h.advance(Duration::from_secs(60), false, false),
            HoldStep::Answer429
        );
        // A dispatch before the deadline streams the real answer.
        let mut h = Hold::new(&late, false);
        assert_eq!(h.advance(Duration::from_secs(59), true, false), HoldStep::Dispatch);
        // max_queue_s give-up on a late hold is the same 429 answer.
        let mut h = Hold::new(&late, false);
        assert_eq!(h.advance(Duration::from_secs(5), false, true), HoldStep::Answer429);

        // early_headers: 200 at once, a keepalive every 15 s, max_hold does
        // NOT apply; a give-up ends the stream with an error event.
        let early = profile(HoldMode::EarlyHeaders);
        let mut h = Hold::new(&early, true);
        assert_eq!(h.advance(Duration::ZERO, false, false), HoldStep::SendHeaders);
        assert_eq!(h.advance(Duration::from_secs(1), false, false), HoldStep::Keepalive);
        // Next comment after keepalive_s from the last one, not before.
        for s in 1..16u64 {
            assert_eq!(h.advance(Duration::from_secs(s), false, false), HoldStep::Wait);
        }
        assert_eq!(h.advance(Duration::from_secs(16), false, false), HoldStep::Keepalive);
        // Past the profile's max_hold: early holds keep waiting (no 429).
        assert_eq!(
            h.advance(Duration::from_secs(61), false, false),
            HoldStep::Keepalive,
            "max_hold_s does not apply to early headers"
        );
        // Give-up paths (max_queue expired, engine removed, shutdown): error event.
        assert_eq!(h.advance(Duration::from_secs(62), false, true), HoldStep::ErrorEvent);
        // Dispatch mid-wait streams into the same response.
        let mut h = Hold::new(&early, true);
        assert_eq!(h.advance(Duration::ZERO, false, false), HoldStep::SendHeaders);
        assert_eq!(h.advance(Duration::from_secs(30), true, false), HoldStep::Dispatch);

        // stream_aware (the pi profile): streaming gets early, the rest late.
        let pi = pi_profile();
        assert_eq!(hold_mode_for(&pi, true), HoldMode::EarlyHeaders);
        assert_eq!(hold_mode_for(&pi, false), HoldMode::LateHeaders);
        let h = Hold::new(&pi, true);
        assert_eq!(h.next_timer(Duration::ZERO), Some(Duration::ZERO));
        let h2 = Hold::new(&pi, false);
        assert_eq!(h2.next_timer(Duration::ZERO), Some(Duration::from_secs(270)));
        let _ = &h;

        // Keepalive frame is an SSE comment.
        assert_eq!(KEEPALIVE_FRAME, b": ka\n\n");
    }

    #[test]
    fn give_up() {
        // Retry-After: estimate clamped 5–120 s.
        assert_eq!(retry_after_s(20.4), 20);
        assert_eq!(retry_after_s(2.0), 5);
        assert_eq!(retry_after_s(500.0), 120);
        assert_eq!(retry_after_s(f64::NAN), 30);

        // The 429 answer always carries the harness headers and the stall.
        let (status, headers, body) = answer_429(30, "no_slot");
        assert_eq!(status, 429);
        assert!(headers.iter().any(|(k, v)| k == "Retry-After" && v == "30"));
        assert!(headers.iter().any(|(k, v)| k == "X-Queue-Stall" && v == "no_slot"));
        assert_eq!(body["error"]["queue_stall"], "no_slot");

        // The early-headers give-up frame ends the stream with the same story.
        let ev = error_event("load_high", 10);
        assert!(ev.starts_with("event: error\ndata: "));
        assert!(ev.contains("load_high"));

        // "Retry inside the window keeps its place": a skip with
        // Retry-After 30 + grace 30 lives 60 s; 20 s later the retry resumes
        // at its old place; a later one joins at the tail.
        let t = Instant::now();
        let mut book = PlaceBook::new(Duration::from_secs(30));
        book.note_skipped("s1", "r1", t, Duration::from_secs(30));
        assert!(book.claim("s1", "r1", t + Duration::from_secs(20)));
        assert!(!book.claim("s1", "r1", t + Duration::from_secs(21)), "place spent once");
        book.note_skipped("s1", "r2", t, Duration::from_secs(30));
        assert!(
            !book.claim("s1", "r2", t + Duration::from_secs(61)),
            "past Retry-After + grace the retry joins at the tail"
        );
        assert!(!book.claim("s2", "r1", t), "a different session has no place");
        // prune clears expired places.
        book.note_skipped("s3", "r1", t, Duration::ZERO);
        assert_eq!(book.len(), 1);
        book.prune(t + Duration::from_secs(31));
        assert!(book.is_empty());
        // A different run identity of the same session does not inherit.
        book.note_skipped("s4", "rA", t, Duration::from_secs(30));
        assert!(!book.claim("s4", "rB", t));
        assert_eq!(
            run_identity("sess", "marker"),
            "sess\u{1}marker",
            "identity binds the session key to the run marker"
        );
    }
}
