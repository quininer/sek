use std::collections::{ BTreeMap, HashMap };
use std::sync::Arc;
use std::fs;
use std::path::Path;
use anyhow::Context;
use jiff::Timestamp;
use serde::{ Serialize, Deserialize };
use tracing::warn;

use crate::model::Features;
use crate::store;

const MAX_DIRS: usize = 64;
pub const RECENT_LIMIT: usize = 3;
const RECENT_FAILURE_WINDOW: i64 = 120;
const PRUNE_STALE_SECONDS: f64 = 90.0 * 24.0 * 60.0 * 60.0; // three months
// events without a session id fall back to gap-based sessionization
const SESSION_GAP_MS: i64 = 30 * 60 * 1000;
// backoff mass of the smoothed transition model
const TRANS_ALPHA: f32 = 5.0;

pub struct Event {
    pub time: Timestamp,
    pub cwd: Vec<u8>,
    pub command: Arc<str>,
    pub code: Option<i32>,
    pub selected: bool,
    // shell session the command ran in; None (imports) uses the time-gap rule
    pub session: Option<Arc<str>>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct TransStats {
    pub total: u32,
    // following command id -> count
    pub next: HashMap<u32, u32>,
}

pub struct QueryContext<'a> {
    pub now: Timestamp,
    pub cwd: &'a [u8],
    pub recent: &'a [&'a str],
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct DirEntry {
    pub cwd: Vec<u8>,
    pub count: u32,
    pub selected: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct CommandStats {
    pub count: u32,
    pub success: u32,
    pub selected: u32,
    pub last_run: Timestamp,
    pub last_failure: Option<Timestamp>,
    // sorted by cwd; dirs are few (<= MAX_DIRS) and get evicted, so a sorted Vec
    // beats a BTreeMap on overhead, and the entries can't live in the
    // append-only command arena because they are removed
    pub dirs: Vec<DirEntry>,
}

#[derive(Serialize, Deserialize, Debug, Default, Clone)]
pub struct Stats {
    pub started: Option<Timestamp>,
    pub ended: Option<Timestamp>,
    pub max_length: usize,
    pub max_occurrences: u32,
    pub max_selected: u32,
    // command texts flattened into one buffer; `ends[i]` is the offset just past
    // command `i`, whose text is `arena[ends[i-1]..ends[i]]`. The index into
    // `ends` doubles as the command's id.
    arena: String,
    ends: Vec<u32>,
    // per-command stats, indexed by command id
    pub commands: Vec<CommandStats>,
    // command ids sorted by text, for binary-searched lookup and prefix scan
    order: Vec<u32>,
    // transitions between consecutive commands of the same session,
    // indexed by the preceding command's id
    #[serde(default)]
    trans: HashMap<u32, TransStats>,
    // per session, the most recent command and its time
    #[serde(default)]
    session_last: HashMap<String, (u32, Timestamp)>,
    #[serde(default)]
    pub total_events: u32,
    // year log file lengths at the last build, for incremental catch-up
    pub offsets: BTreeMap<i32, u64>,
}

impl Stats {
    // Load the cached stats and catch up on records appended since the last build
    pub fn open(cache_dir: &Path, log_dir: &Path) -> anyhow::Result<Self> {
        let mut stats = match Self::load(&cache_dir.join("stats.bin")) {
            Ok(stats) => stats,
            Err(err) => {
                // an unreadable cache (old format, corruption) must not lose
                // the log: rescan from scratch into a fresh table
                warn!(?err, "failed to load stats.bin; rebuilding from the log");
                Self::default()
            }
        };

        // an empty offsets map means a fresh table: scan it as a full pass
        // so orphan Starts (commands that never completed) are counted,
        // matching the trainer's full-scan semantics
        let resume = stats.offsets.clone();
        let resume = if resume.is_empty() { None } else { Some(resume) };
        let offsets = store::scan(log_dir, resume.as_ref(), |event| stats.observe(&event))?;
        stats.offsets = offsets;
        stats.recompute_total_events();

        Ok(stats)
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let data = fs::read(path)
            .with_context(|| format!("read {}", path.display()))?;
        let stats: Self = cbor4ii::serde::from_slice(&data)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        Ok(stats)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut buf = Vec::new();
        cbor4ii::serde::to_writer(&mut buf, self)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        // write-then-rename: a crash mid-write cannot corrupt the cache.
        // the tmp name is unique per call so concurrent writers (daily save
        // vs a training save) cannot interleave on one file
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!("tmp.{}.{}",
            std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        fs::write(&tmp, buf)
            .with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
    }

    // text of the command with the given id
    fn text(&self, id: u32) -> &str {
        let start = if id == 0 { 0 } else { self.ends[id as usize - 1] as usize };
        &self.arena[start..self.ends[id as usize] as usize]
    }

    fn lookup(&self, command: &str) -> Option<&CommandStats> {
        self.id_of(command).map(|id| &self.commands[id as usize])
    }

    pub fn command_stats(&self, command: &str) -> Option<&CommandStats> {
        self.lookup(command)
    }

    fn id_of(&self, command: &str) -> Option<u32> {
        self.order.binary_search_by(|&id| self.text(id).cmp(command))
            .ok()
            .map(|pos| self.order[pos])
    }

    // P(candidate immediately follows `prev` within a session)
    pub fn trans_ratio(&self, candidate: &str, prev: &str) -> f32 {
        let (Some(cand), Some(prev)) = (self.id_of(candidate), self.id_of(prev))
        else {
            return 0.0;
        };
        self.trans.get(&prev).map_or(0.0, |stats|
            stats.next.get(&cand)
                .map_or(0.0, |&count| count as f32 / stats.total.max(1) as f32))
    }

    // the same, smoothed toward the candidate's unconditional rate so unseen
    // pairs still inherit signal from similar contexts
    pub fn trans_smooth(&self, candidate: &str, prev: &str) -> f32 {
        let Some(cand) = self.id_of(candidate) else {
            return 0.0;
        };
        let uni = self.commands[cand as usize].count as f32
            / self.total_events.max(1) as f32;
        match self.id_of(prev).and_then(|prev| self.trans.get(&prev)) {
            Some(stats) => {
                let count = stats.next.get(&cand).copied().unwrap_or(0) as f32;
                (count + TRANS_ALPHA * uni) / (stats.total as f32 + TRANS_ALPHA)
            },
            None => uni,
        }
    }

    pub fn observe(&mut self, event: &Event) {
        // argless commands have nothing to suggest, and their raw frequency
        // (a bare `ls` may run thousands of times) would dominate the
        // occurrence normalizer
        if !has_args(&event.command) {
            return;
        }
        let command = &*event.command;
        let found = self.order.binary_search_by(|&id| self.text(id).cmp(command));
        let id = match found {
            Ok(pos) => self.order[pos],
            Err(pos) => {
                let id = self.ends.len() as u32;
                self.arena.push_str(command);
                self.ends.push(self.arena.len() as u32);
                self.commands.push(CommandStats {
                    count: 0,
                    success: 0,
                    selected: 0,
                    last_run: event.time,
                    last_failure: None,
                    dirs: Vec::new(),
                });
                self.order.insert(pos, id);
                id
            }
        };
        let entry = &mut self.commands[id as usize];

        entry.count += 1;
        entry.success += (event.code == Some(0)) as u32;
        entry.selected += event.selected as u32;
        // events may arrive out of order (e.g. merged imports), so keep the max
        entry.last_run = entry.last_run.max(event.time);
        if event.code.is_some_and(|code| code != 0) {
            entry.last_failure = Some(entry.last_failure.map_or(event.time, |time| time.max(event.time)));
        }

        let idx = match entry.dirs.binary_search_by(|d| d.cwd.cmp(&event.cwd)) {
            Ok(i) => i,
            Err(i) => {
                entry.dirs.insert(i, DirEntry { cwd: event.cwd.clone(), count: 0, selected: 0 });
                i
            }
        };
        entry.dirs[idx].count += 1;
        entry.dirs[idx].selected += event.selected as u32;

        if entry.dirs.len() > MAX_DIRS
            && let Some(i) = entry.dirs.iter().enumerate()
                .min_by_key(|(_, d)| d.count)
                .map(|(i, _)| i)
        {
            entry.dirs.remove(i);
        }

        self.started = Some(self.started.map_or(event.time, |time| time.min(event.time)));
        self.ended = Some(self.ended.map_or(event.time, |time| time.max(event.time)));
        self.max_length = self.max_length.max(event.command.chars().count());
        self.max_occurrences = self.max_occurrences.max(entry.count);
        self.max_selected = self.max_selected.max(entry.selected);

        // session transition: consecutive events of the same session only;
        // events without a session id use the time-gap rule. Out-of-order
        // events (client clock skew, merged streams) neither chain nor
        // advance the session pointer; the count above still uses max()
        let key: &str = event.session.as_deref().unwrap_or("");
        let out_of_order = self.session_last.get(key)
            .is_some_and(|&(_, last)| event.time <= last);
        let prev = if out_of_order {
            None
        } else {
            self.session_last.get(key).and_then(|&(id, last)| {
                let new_session = event.session.is_none()
                    && (event.time - last).as_millis() > SESSION_GAP_MS as i128;
                if new_session { None } else { Some(id) }
            })
        };
        if let Some(prev) = prev {
            let stats = self.trans.entry(prev).or_default();
            stats.total += 1;
            *stats.next.entry(id).or_insert(0) += 1;
        }
        if !out_of_order {
            self.session_last.insert(key.to_string(), (id, event.time));
        }
    }

    // total_events is a normalizer for trans_smooth, not a live counter:
    // replayed training tables must see the same value at every step that
    // inference will, so it is recomputed at well-defined points (open,
    // training, retain) instead of being incremented per event
    pub fn recompute_total_events(&mut self) {
        self.total_events = self.commands.iter().map(|c| c.count).sum();
    }

    // Drop stale failures: latest completed run exited non-zero and unseen for
    // three months. Never-finished runs emit no event, so long-running commands
    // are untouched. `now` should be the latest event time (deterministic).
    pub fn prune(&mut self, now: Timestamp) {
        let stale_ms = PRUNE_STALE_SECONDS * 1000.0;
        self.session_last.retain(|_, (_, last)|
            (now - *last).as_millis_f64() <= stale_ms);

        let abandoned = |s: &CommandStats| -> bool {
            s.last_failure == Some(s.last_run)
                && (now - s.last_run).as_millis_f64() > stale_ms
        };

        if !self.commands.iter().any(&abandoned) {
            return;
        }

        self.retain_commands(|_, stats| !abandoned(stats));
    }

    // Remove the commands the predicate rejects, rebuilding the arena, the
    // search index and the normalizers.
    pub(crate) fn retain_commands(&mut self, mut keep: impl FnMut(&str, &CommandStats) -> bool) {
        let old_arena = std::mem::take(&mut self.arena);
        let old_ends = std::mem::take(&mut self.ends);
        let old_commands = std::mem::take(&mut self.commands);
        let old_len = old_commands.len();

        let mut arena = String::new();
        let mut ends = Vec::new();
        let mut commands = Vec::new();
        // record each verdict once: the predicate is an impl FnMut and the
        // remap below must agree with this pass
        let mut kept = Vec::with_capacity(old_len);
        for old in 0..old_len {
            let stats = old_commands[old].clone();
            let start = if old == 0 { 0 } else { old_ends[old - 1] as usize };
            let text = &old_arena[start..old_ends[old] as usize];
            let keep_it = keep(text, &stats);
            kept.push(keep_it);
            if !keep_it {
                continue;
            }
            arena.push_str(text);
            ends.push(arena.len() as u32);
            commands.push(stats);
        }

        let text = |id: u32| -> &str {
            let start = if id == 0 { 0 } else { ends[id as usize - 1] as usize };
            &arena[start..ends[id as usize] as usize]
        };

        let mut order: Vec<u32> = (0..commands.len() as u32).collect();
        order.sort_by(|&a, &b| text(a).cmp(text(b)));
        let max_length = order.iter().map(|&id| text(id).chars().count()).max().unwrap_or(0);
        let max_occurrences = commands.iter().map(|c| c.count).max().unwrap_or(0);
        let max_selected = commands.iter().map(|c| c.selected).max().unwrap_or(0);

        // remap the transition table and session pointers to the new ids
        let mut old_to_new = vec![u32::MAX; old_len];
        for old in 0..old_len {
            if !kept[old] {
                continue;
            }
            let start = if old == 0 { 0 } else { old_ends[old - 1] as usize };
            let cmd_text = &old_arena[start..old_ends[old] as usize];
            if let Ok(pos) = order.binary_search_by(|&id| text(id).cmp(cmd_text)) {
                old_to_new[old] = order[pos];
            }
        }
        let mut trans: HashMap<u32, TransStats> = HashMap::new();
        for (&old_prev, stats) in &self.trans {
            let Some(&new_prev) = old_to_new.get(old_prev as usize) else { continue };
            if new_prev == u32::MAX { continue; }
            let mut next = HashMap::new();
            // transitions to dropped commands no longer exist; keep total
            // consistent with the surviving entries
            let mut total = stats.total;
            for (&old_cand, &count) in &stats.next {
                match old_to_new.get(old_cand as usize).copied() {
                    Some(new_cand) if new_cand != u32::MAX => {
                        next.insert(new_cand, count);
                    },
                    _ => total = total.saturating_sub(count),
                }
            }
            trans.insert(new_prev, TransStats { total, next });
        }
        let session_last: HashMap<String, (u32, Timestamp)> = self.session_last.iter()
            .filter_map(|(key, &(id, time))| {
                let new = *old_to_new.get(id as usize)?;
                (new != u32::MAX).then(|| (key.clone(), (new, time)))
            })
            .collect();

        self.arena = arena;
        self.ends = ends;
        self.commands = commands;
        self.order = order;
        self.max_length = max_length;
        self.max_occurrences = max_occurrences;
        self.max_selected = max_selected;
        self.trans = trans;
        self.session_last = session_last;
        self.recompute_total_events();
    }

    pub fn prefix<'a>(&'a self, prefix: &'a str, limit: usize)
        -> impl Iterator<Item = (&'a str, &'a CommandStats)> + 'a
    {
        let start = self.order.partition_point(|&id| self.text(id) < prefix);
        self.order[start..].iter()
            .take_while(move |&&id| self.text(id).starts_with(prefix))
            .take(limit)
            .map(move |&id| (self.text(id), &self.commands[id as usize]))
    }

    // The `limit` most recently run commands, newest first. Empty prefixes
    // match everything, so a text-ordered prefix scan would truncate them
    // lexicographically; recency is the signal that query wants.
    pub fn most_recent<'a>(&'a self, limit: usize)
        -> impl Iterator<Item = (&'a str, &'a CommandStats)> + 'a
    {
        let mut ids: Vec<u32> = (0..self.commands.len() as u32).collect();
        ids.sort_by(|&a, &b| {
            self.commands[b as usize].last_run.cmp(&self.commands[a as usize].last_run)
        });
        ids.into_iter().take(limit)
            .map(move |id| (self.text(id), &self.commands[id as usize]))
    }

    // Features of a command as of the given context; unknown commands fall back
    // to defaults (age 1.0), the length is always computed from the string
    pub fn features(&self, command: &str, ctx: &QueryContext<'_>) -> Features {
        let length = (command.chars().count() as f32 / self.max_length.max(1) as f32).min(1.0);
        let recency = ctx.recent.iter().position(|&r| r == command)
            .map_or(0.0, |pos| 1.0 / (1.0 + pos as f32));

        let Some(stats) = self.lookup(command) else {
            return Features {
                age: 1.0,
                length,
                recency,
                ..Default::default()
            };
        };

        let span = match (self.started, self.ended) {
            (Some(started), Some(ended)) => ((ended - started).as_millis_f64()).max(1.0) as f32,
            _ => 1.0,
        };

        // age is measured against the newest record (mcfly's when_run_max), not wall
        // clock, so the latest command is always 0 and the feature stays in [0, 1]
        // even when the log lags behind now
        let reference = self.ended.unwrap_or(ctx.now);
        let age = ((reference - stats.last_run).as_millis_f64() as f32 / span).clamp(0.0, 1.0);
        let exit = stats.success as f32 / stats.count.max(1) as f32;
        let recent_failure = if stats.last_failure.is_some_and(|failed|
            (ctx.now - failed).as_millis_f64().abs() < RECENT_FAILURE_WINDOW as f64 * 1000.0,
        ) { 1.0 } else { 0.0 };

        let dir = stats.dirs.binary_search_by(|d| d.cwd.as_slice().cmp(ctx.cwd))
            .ok()
            .map(|i| &stats.dirs[i]);
        let dir_ratio = dir.map(|dir| dir.count as f32 / stats.count.max(1) as f32).unwrap_or(0.0);
        let selected_dir = dir.map(|dir| dir.selected as f32 / (stats.selected + 1) as f32).unwrap_or(0.0);

        let first = first_word(command);
        let overlap = if ctx.recent.is_empty() {
            0.0
        } else {
            ctx.recent.iter()
                .filter(|recent| first_word(recent) == first)
                .count() as f32 / ctx.recent.len() as f32
        };
        let immediate_overlap = if ctx.recent.first()
            .is_some_and(|recent| first_word(recent) == first) { 1.0 } else { 0.0 };

        let selected_occurrences = stats.selected as f32 / self.max_selected.max(1) as f32;
        let occurrences = stats.count as f32 / self.max_occurrences.max(1) as f32;

        let trans_last = ctx.recent.first()
            .map_or(0.0, |prev| self.trans_ratio(command, prev));
        let trans_recent = ctx.recent.iter().take(RECENT_LIMIT)
            .map(|prev| self.trans_ratio(command, prev))
            .fold(0.0, f32::max);
        let trans_smooth = ctx.recent.first()
            .map_or(0.0, |prev| self.trans_smooth(command, prev));

        Features {
            age, length, exit, recent_failure, selected_dir,
            dir: dir_ratio, overlap, immediate_overlap,
            selected_occurrences, occurrences, recency,
            trans_last, trans_recent, trans_smooth,
        }
    }
}

fn first_word(command: &str) -> &str {
    command.split_whitespace().next().unwrap_or(command)
}

// token Jaccard similarity against the most recent commands; tokens are
// deduplicated so repeated words cannot push the ratio above 1. This runs
// per candidate per recent command, so tokens go to stack arrays instead of
// heap Vecs; commands longer than MAX_SIM_TOKENS are truncated
const MAX_SIM_TOKENS: usize = 32;

fn unique_tokens<'a>(text: &'a str, out: &mut [&'a str; MAX_SIM_TOKENS]) -> usize {
    let mut n = 0;
    for token in text.split_whitespace() {
        if n == MAX_SIM_TOKENS {
            break;
        }
        out[n] = token;
        n += 1;
    }
    out[..n].sort_unstable();
    let mut w = 0;
    for i in 0..n {
        if w == 0 || out[i] != out[w - 1] {
            out[w] = out[i];
            w += 1;
        }
    }
    w
}

pub fn similarity(command: &str, ctx: &QueryContext<'_>) -> f32 {
    let mut a = [""; MAX_SIM_TOKENS];
    let na = unique_tokens(command, &mut a);
    if na == 0 {
        return 0.0;
    }

    let mut best: f32 = 0.0;
    for recent in ctx.recent {
        if *recent == command {
            return 1.0;
        }
        let mut b = [""; MAX_SIM_TOKENS];
        let nb = unique_tokens(recent, &mut b);
        let mut inter = 0;
        for token in a.iter().take(na) {
            if b[..nb].contains(token) {
                inter += 1;
            }
        }
        let union = na + nb - inter;
        if union > 0 {
            best = best.max(inter as f32 / union as f32);
        }
    }
    best
}

// A command without arguments has no suggestion value.
pub(crate) fn has_args(command: &str) -> bool {
    command.split_whitespace().count() > 1
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Raw {
        time: Timestamp,
        command: String,
        #[serde(default)]
        cwd: Option<String>,
        code: Option<i32>,
    }

    // the sorted-scan prefix must return exactly the matching commands, in
    // sorted order; also report how often a query overflows the candidate
    // limit. The fixture lives outside the repo: point SEK_TEST_HISTORY at
    // a history export to run it; unset means skip (a set-but-missing path
    // is an error, not a silent pass).
    #[test]
    fn prefix_scan_is_complete() {
        let path = match std::env::var_os("SEK_TEST_HISTORY") {
            Some(path) => Some(std::path::PathBuf::from(path)),
            None => {
                let default = std::path::Path::new("/home/quininer/downloads/share/hist.json");
                default.exists().then(|| default.to_path_buf())
            }
        };
        let Some(path) = path else {
            eprintln!("no history fixture, skipped");
            return;
        };
        let Ok(data) = fs::read(&path) else {
            panic!("unreadable history fixture {}", path.display());
        };
        let raws: Vec<Raw> = serde_json::from_slice(&data).unwrap();

        let mut stats = Stats::default();
        for raw in &raws {
            if !has_args(&raw.command) {
                continue;
            }
            stats.observe(&Event {
                time: raw.time,
                cwd: raw.cwd.clone().unwrap_or_default().into_bytes(),
                command: raw.command.as_str().into(),
                code: raw.code,
                selected: false,
                session: None,
            });
        }
        assert!(!stats.commands.is_empty());

        let all: Vec<&str> = (0..stats.commands.len() as u32)
            .map(|id| stats.text(id)).collect();

        let mut queries: Vec<String> = all.iter()
            .map(|&text| first_word(text).to_string()).collect();
        queries.sort();
        queries.dedup();
        // a few deeper prefixes too
        queries.extend([
            "git ".to_string(), "git p".to_string(), "cargo ".to_string(),
            "zz".to_string(), "".to_string(),
        ]);

        let mut truncated = 0;
        let mut sizes = Vec::new();
        for query in &queries {
            let scanned: Vec<&str> = stats.prefix(query, usize::MAX)
                .map(|(name, _)| name).collect();
            let mut brute: Vec<&str> = all.iter()
                .copied().filter(|text| text.starts_with(query)).collect();
            brute.sort_unstable();
            assert_eq!(scanned, brute, "prefix mismatch for {query:?}");
            sizes.push(scanned.len());
            if stats.prefix(query, 4096).count() < brute.len() {
                truncated += 1;
            }
        }
        sizes.sort_unstable();
        eprintln!("queries: {}, candidate sizes: min {} median {} max {}, truncated at 4096: {}",
            sizes.len(), sizes.first().unwrap(), sizes[sizes.len() / 2],
            sizes.last().unwrap(), truncated);
    }

    // dropping a command must remap the transition table and session
    // pointers to the new ids, drop edges that pointed at it, and keep
    // total_events consistent with the surviving counts
    #[test]
    fn retain_commands_remmaps_transitions() {
        let event = |command: &str, time: i64| Event {
            time: Timestamp::from_millisecond(time).unwrap(),
            cwd: Vec::new(),
            command: command.into(),
            code: Some(0),
            selected: false,
            session: Some("s1".into()),
        };

        let mut stats = Stats::default();
        stats.observe(&event("alpha one", 0));
        stats.observe(&event("beta two", 1000));
        stats.observe(&event("gamma three", 2000));
        stats.observe(&event("alpha one", 3000));

        stats.recompute_total_events();
        assert_eq!(stats.total_events, 4);
        let alpha = stats.id_of("alpha one").unwrap();
        let beta = stats.id_of("beta two").unwrap();
        let gamma = stats.id_of("gamma three").unwrap();
        // one session chain: alpha->beta, beta->gamma, gamma->alpha
        assert_eq!(stats.trans[&alpha].next[&beta], 1);
        assert_eq!(stats.trans[&beta].next[&gamma], 1);
        assert_eq!(stats.trans[&gamma].next[&alpha], 1);

        stats.retain_commands(|text, _| text != "beta two");

        assert_eq!(stats.commands.len(), 2);
        assert_eq!(stats.total_events, 3);

        let new_alpha = stats.id_of("alpha one").unwrap();
        let new_gamma = stats.id_of("gamma three").unwrap();
        // alpha sorts before the dropped command and keeps its id; gamma
        // shifts down
        assert_eq!(new_alpha, alpha);
        assert_ne!(new_gamma, gamma);

        // alpha lost its only edge (alpha->beta, dropped with beta)
        let trans = &stats.trans[&new_alpha];
        assert_eq!(trans.total, 0);
        assert!(trans.next.is_empty());

        // gamma keeps its edge to alpha, remapped
        let trans = &stats.trans[&new_gamma];
        assert_eq!(trans.total, 1);
        assert_eq!(trans.next[&new_alpha], 1);

        // the session pointer follows the last event (alpha)
        assert_eq!(stats.session_last["s1"].0, new_alpha);
    }
}
