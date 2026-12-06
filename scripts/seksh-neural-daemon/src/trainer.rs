use std::collections::HashMap;
use std::path::Path;
use tracing::info;

use crate::nn::{ Features, Network, Rng };
use crate::stats::{ Event, QueryContext, Stats, RECENT_LIMIT };
use crate::store;

const LR: f32 = 3e-3;
const MAX_EPOCHS: usize = 200;
const PLATEAU: usize = 10;

// Scan the full log history in `log_dir`, build stats and learning-to-rank
// samples, train the network and persist model, stats and scan offsets to
// `cache_dir` (rebuildable cache, not log data). `extra` events (sorted by
// time, e.g. from an import) are merged in chronologically; the log is untouched.
pub fn train(log_dir: &Path, cache_dir: &Path, extra: Vec<Event>) -> anyhow::Result<Option<(Network, Stats)>> {
    // fixed seed so the same history always yields the same model
    let mut rng = Rng::new(0x42);

    // Merge log and imported events into one chronological list. Features need the
    // per-command state as of each event, but the normalizers (max length, occurrences,
    // selected counts and the time range) must be the final whole-history values so
    // training sees the same feature scales as inference.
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

    let mut counts: HashMap<&str, u32> = HashMap::new();
    let mut selected: HashMap<&str, u32> = HashMap::new();
    let mut max_length = 0;
    for event in &events {
        let command = &*event.command;
        *counts.entry(command).or_insert(0) += 1;
        if event.selected {
            *selected.entry(command).or_insert(0) += 1;
        }
        max_length = max_length.max(event.command.chars().count());
    }

    let mut stats = Stats::default();
    stats.max_length = max_length;
    stats.max_occurrences = counts.values().copied().max().unwrap_or(0);
    stats.max_selected = selected.values().copied().max().unwrap_or(0);
    stats.started = events.iter().map(|event| event.time).min();
    stats.ended = events.iter().map(|event| event.time).max();

    let mut samples: Vec<(Features, f32)> = Vec::new();
    let mut pool: Vec<String> = Vec::new();
    // newest-first and deduplicated, mirroring the daemon's LRU queue
    let mut recent: Vec<String> = Vec::new();

    let mut process = |event: Event| {
        let recent_commands: Vec<&str> = recent.iter().map(String::as_str).collect();
        let ctx = QueryContext {
            now: event.time,
            cwd: &event.cwd,
            recent: &recent_commands,
        };

        // positive: the command actually executed, with features as of now
        samples.push((stats.features(&event.command, &ctx), 1.0));

        // negative: a random other command
        if pool.len() >= 2 {
            for _ in 0..3 {
                let other = &pool[(rng.next_u64() % pool.len() as u64) as usize];
                if **other != *event.command {
                    samples.push((stats.features(other, &ctx), -1.0));
                    break;
                }
            }
        }

        stats.observe(&event);
        pool.push(event.command.to_string());

        recent.retain(|command| command != &*event.command);
        recent.insert(0, event.command.to_string());
        recent.truncate(RECENT_LIMIT);
    };

    for event in events {
        process(event);
    }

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
    stats.offsets = offsets;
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
