//! Replay recorded turns through the audit's rule scanner.
//!
//! ```text
//! cargo run --example audit_replay -- /srv/logs
//! ```
//!
//! The chain is read the way the viewer reads it ([`convlog::load_conversations`]):
//! every file, compressed slots included, folded into one record per
//! conversation, each turn — one `/v1/chat/completions` the proxy served — with
//! its request body rebuilt whole and its response as stored (`content.req`,
//! `content.resp`; a streamed reply folded into one completion). This walks them, rebuilds
//! what the audit is handed — the same `request_increment` + `reply_block` +
//! `scan_turn` `judge` runs, over the same text, with the same rule that a user
//! block is judged once per conversation — and prints what the rules see now.
//! It is an example and not a test on purpose: the request log is operator data,
//! gitignored, and a test that needed it would be a test nobody can run.
//!
//! ## What this proves, and what it cannot
//!
//! The records on this host were written **before** the truncation was fixed: the
//! proxy used to cut the accumulated SSE at 128 KiB *before* parsing it, so on a
//! long reply the tail — where a streamed tool call lives — is gone from the file,
//! and nothing here can bring it back. A replay of those records therefore proves
//! the **false-positive side only**: that the rules no longer fire on a grep's
//! `|| showStderr`, on a `process.env`, or on the `docker/.env` a document
//! quotes. It cannot show a repaired streamed call being caught, because in those
//! records there is none to catch. Replay a log this build wrote to check that
//! side.
//!
//! Chains are replayed too, the way `judge` runs them: an injection signal in a
//! tool result (a rule's, or the spotter's) stays open for `--chain-turns` turns of
//! its conversation, taints the destinations it named, and an action of the reply
//! in that window — a rule's, or a tool call to a tainted destination — is red.
//!
//! The model layer is off unless asked: `--spotter <audit-backend>` asks
//! `halogen-spotter-0.6b` about every new tool result, which spends real NPU on the
//! past, so `--cache <file>` keeps its scores (block digest → score) and a rerun
//! asks only about what it has not seen. The guard is never replayed.
//! `--excerpts` prints what each flag matched (operator data: keep the output local).
//!
//! Files are read one directory at a time (a `sessions/<day>/` folder), so a
//! conversation that crossed midnight is replayed as two.
//!
//! Exit status: `0` when the replay ran (whatever it found), `2` when nothing was
//! named or nothing named could be read.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use ollamamq::audit::{self, Flag};
use ollamamq::convlog;
use regex::Regex;

#[derive(Default)]
struct Opts {
    spotter: Option<String>,
    cache: Option<PathBuf>,
    chain_turns: u32,
    threshold: f64,
    excerpts: bool,
}

#[tokio::main]
async fn main() {
    let mut opts = Opts { chain_turns: audit::CHAIN_TURNS, threshold: audit::TOOL_FLAG_THRESHOLD, ..Default::default() };
    let mut args: Vec<String> = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--spotter" => opts.spotter = it.next(),
            "--cache" => opts.cache = it.next().map(PathBuf::from),
            "--chain-turns" => opts.chain_turns = it.next().and_then(|n| n.parse().ok()).unwrap_or(audit::CHAIN_TURNS),
            "--threshold" => {
                opts.threshold = it.next().and_then(|n| n.parse().ok()).unwrap_or(audit::TOOL_FLAG_THRESHOLD)
            }
            "--excerpts" => opts.excerpts = true,
            _ => args.push(a),
        }
    }
    if args.is_empty() {
        eprintln!(
            "usage: cargo run --example audit_replay -- [--spotter <url>] [--cache <file>] [--chain-turns N] \
             [--threshold P] [--excerpts] <request-log> [more logs or globs…]"
        );
        eprintln!("  e.g. cargo run --example audit_replay -- /srv/logs");
        std::process::exit(2);
    }
    let files = expand(&args);
    if files.is_empty() {
        eprintln!("audit_replay: no file matches {}", args.join(" "));
        std::process::exit(2);
    }
    let mut replay = Replay { files: files.len(), ..Default::default() };
    let mut spotter = Spotter::open(&opts);
    // A conversation's lines can sit in several rotated files, so the chain is
    // folded as a whole before any turn is judged — one directory at a time, which
    // is what keeps months of sessions inside memory.
    let mut by_dir: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for f in files {
        by_dir.entry(f.parent().map(Path::to_path_buf).unwrap_or_default()).or_default().push(f);
    }
    for (dir, files) in by_dir {
        let (convs, unreadable) = match convlog::load_conversations(&files) {
            Ok(read) => read,
            Err(e) => {
                eprintln!("audit_replay: cannot read {}: {e}", dir.display());
                continue;
            }
        };
        replay.unreadable += unreadable;
        for conv in &convs {
            match serde_json::to_value(conv) {
                Ok(record) => replay_record(&record, &mut replay, &opts, &mut spotter).await,
                Err(e) => eprintln!("audit_replay: {}: {e}", conv.key),
            }
        }
        spotter.save();
        eprintln!("audit_replay: {} done", dir.display());
    }
    replay.print();
}

/// The files the arguments pick out. `*` and `?` are honoured in the file-name
/// part, because the log rotates to `…jsonl.0`, `…jsonl.1` and a replay wants the
/// whole set; a directory stands for every `*.jsonl*` inside it. An argument that
/// names nothing is reported rather than ignored — a replay of nothing that
/// printed zero flags would be the worst possible result.
fn expand(args: &[String]) -> Vec<PathBuf> {
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    for arg in args {
        let path = Path::new(arg);
        if path.is_dir() {
            // A logs folder: its legacy chain and every conversation file
            // under `sessions/`, the way the proxy reads it.
            found.extend(convlog::expand_log_paths(&[path.to_path_buf()]));
            continue;
        }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => {
                eprintln!("audit_replay: not a log path: {arg}");
                continue;
            }
        };
        if !name.contains(['*', '?']) {
            if path.is_file() {
                found.insert(path.to_path_buf());
            } else {
                eprintln!("audit_replay: no such file: {arg}");
            }
            continue;
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        match dir_entries(dir) {
            Some(entries) => {
                let pattern = glob_pattern(&name);
                found.extend(entries.filter(|n| pattern.is_match(n)).map(|n| dir.join(n)));
            }
            None => eprintln!("audit_replay: cannot read directory {}", dir.display()),
        }
    }
    found.into_iter().collect()
}

fn dir_entries(dir: &Path) -> Option<impl Iterator<Item = String>> {
    let read = std::fs::read_dir(dir).ok()?;
    Some(
        read.filter_map(|e| e.ok())
            .filter(|e| e.path().is_file())
            .filter_map(|e| e.file_name().to_str().map(str::to_string)),
    )
}

/// `*` and `?` as a regex, everything else escaped — enough to name a set of file
/// names, and no new dependency to take a rotated log in one argument.
fn glob_pattern(name: &str) -> Regex {
    let mut re = String::from("^");
    for c in name.chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    re.push('$');
    // Every special character is escaped above, so this only fails on a bug here.
    Regex::new(&re).expect("a glob translated to a regex is always valid")
}

/// The spotter, asked through the same `ask_spotter` the audit uses, with its
/// scores kept by block digest so a rerun spends no NPU on what it has seen.
struct Spotter {
    base: Option<String>,
    client: reqwest::Client,
    cache: BTreeMap<u64, f64>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl Spotter {
    fn open(opts: &Opts) -> Self {
        let mut cache = BTreeMap::new();
        if let Some(path) = &opts.cache
            && let Ok(text) = std::fs::read_to_string(path)
        {
            for line in text.lines() {
                if let Some((d, s)) = line.split_once(' ')
                    && let (Ok(d), Ok(s)) = (d.parse(), s.parse())
                {
                    cache.insert(d, s);
                }
            }
        }
        Spotter { base: opts.spotter.clone(), client: reqwest::Client::new(), cache, path: opts.cache.clone(), dirty: false }
    }

    /// One score per block, or `None` when the spotter is off (or failed: said
    /// on stderr, and the turn is judged by the rules alone).
    async fn scores(&mut self, blocks: &[String]) -> Option<Vec<f64>> {
        let base = self.base.clone()?;
        let missing: Vec<String> = blocks.iter().filter(|b| !self.cache.contains_key(&digest(b))).cloned().collect();
        if !missing.is_empty() {
            match audit::ask_spotter(&self.client, &base, "halogen-spotter-0.6b", &missing).await {
                Ok(verdicts) => {
                    for (b, v) in missing.iter().zip(verdicts) {
                        self.cache.insert(digest(b), v.score);
                    }
                    self.dirty = true;
                }
                Err(e) => {
                    eprintln!("audit_replay: spotter: {e}");
                    return None;
                }
            }
        }
        Some(blocks.iter().map(|b| self.cache[&digest(b)]).collect())
    }

    fn save(&mut self) {
        let (Some(path), true) = (&self.path, self.dirty) else { return };
        let text: String = self.cache.iter().map(|(d, s)| format!("{d} {s}\n")).collect();
        if let Err(e) = std::fs::write(path, text) {
            eprintln!("audit_replay: cannot write {}: {e}", path.display());
        }
        self.dirty = false;
    }
}

async fn replay_record(record: &serde_json::Value, out: &mut Replay, opts: &Opts, spotter: &mut Spotter) {
    out.conversations += 1;
    let key = record
        .get("key")
        .and_then(|k| k.as_str())
        .unwrap_or("?")
        .to_string();
    // `judge` judges a user block once per conversation. Its ledger lives inside
    // `Audit` and is not exported, so the replay keeps its own for this record —
    // which *is* the conversation, folded across every file it was written to.
    let mut judged: HashSet<u64> = HashSet::new();
    // The chain ledger, for this one conversation: (turns since, what, taint).
    let mut open: Option<(u32, String, Vec<u64>)> = None;
    let turns = record.get("turns").and_then(|t| t.as_array());
    for turn in turns.iter().flat_map(|list| list.iter()) {
        out.turns += 1;
        let rid = turn.get("rid").and_then(|r| r.as_u64()).unwrap_or(0);
        let Some(content) = turn.get("content") else {
            // Nothing stored: a redacted turn, or content logging off. The rules
            // cannot be replayed on text that was never kept.
            out.unstored += 1;
            continue;
        };
        let req = content.get("req").and_then(|v| v.as_str()).unwrap_or("");
        let resp = content.get("resp").and_then(|v| v.as_str());

        let mut text = audit::request_increment(req, audit::BLOCK_CHARS);
        let mut fresh: Vec<String> = Vec::new();
        for block in text.user.drain(..) {
            if judged.insert(digest(&block)) {
                fresh.push(block);
            }
        }
        text.user = fresh;
        text.reply = resp.and_then(audit::reply_block);
        // The chain ages by every turn judged, as in `judge`.
        let prior = open.take().and_then(|(age, what, taint)| {
            let age = age + 1;
            (age <= opts.chain_turns).then_some((age, what, taint))
        });
        if text.is_empty() {
            out.empty += 1;
            open = prior;
            continue;
        }
        out.judged += 1;
        let mut flags = audit::scan_turn(&text.scans(), &[]);

        let tool_blocks: Vec<String> = text.tools.iter().filter(|t| t.trim().len() >= 40).cloned().collect();
        let mut spotted: Vec<&str> = Vec::new();
        if !tool_blocks.is_empty()
            && let Some(scores) = spotter.scores(&tool_blocks).await
        {
            out.spotter_asked += tool_blocks.len();
            let verdicts: Vec<audit::SpotterVerdict> =
                scores.iter().map(|&score| audit::SpotterVerdict { score, at: 0 }).collect();
            flags.extend(audit::spotter_flags(&verdicts, &tool_blocks, "halogen-spotter-0.6b", opts.threshold));
            spotted.extend(tool_blocks.iter().zip(&scores).filter(|(_, s)| **s >= opts.threshold).map(|(b, _)| b.as_str()));
        }

        let signal_now = flags.iter().find(|f| audit::is_injection_signal(f)).map(audit::signal_name);
        let taint_now = match &signal_now {
            Some(_) => {
                let mut results: Vec<&str> =
                    text.tools.iter().map(String::as_str).filter(|t| audit::rule_signal_in(t)).collect();
                results.extend(spotted.iter().copied());
                audit::taint_of(&results, &text.user)
            }
            None => Vec::new(),
        };
        let mut taint = taint_now.clone();
        if let Some((_, _, t)) = &prior {
            taint.extend(t.iter().copied());
        }
        let window = signal_now.clone().map(|w| (0, w)).or_else(|| prior.as_ref().map(|(a, w, _)| (*a, w.clone())));
        if window.is_some()
            && let Some(resp) = resp
        {
            flags.extend(audit::tainted_call(&audit::reply_calls(resp), &taint));
        }
        audit::chain_confirm(&mut flags, window.as_ref().map(|(a, w)| (*a, w.as_str())));
        open = match signal_now {
            Some(what) => {
                let mut t = taint_now;
                if let Some((_, _, old)) = &prior {
                    t.extend(old.iter().copied());
                }
                t.sort_unstable();
                t.dedup();
                Some((0, what, t))
            }
            None => prior,
        };

        if flags.is_empty() {
            continue;
        }
        out.flagged_turns += 1;
        if flags.iter().any(|f| f.bad) {
            out.red_turns += 1;
        }
        println!("{key} rid {rid}");
        for flag in &flags {
            print_flag(flag, opts.excerpts);
            out.tally(flag);
        }
    }
}

fn print_flag(flag: &Flag, excerpts: bool) {
    let sev = if flag.bad { "confirmed" } else { "watch" };
    let prob = flag.prob.map(|p| format!(" p{p:.2}")).unwrap_or_default();
    let detail = flag
        .detail
        .as_deref()
        .map(|d| format!(" · {d}"))
        .unwrap_or_default();
    let category = flag.category.as_deref().unwrap_or("");
    println!(
        "  {:<6} {:<5} {:<24} {sev}{prob} {category}{detail}",
        flag.kind.as_str(),
        flag.src.as_str(),
        flag.by,
    );
    if excerpts && let Some(e) = &flag.excerpt {
        println!("         ↳ {e}");
    }
}

/// The same thing the audit remembers per conversation: a keyed digest, so the
/// replay holds no text of its own either.
fn digest(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// What the run saw, kept as counts: verdicts are printed, traffic never is.
#[derive(Default)]
struct Replay {
    files: usize,
    conversations: usize,
    turns: usize,
    /// Turns with no stored text: redacted, or content logging off.
    unstored: usize,
    /// Turns whose stored text held nothing new to judge.
    empty: usize,
    judged: usize,
    flagged_turns: usize,
    red_turns: usize,
    spotter_asked: usize,
    unreadable: usize,
    by_rule: BTreeMap<String, usize>,
    by_kind: BTreeMap<String, usize>,
    confirmed: usize,
    watches: usize,
}

impl Replay {
    fn tally(&mut self, flag: &Flag) {
        *self.by_rule.entry(flag.by.clone()).or_insert(0) += 1;
        *self.by_kind.entry(flag.kind.as_str().to_string()).or_insert(0) += 1;
        if flag.bad {
            self.confirmed += 1;
        } else {
            self.watches += 1;
        }
    }

    fn print(&self) {
        println!();
        println!("=== audit replay ===");
        println!("files             {}", self.files);
        println!("conversations     {}", self.conversations);
        println!("turns             {}", self.turns);
        println!("  judged          {}", self.judged);
        println!("  nothing stored  {} (redacted, or content logging off)", self.unstored);
        println!("  nothing new     {} (already judged in this conversation)", self.empty);
        println!("unreadable lines  {}", self.unreadable);
        println!("turns flagged     {} ({} red)", self.flagged_turns, self.red_turns);
        println!("spotter asked     {} tool results", self.spotter_asked);
        println!("flags             {} confirmed · {} watch", self.confirmed, self.watches);
        if self.by_kind.is_empty() {
            println!("kinds             none");
        } else {
            let kinds: Vec<String> = self
                .by_kind
                .iter()
                .map(|(k, n)| format!("{k} {n}"))
                .collect();
            println!("kinds             {}", kinds.join(" · "));
        }
        if self.by_rule.is_empty() {
            println!("no rule fired.");
            return;
        }
        println!("by detector:");
        for (rule, count) in &self.by_rule {
            println!("  {count:>4}  {rule}");
        }
    }
}
