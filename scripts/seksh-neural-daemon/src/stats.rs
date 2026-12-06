use std::collections::BTreeMap;
use std::sync::Arc;
use std::fs;
use std::path::Path;
use anyhow::Context;
use jiff::Timestamp;
use serde::{ Serialize, Deserialize };
use tracing::warn;

use crate::nn::Features;
use crate::store;

const MAX_DIRS: usize = 64;
pub const RECENT_LIMIT: usize = 3;
const RECENT_FAILURE_WINDOW: i64 = 120;
const PRUNE_STALE_SECONDS: f64 = 90.0 * 24.0 * 60.0 * 60.0; // three months

pub struct Event {
    pub time: Timestamp,
    pub cwd: Vec<u8>,
    pub command: Arc<str>,
    pub code: Option<i32>,
    pub selected: bool,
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
    // year log file lengths at the last build, for incremental catch-up
    pub offsets: BTreeMap<i32, u64>,
}

impl Stats {
    // Load the cached stats and catch up on records appended since the last build
    pub fn open(cache_dir: &Path, log_dir: &Path) -> anyhow::Result<Self> {
        let mut stats = match Self::load(&cache_dir.join("stats.bin")) {
            Ok(stats) => stats,
            Err(err) => {
                warn!(?err, "failed to load stats.bin; starting with empty stats");
                return Ok(Self::default());
            }
        };

        let resume = stats.offsets.clone();
        let offsets = store::scan(log_dir, Some(&resume), |event| stats.observe(&event))?;
        stats.offsets = offsets;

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
        fs::write(path, buf)
            .with_context(|| format!("write {}", path.display()))
    }

    // text of the command with the given id
    fn text(&self, id: u32) -> &str {
        let start = if id == 0 { 0 } else { self.ends[id as usize - 1] as usize };
        &self.arena[start..self.ends[id as usize] as usize]
    }

    fn lookup(&self, command: &str) -> Option<&CommandStats> {
        self.order.binary_search_by(|&id| self.text(id).cmp(command))
            .ok()
            .map(|pos| &self.commands[self.order[pos] as usize])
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
    }

    // Drop stale failures: latest completed run exited non-zero and unseen for
    // three months. Never-finished runs emit no event, so long-running commands
    // are untouched. `now` should be the latest event time (deterministic).
    pub fn prune(&mut self, now: Timestamp) {
        let stale_ms = PRUNE_STALE_SECONDS * 1000.0;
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

        let mut arena = String::new();
        let mut ends = Vec::new();
        let mut commands = Vec::new();
        for (old, stats) in old_commands.into_iter().enumerate() {
            let start = if old == 0 { 0 } else { old_ends[old - 1] as usize };
            let text = &old_arena[start..old_ends[old] as usize];
            if !keep(text, &stats) {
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

        self.arena = arena;
        self.ends = ends;
        self.commands = commands;
        self.order = order;
        self.max_length = max_length;
        self.max_occurrences = max_occurrences;
        self.max_selected = max_selected;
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

        Features {
            age, length, exit, recent_failure, selected_dir,
            dir: dir_ratio, overlap, immediate_overlap,
            selected_occurrences, occurrences, recency,
        }
    }
}

fn first_word(command: &str) -> &str {
    command.split_whitespace().next().unwrap_or(command)
}

// A command without arguments has no suggestion value.
pub(crate) fn has_args(command: &str) -> bool {
    command.split_whitespace().count() > 1
}
