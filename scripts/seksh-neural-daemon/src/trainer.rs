use std::collections::{ BTreeMap, HashMap };
use std::path::Path;
use tracing::{ info, warn };

use crate::nn::{ Features, Network, Rng };
use crate::stats::{ Event, QueryContext, Stats, has_args, RECENT_LIMIT };
use crate::store;

const LR: f32 = 3e-3;
const MAX_EPOCHS: usize = 200;
const PLATEAU: usize = 10;

// Bring the cached stats up to date (records after the saved offsets, plus
// `extra` events), replay the full history for training samples, train the
// network and persist model and stats to `cache_dir`. The cached table is the
// base, so a retrain never discards data the log cannot supply (imports).
pub fn train(log_dir: &Path, cache_dir: &Path, extra: Vec<Event>) -> anyhow::Result<Option<(Network, Stats)>> {
    let mut rng = Rng::new(0x42);

    let mut stats = match Stats::load(&cache_dir.join("stats.bin")) {
        Ok(stats) => stats,
        Err(err) => {
            warn!(?err, "failed to load stats.bin; training without the cached table");
            Stats::default()
        }
    };
    // argless commands carry no suggestion value; drop entries kept from
    // before they were excluded
    stats.retain_commands(|text, _| has_args(text));
    let resume = stats.offsets.clone();

    // Observation is order-independent, so the catch-up records and the
    // imports need no chronological merge here.
    let offsets = store::scan(log_dir, Some(&resume), |event| stats.observe(&event))?;
    for event in &extra {
        stats.observe(event);
    }
    stats.offsets = offsets;

    let (events, _) = collect_events(log_dir, extra)?;

    // Training must see the same feature scales as inference, so the samples
    // are built with the merged (final) table's normalizers.
    let mut fresh = Stats::default();
    fresh.max_length = stats.max_length;
    fresh.max_occurrences = stats.max_occurrences;
    fresh.max_selected = stats.max_selected;
    fresh.started = stats.started;
    fresh.ended = stats.ended;

    let samples = build_samples(&mut fresh, &events, &mut rng);
    persist(samples, stats, cache_dir, rng)
}

// Rebuild the cache from scratch: the log plus the `extra` events (e.g. an
// import) replace whatever was cached before.
pub fn rebuild(log_dir: &Path, cache_dir: &Path, extra: Vec<Event>) -> anyhow::Result<Option<(Network, Stats)>> {
    let (events, offsets) = collect_events(log_dir, extra)?;

    // normalizers from the whole history up front, so the samples see the
    // same feature scales as inference
    let mut counts: HashMap<&str, u32> = HashMap::new();
    let mut selected: HashMap<&str, u32> = HashMap::new();
    for event in &events {
        *counts.entry(&*event.command).or_insert(0) += 1;
        if event.selected {
            *selected.entry(&*event.command).or_insert(0) += 1;
        }
    }

    let mut stats = Stats::default();
    stats.max_length = events.iter()
        .map(|event| event.command.chars().count()).max().unwrap_or(0);
    stats.max_occurrences = counts.values().copied().max().unwrap_or(0);
    stats.max_selected = selected.values().copied().max().unwrap_or(0);
    stats.started = events.iter().map(|event| event.time).min();
    stats.ended = events.iter().map(|event| event.time).max();
    stats.offsets = offsets;

    let mut rng = Rng::new(0x42);
    // the replayed table is itself the rebuilt stats
    let samples = build_samples(&mut stats, &events, &mut rng);
    persist(samples, stats, cache_dir, rng)
}

// The full event list (log and `extra` merged chronologically), argless
// commands excluded.
fn collect_events(log_dir: &Path, extra: Vec<Event>)
    -> anyhow::Result<(Vec<Event>, BTreeMap<i32, u64>)>
{
    let mut events: Vec<Event> = Vec::new();
    let mut pending = extra.into_iter().peekable();
    let offsets = store::scan(log_dir, None, |event| {
        while let Some(front) = pending.peek() {
            if front.time > event.time {
                break;
            }
            events.push(pending.next().unwrap());
        }
        events.push(event);
    })?;
    events.extend(pending);
    events.retain(|event| has_args(&event.command));
    Ok((events, offsets))
}

// Replay the events into `table`, producing positive samples for each executed
// command (with features as of that point) and random negatives from the pool.
fn build_samples(table: &mut Stats, events: &[Event], rng: &mut Rng)
    -> Vec<(Features, f32)>
{
    let mut samples: Vec<(Features, f32)> = Vec::new();
    let mut pool: Vec<String> = Vec::new();
    // newest-first and deduplicated, mirroring the daemon's LRU queue
    let mut recent: Vec<String> = Vec::new();

    for event in events {
        let recent_commands: Vec<&str> = recent.iter().map(String::as_str).collect();
        let ctx = QueryContext {
            now: event.time,
            cwd: &event.cwd,
            recent: &recent_commands,
        };

        // positive: the command actually executed, with features as of now
        samples.push((table.features(&event.command, &ctx), 1.0));

        // negative: a random other command
        if pool.len() >= 2 {
            for _ in 0..3 {
                let other = &pool[(rng.next_u64() % pool.len() as u64) as usize];
                if **other != *event.command {
                    samples.push((table.features(other, &ctx), -1.0));
                    break;
                }
            }
        }

        table.observe(event);
        pool.push(event.command.to_string());

        recent.retain(|command| command != &*event.command);
        recent.insert(0, event.command.to_string());
        recent.truncate(RECENT_LIMIT);
    }

    samples
}

fn persist(mut samples: Vec<(Features, f32)>, mut stats: Stats, cache_dir: &Path, mut rng: Rng)
    -> anyhow::Result<Option<(Network, Stats)>>
{
    if samples.is_empty() {
        info!("no training samples");
        return Ok(None);
    }

    let mut network = Network::zeros();
    network.random(&mut rng);

    let mut best = network;
    let mut best_error = f32::INFINITY;
    let mut plateau = 0;

    for epoch in 0..MAX_EPOCHS {
        shuffle(&mut samples, &mut rng);

        let mut error = 0.0;
        for (features, target) in &samples {
            error += network.train_sample(features, *target, LR);
        }
        error /= samples.len() as f32;

        info!(epoch, error, best_error, "train epoch");

        if error < best_error {
            best_error = error;
            best = network;
            plateau = 0;
        } else {
            plateau += 1;
            if plateau >= PLATEAU {
                break;
            }
        }
    }

    if let Some(ended) = stats.ended {
        stats.prune(ended);
    }

    best.save(&cache_dir.join("model.bin"))?;
    stats.save(&cache_dir.join("stats.bin"))?;

    info!(samples = samples.len(), commands = stats.commands.len(), error = best_error, "training done");

    Ok(Some((best, stats)))
}

fn shuffle(samples: &mut [(Features, f32)], rng: &mut Rng) {
    for i in (1..samples.len()).rev() {
        let j = (rng.next_u64() % (i + 1) as u64) as usize;
        samples.swap(i, j);
    }
}