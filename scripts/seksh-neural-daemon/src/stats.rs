use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::fs;
use std::path::Path;
use anyhow::Context;
use jiff::Timestamp;
use serde::{ Serialize, Deserialize };

use crate::nn::Features;
use crate::store;

const MAX_DIRS: usize = 64;
pub const RECENT_LIMIT: usize = 3;
const RECENT_FAILURE_WINDOW: i64 = 120;

pub struct Event {
    pub time: Timestamp,
    pub cwd: Vec<u8>,
    pub command: Arc<str>,
    pub code: i32,
    pub selected: bool,
}

pub struct QueryContext<'a> {
    pub now: Timestamp,
    pub cwd: &'a [u8],
    pub recent: &'a [&'a str],
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct DirStats {
    pub count: u32,
    pub selected: u32,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct CommandStats {
    pub count: u32,
    pub success: u32,
    pub selected: u32,
    pub last_run: Timestamp,
    pub last_failure: Option<Timestamp>,
    pub dirs: BTreeMap<Vec<u8>, DirStats>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Stats {
    pub started: Option<Timestamp>,
    pub ended: Option<Timestamp>,
    pub max_length: usize,
    pub max_occurrences: u32,
    pub max_selected: u32,
    pub commands: BTreeMap<String, CommandStats>,
    // year log file lengths at the last build, for incremental catch-up
    pub offsets: BTreeMap<i32, u64>,
}

impl Stats {
    // Load the cached stats and catch up on records appended since the last build
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        let Ok(mut stats) = Self::load(&dir.join("stats.bin")) else {
            return Ok(Self::default());
        };

        let resume = stats.offsets.clone();
        let offsets = store::scan(dir, Some(&resume), |event| stats.observe(&event))?;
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

    pub fn observe(&mut self, event: &Event) {
        let entry = self.commands.entry((*event.command).to_string())
            .or_insert_with(|| CommandStats {
                count: 0,
                success: 0,
                selected: 0,
                last_run: event.time,
                last_failure: None,
                dirs: BTreeMap::new(),
            });

        entry.count += 1;
        entry.success += (event.code == 0) as u32;
        entry.selected += event.selected as u32;
        entry.last_run = event.time;
        if event.code != 0 {
            entry.last_failure = Some(event.time);
        }

        let dir = entry.dirs.entry(event.cwd.clone()).or_insert_with(DirStats::default);
        dir.count += 1;
        dir.selected += event.selected as u32;

        if entry.dirs.len() > MAX_DIRS {
            if let Some(key) = entry.dirs.iter()
                .min_by_key(|(_, stats)| stats.count)
                .map(|(key, _)| key.clone())
            {
                entry.dirs.remove(&key);
            }
        }

        self.started = Some(self.started.map_or(event.time, |time| time.min(event.time)));
        self.ended = Some(self.ended.map_or(event.time, |time| time.max(event.time)));
        self.max_length = self.max_length.max(event.command.chars().count());
        self.max_occurrences = self.max_occurrences.max(entry.count);
        self.max_selected = self.max_selected.max(entry.selected);
    }

    pub fn prefix<'a>(&'a self, prefix: &'a str, limit: usize)
        -> impl Iterator<Item = (&'a str, &'a CommandStats)> + 'a
    {
        self.commands.range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(move |(name, _)| name.starts_with(prefix))
            .take(limit)
            .map(|(name, stats)| (name.as_str(), stats))
    }

    // Features of a command as of the given context; unknown commands fall back
    // to defaults (age 1.0), the length is always computed from the string
    pub fn features(&self, command: &str, ctx: &QueryContext<'_>) -> Features {
        let length = (command.chars().count() as f32 / self.max_length.max(1) as f32).min(1.0);

        let Some(stats) = self.commands.get(command) else {
            return Features {
                age: 1.0,
                length,
                ..Default::default()
            };
        };

        let span = match (self.started, self.ended) {
            (Some(started), Some(ended)) => ((ended - started).as_millis_f64()).max(1.0) as f32,
            _ => 1.0,
        };

        let age = ((ctx.now - stats.last_run).as_millis_f64() as f32 / span).clamp(0.0, 1.0);
        let exit = stats.success as f32 / stats.count.max(1) as f32;
        let recent_failure = if stats.last_failure.is_some_and(|failed|
            (ctx.now - failed).as_millis_f64().abs() < RECENT_FAILURE_WINDOW as f64 * 1000.0,
        ) { 1.0 } else { 0.0 };

        let dir = stats.dirs.get(ctx.cwd);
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
            selected_occurrences, occurrences,
        }
    }
}

fn first_word(command: &str) -> &str {
    command.split_whitespace().next().unwrap_or(command)
}

