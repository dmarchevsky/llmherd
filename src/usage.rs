//! Persistent token usage ledger: who spent which tokens, since when.
//!
//! [`crate::metrics`] answers "what is running now" and its counters die with
//! the process; the Activity journal answers "the last `history_hours`" and
//! rotates itself away. Neither can honestly answer "this month" or "all
//! time". This module keeps one compact, durable answer: every served
//! generation adds its input / cache-served / output tokens to a row keyed
//! by user × key label × model × backend, so the dashboard (see
//! [`crate::web::usage_api`]) can total tokens by any of those dimensions,
//! optionally broken down per day ([`Split`]), over any period.
//!
//! The store is deliberately small. Recent hours stay in hour buckets (so a
//! rolling 24 h stays near-exact); once an hour ages out of that window its
//! rows fold into a bucket for its local calendar day, and day buckets
//! simply accumulate — a year of them is still small. The whole store is
//! rewritten atomically to `llmherd-usage.json` next to the activity
//! journal; a restart reloads it, so updates and restarts never reset the
//! totals. A crash between rewrites loses at most the flush interval.
//!
//! Week, month and custom ranges are local-calendar concepts, so day keys
//! are local date strings (`YYYY-MM-DD`) and period boundaries convert
//! through the system timezone (via `libc`) at query time — a DST shift can
//! never split a bucket.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::lock::LockExt;

/// Hour buckets kept for this long before their rows fold into day buckets.
pub const HOUR_WINDOW_HOURS: u64 = 48;
/// Cap on distinct users (then key labels, models, backends) — surplus
/// identities fold their tokens into that dimension's `other` row, so a
/// churning `X-User-ID` cannot grow the store without bound. Same
/// philosophy as the Prometheus label caps (see the `metrics` spec).
const CAP_USERS: usize = 500;
const CAP_KEYS: usize = 500;
const CAP_MODELS: usize = 200;
const CAP_BACKENDS: usize = 64;
/// How many entity-day rows a split query returns: the biggest ones, so a
/// year of a churning fleet cannot turn one dashboard request into tens of
/// megabytes of JSON. The summary and `days` always count everything.
const MAX_SPLIT_ROWS: usize = 500;
const OTHER: &str = "other";
const HOUR_MS: u64 = 3_600_000;

/// What one request (or one bucket row) contributed. `cached` is a part of
/// `input`, never extra on top: total tokens are `input + output`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    /// Prompt tokens the backend was given.
    pub input: u64,
    /// Prompt tokens the backend served from its KV cache (0 when the
    /// backend reports no cache split — honestly unknown, not "free").
    pub cached: u64,
    pub output: u64,
    pub requests: u64,
}

impl Counts {
    fn add(&mut self, o: &Counts) {
        self.input += o.input;
        self.cached += o.cached;
        self.output += o.output;
        self.requests += o.requests;
    }
    /// Total tokens: what a total figure shows. Cached share is inside input.
    pub fn total(&self) -> u64 {
        self.input + self.output
    }
}

/// One ledger row's identity: the four dimensions a request is attributed to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Dims {
    user: String,
    key: String,
    model: String,
    backend: String,
}

/// The optional second dimension a query breaks its rows down by. Only day
/// exists today; [`Split::None`] is the single-dimension answer the page has
/// always asked for, and its rows keep the shape they have on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    None,
    Day,
}

impl Split {
    /// `""` is no split (the parameter absent), an unknown value is `None`.
    pub fn parse(s: &str) -> Option<Split> {
        Some(match s {
            "" => Split::None,
            "day" => Split::Day,
            _ => return None,
        })
    }
}

/// What one table/chart row groups by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    User,
    UserKey,
    Model,
    Backend,
    Day,
}

impl Group {
    pub fn parse(s: &str) -> Option<Group> {
        Some(match s {
            "user" => Group::User,
            "userkey" => Group::UserKey,
            "model" => Group::Model,
            "backend" => Group::Backend,
            "day" => Group::Day,
            _ => return None,
        })
    }
}

/// Exact-match filters combined with AND; `None` accepts anything, a list
/// accepts any of its entries. A `user` entry is a bare client name (any
/// key of that client) or `name\tkey-label` (that client's one key) — the
/// same scope rule the Overview applies (see `web::overview::Scope`).
#[derive(Debug, Default)]
pub struct Filters {
    pub user: Option<HashSet<String>>,
    pub model: Option<HashSet<String>>,
    pub backend: Option<HashSet<String>>,
}

impl Filters {
    fn matches(&self, d: &Dims) -> bool {
        self.user.as_ref().is_none_or(|s| {
            s.contains(&d.user) || s.contains(&format!("{}\t{}", d.user, d.key))
        }) && self.model.as_ref().is_none_or(|s| s.contains(&d.model))
            && self.backend.as_ref().is_none_or(|s| s.contains(&d.backend))
    }
    fn any(&self) -> bool {
        self.user.is_some() || self.model.is_some() || self.backend.is_some()
    }
}

/// The period a total covers, already resolved to epoch ms + local date
/// strings so aggregation is a plain range walk.
#[derive(Debug)]
pub struct Period {
    /// Hour buckets starting in `[hour_from_ms, hour_to_ms)` join the sum.
    pub hour_from_ms: u64,
    pub hour_to_ms: u64,
    /// Day buckets with key in `[day_from, day_to]` (inclusive) join the sum.
    pub day_from: Option<String>,
    pub day_to: Option<String>,
}

/// The periods the Usage page offers. `Custom` carries either local dates
/// (`YYYY-MM-DD`, inclusive on both ends) or epoch-millisecond ends (all
/// digits), validated by [`Period::of`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeriodKind {
    Last24h,
    Week,
    Month,
    All,
    Custom(String, String),
}

impl PeriodKind {
    pub fn parse(s: &str) -> Option<PeriodKind> {
        Some(match s {
            "24h" => PeriodKind::Last24h,
            "week" => PeriodKind::Week,
            "month" => PeriodKind::Month,
            "all" => PeriodKind::All,
            _ => return None,
        })
    }
}

impl Period {
    /// Resolve a kind against `now_ms`. Local boundaries go through the
    /// system timezone (`mktime` normalizes a DST-gap midnight to a real
    /// instant; the date string keeps the bucket range correct either way).
    pub fn of(kind: &PeriodKind, now_ms: u64) -> Result<Period, String> {
        let today = local_date(now_ms);
        Ok(match kind {
            PeriodKind::Last24h => Period {
                hour_from_ms: now_ms.saturating_sub(24 * HOUR_MS),
                hour_to_ms: now_ms,
                // Day buckets hold only dates older than the hour window,
                // so "today onwards" keeps them all out.
                day_from: Some(today),
                day_to: None,
            },
            PeriodKind::Week => {
                // This week's Monday, by calendar arithmetic: `mktime`
                // normalizes the shifted mday, so month/year edges and a
                // DST day of 23 or 25 hours cannot drift the boundary.
                let monday = date_shift(&today, -(weekday_mon0(now_ms) as i64))?;
                Period {
                    hour_from_ms: monday.0,
                    hour_to_ms: now_ms,
                    day_from: Some(monday.1),
                    day_to: None,
                }
            }
            PeriodKind::Month => {
                let d = local_date(now_ms);
                let start = local_midnight_ms(&format!("{}-01", &d[..7]))?;
                Period {
                    hour_from_ms: start,
                    hour_to_ms: now_ms,
                    day_from: Some(format!("{}-01", &d[..7])),
                    day_to: None,
                }
            }
            PeriodKind::All => Period {
                hour_from_ms: 0,
                hour_to_ms: now_ms,
                day_from: None,
                day_to: None,
            },
            PeriodKind::Custom(from, to) if is_ms_end(from) && is_ms_end(to) => {
                // Epoch-millisecond ends: the hour window is the span
                // itself, and the inclusive day bounds are the local dates
                // of the ends — exactly what the date path derives. Hour
                // and day windows never double-count: a row lives in its
                // hour bucket until it folds into its day bucket, then only
                // there.
                let f = from
                    .parse::<u64>()
                    .map_err(|_| format!("{from} is out of range as an epoch-ms end"))?;
                let t = to
                    .parse::<u64>()
                    .map_err(|_| format!("{to} is out of range as an epoch-ms end"))?;
                if f >= t {
                    return Err(format!("{from} is not before {to}"));
                }
                Period {
                    hour_from_ms: f,
                    hour_to_ms: t,
                    day_from: Some(local_date(f)),
                    day_to: Some(local_date(t)),
                }
            }
            PeriodKind::Custom(from, to) => {
                let f = local_midnight_ms(from)?;
                let t = local_midnight_ms(to)?;
                if to > &today {
                    return Err(format!("the end date {to} is in the future"));
                }
                if f > t {
                    return Err(format!("{from} is after {to}"));
                }
                // The end is midnight after `to` by calendar arithmetic, not
                // `t + 24 h`: a DST day is 23 or 25 hours and a fixed span
                // would spill into (or clip off) an hour at the range end.
                let end = date_shift(to, 1)?.0;
                Period {
                    hour_from_ms: f,
                    hour_to_ms: end,
                    day_from: Some(from.clone()),
                    day_to: Some(to.clone()),
                }
            }
        })
    }
}

/// One grouped row: what a table line / chart bar shows. `sub` is the row's
/// local day (`YYYY-MM-DD`) when the query split by day, and empty when it
/// did not — an unsplit answer therefore looks exactly as it always did.
#[derive(Debug)]
pub struct Row {
    pub label: String,
    pub sub: String,
    pub counts: Counts,
}

/// The answer to one (group, split, filters, period) query. `options` carries
/// the distinct filter values that exist in the period regardless of the
/// filters, so a UI can keep the current pick in its list. `days` is complete
/// whatever the row cap dropped, so a chart drawn from it still sums to
/// `counts`; `rows_total` is how many rows the query matched before the cap.
#[derive(Debug, Default)]
pub struct Totals {
    pub counts: Counts,
    pub rows: Vec<Row>,
    pub days: Vec<Row>,
    pub rows_total: usize,
    pub users: Vec<String>,
    pub models: Vec<String>,
    pub backends: Vec<String>,
    /// True when day buckets joined a sum whose ends do not sit on whole-day
    /// bounds: the folded days at the edges count whole, the ledger holds no
    /// finer rows there. A caller labels its answer accordingly.
    pub day_partial: bool,
}

#[derive(Default)]
struct Store {
    /// epoch-hour → rows that finished in it.
    hours: BTreeMap<u64, BTreeMap<Dims, Counts>>,
    /// local date → rows folded out of the hour window.
    days: BTreeMap<String, BTreeMap<Dims, Counts>>,
    seen_users: HashSet<String>,
    seen_keys: HashSet<String>,
    seen_models: HashSet<String>,
    seen_backends: HashSet<String>,
}

/// Whether the period's day bounds coincide with the hour window's ends: if
/// they do, any day bucket that joined covers whole days exactly (the named
/// periods and the date-string custom path always align; only an
/// epoch-millisecond span can cut a day in pieces).
fn whole_day_ends(p: &Period) -> bool {
    let start_ok = match &p.day_from {
        None => true,
        Some(d) => local_midnight_ms(d).map_or(true, |m| m == p.hour_from_ms),
    };
    let end_ok = match &p.day_to {
        None => true,
        Some(d) => date_shift(d, 1).map_or(true, |(end, _)| end == p.hour_to_ms),
    };
    start_ok && end_ok
}

/// The ledger. Cheap to share behind `AppState`'s `Arc`; every request adds
/// one `record`, one background loop calls [`Self::flush_if_dirty`].
#[derive(Default)]
pub struct UsageLedger {
    store: Mutex<Store>,
    path: Mutex<Option<String>>,
    dirty: AtomicBool,
}

/// One bucket's rows as they sit on disk: `[dims..., counts...]` tuples.
type FileRows = Vec<(String, String, String, String, u64, u64, u64, u64)>;

fn to_file_rows(b: &BTreeMap<Dims, Counts>) -> FileRows {
    b.iter()
        .map(|(d, c)| {
            (
                d.user.clone(),
                d.key.clone(),
                d.model.clone(),
                d.backend.clone(),
                c.input,
                c.cached,
                c.output,
                c.requests,
            )
        })
        .collect()
}

fn from_file_rows(rows: FileRows) -> BTreeMap<Dims, Counts> {
    rows.into_iter()
        .map(|(u, k, m, b, input, cached, output, requests)| {
            (
                Dims {
                    user: u,
                    key: k,
                    model: m,
                    backend: b,
                },
                Counts {
                    input,
                    cached,
                    output,
                    requests,
                },
            )
        })
        .collect()
}

/// The ledger's view of a finished response. The caller must have seen the
/// backend actually report usage: a `Timing` built without it carries
/// estimates, and estimates never enter a file that outlives the process.
pub fn counts_from(timing: &crate::stats::Timing) -> Counts {
    Counts {
        input: timing.prompt_tokens,
        cached: timing
            .prefill
            .map(|(_, evaluated)| timing.prompt_tokens.saturating_sub(evaluated))
            .unwrap_or(0),
        output: timing.completion_tokens,
        requests: 1,
    }
}

/// The persisted file. Compact positional rows; the format version leaves
/// room to change it without silently mis-reading an old file.
#[derive(Serialize, Deserialize, Default)]
struct FileV1 {
    v: u8,
    #[serde(default)]
    days: BTreeMap<String, FileRows>,
    #[serde(default)]
    hours: BTreeMap<String, FileRows>,
}

impl UsageLedger {
    /// Read `path` into the store and remember it as the flush target. A
    /// missing file is fine (first boot); an unreadable one is an error the
    /// caller logs — the ledger then serves from memory, like every other
    /// persisted component when its file cannot be opened.
    pub fn attach(&self, path: String) -> Result<(), String> {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                *self.path.lock_or_recover() = Some(path);
                return Ok(());
            }
            Err(e) => {
                return Err(format!(
                    "cannot read {path}: {e}; token totals stay in memory only this run"
                ))
            }
        };
        let file: FileV1 = match serde_json::from_str(&text) {
            Ok(f) => f,
            Err(e) => {
                // A file we cannot parse gets a `.bad` side copy and a fresh
                // ledger on the same path. Refusing to persist from here on
                // would silently reset the totals at every restart instead.
                let bad = format!("{path}.bad");
                return match std::fs::rename(&path, &bad) {
                    Ok(()) => {
                        *self.path.lock_or_recover() = Some(path.clone());
                        self.dirty.store(true, Ordering::Relaxed);
                        Err(format!(
                            "cannot parse {path}: {e}; the bad file is kept as {bad} and a new ledger starts here"
                        ))
                    }
                    Err(r) => Err(format!(
                        "cannot parse {path}: {e}; keeping it untouched ({}; token totals stay in memory only this run)",
                        r
                    )),
                };
            }
        };
        let mut store = self.store.lock_or_recover();
        for (h, rows) in file.hours {
            let hour: u64 = h.parse().unwrap_or(0);
            store
                .hours
                .entry(hour)
                .or_default()
                .extend(from_file_rows(rows));
        }
        for (d, rows) in file.days {
            store
                .days
                .entry(d)
                .or_default()
                .extend(from_file_rows(rows));
        }
        reindex(&mut store);
        drop(store);
        *self.path.lock_or_recover() = Some(path);
        Ok(())
    }

    pub fn record(&self, at_ms: u64, user: &str, key: &str, model: &str, backend: &str, counts: Counts) {
        if counts.input + counts.output == 0 {
            return;
        }
        let mut store = self.store.lock_or_recover();
        fold_hours(&mut store, at_ms);
        let user = cap(&mut store.seen_users, user, CAP_USERS);
        let key = cap(&mut store.seen_keys, key, CAP_KEYS);
        let model = cap(&mut store.seen_models, model, CAP_MODELS);
        let backend = cap(&mut store.seen_backends, backend, CAP_BACKENDS);
        store
            .hours
            .entry(at_ms / HOUR_MS)
            .or_default()
            .entry(Dims {
                user,
                key,
                model,
                backend,
            })
            .or_default()
            .add(&counts);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Sum the store for one (group, filters, period).
    pub fn totals(&self, group: Group, split: Split, filters: &Filters, period: &Period) -> Totals {
        // Splitting the day grouping by day is the same answer twice: the page
        // hides the control, and a hand-made query gets the plain day rows.
        let split = if group == Group::Day { Split::None } else { split };
        let store = self.store.lock_or_recover();
        let mut out = Totals::default();
        let mut rows: HashMap<(String, String), Counts> = HashMap::new();
        let mut days: HashMap<String, Counts> = HashMap::new();
        let mut option_sets: (HashSet<String>, HashSet<String>, HashSet<String>) = Default::default();
        let mut consume = |dims: &Dims,
                           counts: &Counts,
                           day: &str,
                           rows: &mut HashMap<(String, String), Counts>,
                           days: &mut HashMap<String, Counts>| {
            if !filters.any() {
                option_sets.0.insert(dims.user.clone());
                option_sets.1.insert(dims.model.clone());
                option_sets.2.insert(dims.backend.clone());
            }
            if !filters.matches(dims) {
                return;
            }
            out.counts.add(counts);
            if split == Split::Day {
                days.entry(day.to_string()).or_default().add(counts);
            }
            let label = match group {
                Group::User => dims.user.clone(),
                Group::UserKey => {
                    if dims.key == "none" {
                        dims.user.clone()
                    } else {
                        format!("{}:{}", dims.user, dims.key)
                    }
                }
                Group::Model => dims.model.clone(),
                Group::Backend => dims.backend.clone(),
                Group::Day => day.to_string(),
            };
            let sub = match split {
                Split::Day => day.to_string(),
                Split::None => String::new(),
            };
            rows.entry((label, sub)).or_default().add(counts);
        };
        for (&hour, bucket) in store
            .hours
            .range(period.hour_from_ms / HOUR_MS..=period.hour_to_ms / HOUR_MS)
        {
            let start_ms = hour * HOUR_MS;
            if start_ms < period.hour_from_ms || start_ms >= period.hour_to_ms {
                continue;
            }
            let day = local_date(start_ms);
            for (dims, counts) in bucket {
                consume(dims, counts, &day, &mut rows, &mut days);
            }
        }
        let mut day_rows = false;
        for (date, bucket) in &store.days {
            if period
                .day_from
                .as_ref()
                .is_some_and(|f| date < f)
                || period
                    .day_to
                    .as_ref()
                    .is_some_and(|t| date > t)
            {
                continue;
            }
            day_rows = true;
            for (dims, counts) in bucket {
                consume(dims, counts, date, &mut rows, &mut days);
            }
        }
        // A sum that joined day buckets on ends that are not whole-day bounds
        // counted its edge days whole — the fold erased anything finer.
        out.day_partial = day_rows && !whole_day_ends(period);
        let mut all: Vec<Row> = rows
            .into_iter()
            .map(|((label, sub), counts)| Row {
                label,
                sub,
                counts,
            })
            .collect();
        out.rows_total = all.len();
        if split == Split::Day {
            // Bound the list by size, keeping what spent the most …
            all.sort_by(|a, b| {
                b.counts
                    .total()
                    .cmp(&a.counts.total())
                    .then(a.label.cmp(&b.label))
                    .then(a.sub.cmp(&b.sub))
            });
            all.truncate(MAX_SPLIT_ROWS);
            // … and show what is left as a timeline: the day, then the biggest
            // entity within it.
            all.sort_by(|a, b| {
                a.sub
                    .cmp(&b.sub)
                    .then(b.counts.total().cmp(&a.counts.total()))
                    .then(a.label.cmp(&b.label))
            });
        } else if group == Group::Day {
            all.sort_by(|a, b| a.label.cmp(&b.label));
        } else {
            all.sort_by(|a, b| {
                b.counts
                    .total()
                    .cmp(&a.counts.total())
                    .then(a.label.cmp(&b.label))
            });
        }
        out.rows = all;
        out.days = days
            .into_iter()
            .map(|(label, counts)| Row {
                label,
                sub: String::new(),
                counts,
            })
            .collect();
        out.days.sort_by(|a, b| a.label.cmp(&b.label));
        if filters.any() {
            option_sets.0 = store.seen_users.clone();
            option_sets.1 = store.seen_models.clone();
            option_sets.2 = store.seen_backends.clone();
        }
        out.users = sorted(option_sets.0);
        out.models = sorted(option_sets.1);
        out.backends = sorted(option_sets.2);
        out
    }

    /// Sum of every token counted since the file began — the top-bar figure.
    pub fn total_tokens(&self) -> u64 {
        let store = self.store.lock_or_recover();
        store
            .hours
            .values()
            .flatten()
            .chain(store.days.values().flatten())
            .map(|(_, c)| c.total())
            .sum()
    }

    /// Rewrite the file when something changed since the last flush:
    /// serialize → tmp file → rename. Errors keep the ledger dirty so the
    /// next tick retries; a full disk must not lose the in-memory truth.
    pub fn flush_if_dirty(&self) {
        if !self.dirty.load(Ordering::Relaxed) {
            return;
        }
        let path = self.path.lock_or_recover().clone();
        let Some(path) = path else { return };
        let data = {
            let store = self.store.lock_or_recover();
            let file = FileV1 {
                v: 1,
                days: store
                    .days
                    .iter()
                    .map(|(d, b)| (d.clone(), to_file_rows(b)))
                    .collect(),
                hours: store
                    .hours
                    .iter()
                    .map(|(h, b)| (h.to_string(), to_file_rows(b)))
                    .collect(),
            };
            serde_json::to_string(&file)
        };
        let Ok(data) = data else { return };
        if write_atomic(&path, data.as_bytes()).is_ok() {
            self.dirty.store(false, Ordering::Relaxed);
        }
    }
}

/// Move hour buckets older than the window into their local-day bucket.
/// Runs at every record, so the store folds itself lazily and a long idle
/// spell costs nothing.
fn fold_hours(store: &mut Store, now_ms: u64) {
    let cutoff = now_ms / HOUR_MS - HOUR_WINDOW_HOURS;
    while store
        .hours
        .first_key_value()
        .is_some_and(|(h, _)| *h < cutoff)
    {        let Some((hour, bucket)) = store.hours.pop_first() else {
            break;
        };
        let date = local_date(hour * HOUR_MS);
        let day = store.days.entry(date).or_default();
        for (dims, counts) in bucket {
            day.entry(dims).or_default().add(&counts);
        }
    }
}

/// Keep `value` if the dimension has room, else route it to `other`. The
/// `other` row holds one slot inside the cap, so the accepted set (fold
/// row included) never grows past it.
fn cap(seen: &mut HashSet<String>, value: &str, max: usize) -> String {
    if seen.contains(value) {
        return value.to_string();
    }
    if value != OTHER && seen.len() + 1 < max {
        seen.insert(value.to_string());
        return value.to_string();
    }
    seen.insert(OTHER.to_string());
    OTHER.to_string()
}

/// Fill the dimension sets after a load (fold/cap decisions must see every
/// identity the file already holds).
fn reindex(store: &mut Store) {
    let dims = store
        .hours
        .values()
        .flatten()
        .chain(store.days.values().flatten())
        .map(|(d, _)| d.clone())
        .collect::<Vec<_>>();
    for d in dims {
        store.seen_users.insert(d.user);
        store.seen_keys.insert(d.key);
        store.seen_models.insert(d.model);
        store.seen_backends.insert(d.backend);
    }
}

fn sorted(v: HashSet<String>) -> Vec<String> {
    let mut v: Vec<String> = v.into_iter().collect();
    v.sort();
    v
}

fn write_atomic(path: &str, data: &[u8]) -> std::io::Result<()> {
    let tmp = format!("{path}.tmp");
    {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        f.write_all(data)?;
        f.flush()?;
        f.get_ref().sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    let _ = Path::new(path).exists();
    Ok(())
}

// ------------------------------------------------------------ local dates

/// Whether a `Custom` end reads as epoch milliseconds (all digits, non-empty)
/// rather than a local date string.
fn is_ms_end(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

/// Validate a `YYYY-MM-DD` date and split it.
fn parse_date(date: &str) -> Result<(i32, i32, i32), String> {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
    {
        return Err(format!("expected a date like 2026-01-31, got {date:?}"));
    }
    let y: i32 = date[..4].parse().map_err(|_| format!("bad year in {date:?}"))?;
    let mo: i32 = date[5..7].parse().map_err(|_| format!("bad month in {date:?}"))?;
    let d: i32 = date[8..10].parse().map_err(|_| format!("bad day in {date:?}"))?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return Err(format!("date out of range: {date}"));
    }
    Ok((y, mo, d))
}

/// Local calendar date (`YYYY-MM-DD`) of an instant, system timezone.
fn local_date(ms: u64) -> String {
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday
    )
}

/// Days since Monday (0..6) of an instant, local.
fn weekday_mon0(ms: u64) -> u64 {
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    // tm_wday: 0 = Sunday. Monday should be 0.
    ((tm.tm_wday + 6) % 7) as u64
}

/// The instant local midnight began on `date` (`YYYY-MM-DD`). `mktime`
/// resolves a DST-gap midnight to the following real instant.
fn local_midnight_ms(date: &str) -> Result<u64, String> {
    let (y, mo, d) = parse_date(date)?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo - 1;
    tm.tm_mday = d;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 {
        return Err(format!("{date} is not a real date"));
    }
    Ok((t as u64) * 1000)
}

/// `date` shifted by `days` (negative goes back): the instant of that
/// local midnight and the normalized date string. Calendar arithmetic
/// through `mktime` keeps month/year edges exact.
fn date_shift(date: &str, days: i64) -> Result<(u64, String), String> {
    let (y, mo, d) = parse_date(date)?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo - 1;
    tm.tm_mday = (d as i64 + days) as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 {
        return Err(format!("{date} plus {days} days is not a real date"));
    }
    let ms = (t as u64) * 1000;
    Ok((ms, local_date(ms)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: u64 = 86_400_000;

    fn counts(input: u64, cached: u64, output: u64) -> Counts {
        Counts {
            input,
            cached,
            output,
            requests: 1,
        }
    }

    fn rec(l: &UsageLedger, at_ms: u64, user: &str, key: &str, model: &str, backend: &str, c: Counts) {
        l.record(at_ms, user, key, model, backend, c);
    }

    fn all() -> (Filters, Period) {
        (Filters::default(), Period::of(&PeriodKind::All, crate::stats::now_ms()).unwrap())
    }

    fn set(v: &[&str]) -> HashSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hours_fold_into_days_past_the_hour_window() {
        let l = UsageLedger::default();
        let now = 900_000_000_000; // a fixed clock: folds become exact arithmetic
        rec(&l, now, "alice", "none", "m1", "b1", counts(100, 40, 30));
        assert_eq!(l.store.lock_or_recover().hours.len(), 1);
        assert!(l.store.lock_or_recover().days.is_empty());
        // One hour inside the window: still nothing to fold.
        rec(&l, now + 47 * HOUR_MS, "alice", "none", "m1", "b1", counts(50, 0, 10));
        assert_eq!(l.store.lock_or_recover().hours.len(), 2);
        // An hour beyond 48 h: the first bucket must have moved to its day.
        rec(&l, now + 49 * HOUR_MS, "bob", "none", "m1", "b1", counts(7, 0, 1));
        let s = l.store.lock_or_recover();
        assert!(!s.hours.contains_key(&(now / HOUR_MS)));
        let day = local_date(now);
        assert!(s.days.contains_key(&day), "the folded hour must live in its local day {day}");
        let folded = s.days[&day].values().map(|c| c.input).sum::<u64>();
        assert_eq!(folded, 100);
        drop(s);
        // All totals are unaffected by where the rows live.
        let (f, p) = all();
        assert_eq!(l.totals(Group::User, Split::None, &f, &p).counts.input, 157);
    }

    #[test]
    fn surplus_identities_fold_into_other() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        for i in 0..=CAP_USERS {
            rec(&l, now, &format!("user-{i}"), "none", "m", "b", counts(10, 0, 0));
        }
        let (f, p) = all();
        let t = l.totals(Group::User, Split::None, &f, &p);
        assert_eq!(t.rows.len(), CAP_USERS, "499 accepted users + `other`");
        let other = t.rows.iter().find(|r| r.label == OTHER).expect("other row");
        assert_eq!(other.counts.input, 20, "the two users past the cap counted into other");
        assert_eq!(t.counts.input, (CAP_USERS as u64 + 1) * 10, "no token is lost");
    }

    #[test]
    fn refused_and_unreported_requests_add_nothing() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        rec(&l, now, "alice", "none", "m", "b", Counts::default());
        let (f, p) = all();
        let t = l.totals(Group::User, Split::None, &f, &p);
        assert!(t.rows.is_empty());
        assert_eq!(t.counts, Counts::default());
    }

    #[test]
    fn week_and_month_use_local_boundaries() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        rec(&l, now, "alice", "none", "m", "b", counts(100, 0, 10));
        // 8 days ago: before Monday no matter which day today is.
        let last_week = now - 8 * DAY_MS;
        rec(&l, last_week, "bob", "none", "m", "b", counts(500, 0, 50));
        // 40 days ago: before the 1st no matter the calendar.
        let last_month = now - 40 * DAY_MS;
        rec(&l, last_month, "bob", "none", "m", "b", counts(900, 0, 90));

        let (f, _) = all();
        let week = Period::of(&PeriodKind::Week, now).unwrap();
        let wt = l.totals(Group::User, Split::None, &f, &week);
        assert_eq!(wt.counts.input, 100, "this week counts only this week");
        assert!(wt.rows.iter().any(|r| r.label == "alice"));
        assert!(wt.rows.iter().all(|r| r.label != "bob"));

        let month = Period::of(&PeriodKind::Month, now).unwrap();
        let mt = l.totals(Group::User, Split::None, &f, &month);
        // The month window drops the 40-days-ago row; the 8-days-ago one
        // may or may not be inside this calendar month, so only its known
        // parts are asserted.
        assert!(
            mt.rows.iter().all(|r| r.counts.input < 900),
            "the 40-days-ago row never counts this month"
        );
        assert!(mt.counts.input >= 100);

        // Custom range of today: one day, hour rows only.
        let today = local_date(now);
        let day = Period::of(&PeriodKind::Custom(today.clone(), today.clone()), now).unwrap();
        let dt = l.totals(Group::User, Split::None, &f, &day);
        assert_eq!(dt.counts.input, 100);
        // Grouped by day, today is the only row and its label is the date.
        let dd = l.totals(Group::Day, Split::None, &f, &day);
        assert_eq!(dd.rows.len(), 1);
        assert_eq!(dd.rows[0].label, today);
    }

    #[test]
    fn groups_filters_and_custom_range_sum_rows() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        let old = now - 60 * DAY_MS; // long since folded into day buckets
        rec(&l, old, "alice", "laptop", "qwen", "b:1", counts(100, 60, 20));
        rec(&l, old, "bob", "none", "qwen", "b:2", counts(50, 10, 5));
        rec(&l, now, "alice", "laptop", "llama", "b:1", counts(30, 0, 10));
        rec(&l, now, "alice", "phone", "qwen", "b:2", counts(20, 20, 5));

        let (f, p) = all();
        let by_user = l.totals(Group::User, Split::None, &f, &p);
        assert_eq!(by_user.rows.len(), 2);
        assert_eq!(by_user.rows[0].label, "alice");
        assert_eq!(by_user.rows[0].counts.input, 150);
        assert_eq!(by_user.counts.input, 200);
        let rows_sum: u64 = by_user.rows.iter().map(|r| r.counts.input).sum();
        assert_eq!(rows_sum, by_user.counts.input, "rows sum to the summary");

        let by_uk = l.totals(Group::UserKey, Split::None, &f, &p);
        assert!(by_uk.rows.iter().any(|r| r.label == "alice:laptop"));
        assert!(by_uk.rows.iter().any(|r| r.label == "alice:phone"));
        assert!(by_uk.rows.iter().any(|r| r.label == "bob"), "no key shows the bare name");

        let by_model = l.totals(Group::Model, Split::None, &f, &p);
        assert_eq!(by_model.rows[0].label, "qwen");

        // Filters combine: user + backend, and options keep what they offer.
        let flt = Filters {
            user: Some(set(&["alice"])),
            model: None,
            backend: Some(set(&["b:1"])),
        };
        let t = l.totals(Group::User, Split::None, &flt, &p);
        assert_eq!(t.counts.input, 130);
        assert!(t.users.contains(&"alice".to_string()));

        // A `name\tkey-label` user entry narrows to that one key, while a
        // multi-value list sums both clients.
        let keyed = Filters {
            user: Some(set(&["alice\tlaptop"])),
            model: None,
            backend: None,
        };
        assert_eq!(l.totals(Group::User, Split::None, &keyed, &p).counts.input, 130);
        let listed = Filters {
            user: Some(set(&["alice", "bob"])),
            model: Some(set(&["qwen"])),
            backend: None,
        };
        assert_eq!(l.totals(Group::User, Split::None, &listed, &p).counts.input, 170);

        // Custom range covering only the folded day.
        let old_date = local_date(old);
        let p = Period::of(&PeriodKind::Custom(old_date.clone(), old_date), now).unwrap();
        let t = l.totals(Group::User, Split::None, &f, &p);
        assert_eq!(t.counts.input, 150, "only the old day counts");
        let alice = t.rows.iter().find(|r| r.label == "alice").expect("alice row");
        assert_eq!(alice.counts.input, 100, "only that day's tokens");
        let bob = t.rows.iter().find(|r| r.label == "bob").expect("bob row");
        assert_eq!(bob.counts.input, 50);
        // A backward range is refused at resolution.
        assert!(Period::of(&PeriodKind::Custom("2030-01-02".into(), "2030-01-01".into()), now).is_err());
        // An out-of-the-box garbage date is refused too.
        assert!(Period::of(&PeriodKind::Custom("yesterday".into(), "2030-01-01".into()), now).is_err());
    }

    #[test]
    fn custom_millisecond_ends_sum_hour_and_day_windows_once() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        let old = now - 60 * DAY_MS; // folded into its day bucket
        rec(&l, old, "alice", "none", "m", "b", counts(100, 0, 0));
        rec(&l, now, "alice", "none", "m", "b", counts(30, 0, 0));

        // A millisecond span from the old day to now counts the folded day
        // and today's hours, each exactly once.
        let p = Period::of(&PeriodKind::Custom((old - HOUR_MS).to_string(), (now + 1000).to_string()), now)
            .unwrap();
        assert_eq!(p.hour_from_ms, old - HOUR_MS);
        assert_eq!(p.hour_to_ms, now + 1000);
        assert_eq!(p.day_from.as_deref(), Some(local_date(old - HOUR_MS).as_str()));
        assert_eq!(p.day_to.as_deref(), Some(local_date(now).as_str()));
        let (f, _) = all();
        let t = l.totals(Group::Day, Split::None, &f, &p);
        assert_eq!(t.counts.input, 130, "folded day plus today, no double count");
        assert_eq!(t.rows.len(), 2, "the old day and today");

        // A millisecond span inside one old day counts only that day.
        let p = Period::of(&PeriodKind::Custom((old - HOUR_MS).to_string(), (old + HOUR_MS).to_string()), now)
            .unwrap();
        assert_eq!(l.totals(Group::User, Split::None, &f, &p).counts.input, 100);

        // A backwards or equal millisecond range is refused, and a mixed
        // end (digits on one side, a date on the other) is refused too.
        assert!(Period::of(&PeriodKind::Custom("500".into(), "500".into()), now).is_err());
        assert!(Period::of(&PeriodKind::Custom("600".into(), "500".into()), now).is_err());
        assert!(Period::of(&PeriodKind::Custom("600".into(), "2030-01-01".into()), now).is_err());
    }

    #[test]
    fn ledger_survives_reload() {
        let dir = std::env::temp_dir().join(format!(
            "omq-usage-{}-{}",
            std::process::id(),
            crate::clients::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("llmherd-usage.json").to_string_lossy().into_owned();
        let now = crate::stats::now_ms();

        let l = UsageLedger::default();
        l.attach(path.clone()).unwrap();
        rec(&l, now, "alice", "none", "m", "b", counts(100, 40, 30));
        assert!(l.dirty.load(Ordering::Relaxed), "a record marks the ledger dirty");
        l.flush_if_dirty();
        assert!(!l.dirty.load(Ordering::Relaxed), "flush lands the file");
        l.flush_if_dirty();
        assert!(Path::new(&path).exists());

        let re = UsageLedger::default();
        re.attach(path.clone()).unwrap();
        let (f, p) = all();
        let t = re.totals(Group::User, Split::None, &f, &p);
        assert_eq!(t.counts, Counts { input: 100, cached: 40, output: 30, requests: 1 });
        assert_eq!(re.total_tokens(), 130);

        // A corrupt file self-heals: it is kept aside as `.bad`, the ledger
        // starts fresh on the same path and keeps persisting from here on.
        std::fs::write(&path, b"not json at all").unwrap();
        let healed = UsageLedger::default();
        assert!(healed.attach(path.clone()).is_err(), "the operator must hear about it");
        assert!(Path::new(&format!("{path}.bad")).exists(), "the unreadable file is kept aside");
        rec(&healed, now, "carol", "none", "m", "b", counts(7, 0, 1));
        healed.flush_if_dirty();
        let after = UsageLedger::default();
        after.attach(path.clone()).unwrap();
        let t = after.totals(Group::User, Split::None, &f, &p);
        assert_eq!(t.counts.input, 7, "the healed ledger persists from here on");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_reports_the_cached_share() {
        // llama.cpp-style timings: the backend skipped part of the prompt.
        let llama = crate::stats::Timing {
            prompt_tokens: 100,
            completion_tokens: 30,
            prefill: Some((2.0, 40)),
            ..Default::default()
        };
        assert_eq!(
            counts_from(&llama),
            Counts { input: 100, cached: 60, output: 30, requests: 1 }
        );
        // Ollama native: prompt_eval == prompt, so no cache split is known.
        let ollama = crate::stats::Timing {
            prompt_tokens: 100,
            completion_tokens: 30,
            prefill: Some((2.0, 100)),
            ..Default::default()
        };
        assert_eq!(counts_from(&ollama).cached, 0, "unknown cache shows as zero");
        // No prefill telemetry at all.
        let bare = crate::stats::Timing {
            prompt_tokens: 100,
            completion_tokens: 30,
            ..Default::default()
        };
        assert_eq!(counts_from(&bare).cached, 0);
    }

    #[test]
    fn split_rows_group_each_entity_per_day() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        let old = now - 60 * DAY_MS; // long since folded into its day bucket
        rec(&l, old, "alice", "laptop", "qwen", "b:1", counts(100, 60, 20));
        rec(&l, old, "bob", "none", "qwen", "b:2", counts(50, 10, 5));
        rec(&l, now, "alice", "laptop", "qwen", "b:1", counts(30, 0, 10));

        let (f, p) = all();
        let t = l.totals(Group::User, Split::Day, &f, &p);
        let old_day = local_date(old);
        let today = local_date(now);
        assert_eq!(t.rows_total, 3, "two clients on the old day plus one today");
        assert_eq!(t.rows.len(), 3);
        // A split reads as a timeline: the older day first, biggest first in it.
        assert_eq!((t.rows[0].label.as_str(), t.rows[0].sub.as_str()), ("alice", old_day.as_str()));
        assert_eq!(t.rows[0].counts.input, 100, "one row per client per day");
        assert_eq!((t.rows[1].label.as_str(), t.rows[1].sub.as_str()), ("bob", old_day.as_str()));
        assert_eq!((t.rows[2].label.as_str(), t.rows[2].sub.as_str()), ("alice", today.as_str()));
        assert_eq!(t.counts.input, 180, "the summary counts every token once");
        let rows_sum: u64 = t.rows.iter().map(|r| r.counts.input).sum();
        assert_eq!(rows_sum, t.counts.input, "the rows sum to the summary");

        // The per-day list is the same answer seen by day.
        assert_eq!(t.days.len(), 2);
        assert_eq!(t.days[0].label, old_day);
        assert_eq!(t.days[0].counts.input, 150);
        assert_eq!(t.days[1].counts.input, 30);
        let days_sum: u64 = t.days.iter().map(|d| d.counts.input).sum();
        assert_eq!(days_sum, t.counts.input, "the days sum to the summary too");

        // A split composes with another grouping and with a filter.
        let uk = l.totals(Group::UserKey, Split::Day, &f, &p);
        assert!(uk
            .rows
            .iter()
            .any(|r| r.label == "alice:laptop" && r.sub == today));
        let flt = Filters {
            user: Some(set(&["alice"])),
            model: None,
            backend: None,
        };
        let at = l.totals(Group::Model, Split::Day, &flt, &p);
        assert_eq!(at.counts.input, 130);
        assert!(at.rows.iter().all(|r| r.label == "qwen"));

        // Splitting the day grouping by day is the plain day answer: the page
        // hides the control, and a hand-made query gets no second dimension.
        let d = l.totals(Group::Day, Split::Day, &f, &p);
        assert_eq!(d.rows.len(), 2, "one row per day, not one per day per day");
        assert!(d.rows.iter().all(|r| r.sub.is_empty()));

        // An unsplit row carries no second dimension at all.
        let plain = l.totals(Group::User, Split::None, &f, &p);
        assert!(plain.rows.iter().all(|r| r.sub.is_empty()));
        assert!(plain.days.is_empty(), "the day list belongs to a split only");
    }

    #[test]
    fn split_keeps_the_largest_rows_and_complete_days() {
        let l = UsageLedger::default();
        let now = crate::stats::now_ms();
        // 120 clients over five days: 600 entity-day rows, past the cap.
        for d in 0..5 {
            for i in 0..120 {
                rec(
                    &l,
                    now - (60 + d) * DAY_MS,
                    &format!("user-{i}"),
                    "none",
                    "m",
                    "b",
                    counts(100 + i, 0, 10),
                );
            }
        }
        let (f, p) = all();
        let t = l.totals(Group::User, Split::Day, &f, &p);
        assert_eq!(t.rows_total, 600, "the query matched every pair");
        assert_eq!(t.rows.len(), MAX_SPLIT_ROWS, "the list is bounded");
        let kept: u64 = t.rows.iter().map(|r| r.counts.input).sum();
        assert!(kept < t.counts.input, "the list alone does not hold the period");
        assert!((4..=5).contains(&t.days.len()), "the day list is never truncated");
        let days_sum: u64 = t.days.iter().map(|r| r.counts.input).sum();
        assert_eq!(days_sum, t.counts.input, "the days still sum to the summary");
        // Falsifiable, not a tautology: every client spends `100 + i` in and 10
        // out a day, so the 500 largest of the 600 pairs are exactly the 100
        // biggest clients — `user-20` is the smallest one that may appear, and
        // nobody below it may. A swapped sort-and-truncate, or an ascending
        // sort, lets `user-0` in and fails here.
        assert!(
            t.rows.iter().all(|r| r.counts.input >= 120),
            "the rows kept are the ones that spent"
        );
        assert!(
            t.rows.iter().all(|r| r.label != "user-19"),
            "the smallest pairs are the ones left out"
        );
    }
}
