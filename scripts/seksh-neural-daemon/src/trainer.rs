use std::{ fs, collections::{ BTreeMap, HashMap } };
use std::path::Path;
use anyhow::Context;
use jiff::Timestamp;
use tracing::{ info, warn };

use crate::model::{ Adam, Features, Lr, Rng, fit_standardize, EXPANDED };
use crate::stats::{ Event, QueryContext, Stats, has_args, RECENT_LIMIT };
use crate::store;

const LR: f32 = 0.05;
const L2: f32 = 1e-3;
const MAX_EPOCHS: usize = 300;
// stop after this many evaluations without improving the best snapshot
const PATIENCE: usize = 3;
// candidates per query during validation evaluation
const CANDIDATE_LIMIT: usize = 4096;

// Bring the cached stats up to date (records after the saved offsets, plus
// `extra` events), replay the full history for training samples, train the
// model and persist model and stats to `cache_dir`. The cached table is the
// base, so a retrain never discards data the log cannot supply (imports).
// Note: `extra` is empty for IPC-triggered training, so imported commands
// enter the candidate table and the normalizers but never appear as
// positive samples; only the rebuild path trains on them.
pub fn train(log_dir: &Path, cache_dir: &Path, extra: Vec<Event>) -> anyhow::Result<Option<(Lr, Stats)>> {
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
    stats.recompute_total_events();

    let (events, _) = collect_events(log_dir, extra)?;
    if events.is_empty() {
        info!("no events");
        return Ok(None);
    }

    // Training must see the same feature scales as inference, so the samples
    // are built with the merged (final) table's normalizers.
    let mut fresh = Stats::default();
    fresh.max_length = stats.max_length;
    fresh.max_occurrences = stats.max_occurrences;
    fresh.max_selected = stats.max_selected;
    fresh.started = stats.started;
    fresh.ended = stats.ended;
    // trans_smooth normalizes by total_events; every replayed sample must
    // see the final value, matching inference
    fresh.total_events = stats.total_events;

    let mut rng = Rng::new(0x42);
    let val_start = events.len() * 8 / 10;
    let samples = build_samples(&mut fresh, &events[..val_start], &mut rng);
    let mut val_table = fresh;

    let Some(model) = train_model(&samples, &mut val_table, &events[val_start..])? else {
        info!("no model trained; previous cache kept");
        return Ok(None);
    };

    if let Some(ended) = stats.ended {
        stats.prune(ended);
    }

    // stats first: a crash between the two saves then pairs the old model
    // with the new table — mismatched, but the model's standardized features
    // stay in a sane range and ranking degrades gently; the reverse order
    // would pair a new model with a stale table (wrong normalizers)
    stats.save(&cache_dir.join("stats.bin"))?;
    model.save(&cache_dir.join("model.bin"))?;

    info!(samples = samples.len(), commands = stats.commands.len(), "training done");

    Ok(Some((model, stats)))
}

// Rebuild the cache from scratch: the log plus the `extra` events (e.g. an
// import) replace whatever was cached before.
pub fn rebuild(log_dir: &Path, cache_dir: &Path, extra: Vec<Event>) -> anyhow::Result<Option<(Lr, Stats)>> {
    let (events, offsets) = collect_events(log_dir, extra)?;
    if events.is_empty() {
        info!("no events");
        return Ok(None);
    }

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
    // every event here carries arguments (collect_events filters), and
    // observe no longer counts: seed the normalizer directly
    stats.total_events = events.len() as u32;
    stats.offsets = offsets;

    // the replayed table is itself the rebuilt stats
    let mut rng = Rng::new(0x42);
    let val_start = events.len() * 8 / 10;
    let samples = build_samples(&mut stats, &events[..val_start], &mut rng);
    let mut val_table = stats.clone();
    // the validation tail still belongs to the persisted table
    for event in &events[val_start..] {
        stats.observe(event);
    }

    let Some(model) = train_model(&samples, &mut val_table, &events[val_start..])? else {
        // no model beat the no-signal baseline (or there were no samples):
        // persist the rebuilt stats anyway — an import must not be silently
        // dropped — and remove the stale model so ranking degrades to
        // heuristic-only until the next training
        stats.save(&cache_dir.join("stats.bin"))?;
        let model_path = cache_dir.join("model.bin");
        if model_path.exists() {
            fs::remove_file(&model_path)
                .with_context(|| format!("remove {}", model_path.display()))?;
        }
        info!("stats persisted, model removed; ranking heuristic-only");
        return Ok(None);
    };

    if let Some(ended) = stats.ended {
        stats.prune(ended);
    }

    // stats first, model second: see train()
    stats.save(&cache_dir.join("stats.bin"))?;
    model.save(&cache_dir.join("model.bin"))?;

    info!(samples = samples.len(), commands = stats.commands.len(), "training done");

    Ok(Some((model, stats)))
}

// Split the events 80/20 by time, train on the first part with full-batch
// Adam, keep the best snapshot by validation top-1 with patience,
// and reject the model when it cannot beat the no-signal baseline.
// Note: the metric measures the model alone, while inference fuses it
// with the heuristic ranking via RRF — the baseline gate is what keeps a
// useless model out of the fusion.
fn train_model(
    samples: &[(Features, f32)],
    val_table: &mut Stats,
    val_events: &[Event],
) -> anyhow::Result<Option<Lr>> {
    if samples.is_empty() {
        return Ok(None);
    }

    let mut expanded: Vec<Vec<f32>> = samples.iter()
        .map(|(features, _)| {
            let mut x = [0.0; EXPANDED];
            crate::model::expand_into(features, &mut x);
            x.to_vec()
        })
        .collect();
    let labels: Vec<f32> = samples.iter().map(|(_, t)| *t).collect();

    let (mean, std) = fit_standardize(&expanded);
    for x in expanded.iter_mut() {
        for i in 0..x.len() {
            x[i] = (x[i] - mean[i]) / std[i];
        }
    }

    let mut model = Lr::zeros(&mean, &std);
    let mut adam = Adam::new(EXPANDED + 1, LR);

    // the zero model is the no-signal baseline: it ranks purely by the
    // tie-break chain. A snapshot that cannot beat it adds nothing, and
    // the RRF fusion would only drag the heuristic ranking down
    let baseline = val_top1(val_table, val_events, &model);
    let mut best = model.clone();
    let mut best_eval = baseline;
    let mut stale = 0;

    for epoch in 0..MAX_EPOCHS {
        let mut grad = vec![0.0; EXPANDED];
        let mut grad_b = 0.0;
        for (x, t) in expanded.iter().zip(&labels) {
            let z = model.w.iter().zip(x).map(|(w, v)| w * v).sum::<f32>() + model.b;
            let d = 1.0 / (1.0 + (-z).exp()) - (t + 1.0) / 2.0;
            for i in 0..EXPANDED {
                grad[i] += d * x[i];
            }
            grad_b += d;
        }
        let scale = 1.0 / labels.len() as f32;
        for i in 0..EXPANDED {
            grad[i] = grad[i] * scale + L2 * model.w[i];
        }
        grad_b *= scale;

        let mut params = std::mem::take(&mut model.w);
        params.push(model.b);
        let grads = { let mut g = grad.clone(); g.push(grad_b); g };
        let mut adam_params = params;
        adam.step(&mut adam_params, &grads);
        model.w = adam_params[..EXPANDED].to_vec();
        model.b = adam_params[EXPANDED];

        // evaluate on the ranking metric, not the loss: BCE measures
        // calibration, top-1 measures what inference does
        if (epoch + 1) % 10 == 0 || epoch + 1 == MAX_EPOCHS {
            let eval = val_top1(val_table, val_events, &model);
            info!(epoch, eval, best_eval, baseline, "train epoch");
            if eval > best_eval {
                best_eval = eval;
                best = model.clone();
                stale = 0;
            } else {
                stale += 1;
                if stale >= PATIENCE {
                    break;
                }
            }
        }
    }

    if best_eval <= baseline {
        info!(eval = best_eval, baseline, "model does not beat the no-signal baseline; staying heuristic-only");
        return Ok(None);
    }

    info!(eval = best_eval, "train best");
    Ok(Some(best))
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
// command (with features as of that point) and hard negatives: one command
// sharing the first word, plus one random command.
fn build_samples(table: &mut Stats, events: &[Event], rng: &mut Rng)
    -> Vec<(Features, f32)>
{
    let mut samples: Vec<(Features, f32)> = Vec::new();
    let mut pool: Vec<String> = Vec::new();
    let mut by_word: HashMap<String, Vec<String>> = HashMap::new();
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

        // negatives: one same-first-word hard negative, one random command
        if pool.len() >= 2 {
            let word = word_of(&event.command);
            if let Some(candidates) = by_word.get(word) {
                let other = &candidates[(rng.next_u64() % candidates.len() as u64) as usize];
                if **other != *event.command {
                    samples.push((table.features(other, &ctx), -1.0));
                }
            }
            let other = &pool[(rng.next_u64() % pool.len() as u64) as usize];
            if **other != *event.command {
                samples.push((table.features(other, &ctx), -1.0));
            }
        }

        table.observe(event);
        // keep the per-word pool distinct so hard-negative sampling is not
        // biased toward commands that happened to repeat consecutively
        let word = word_of(&event.command);
        let entry = by_word.entry(word.to_string()).or_default();
        if !entry.iter().any(|c| c == &*event.command) {
            entry.push(event.command.to_string());
        }
        pool.push(event.command.to_string());

        recent.retain(|command| command != &*event.command);
        recent.insert(0, event.command.to_string());
        recent.truncate(RECENT_LIMIT);
    }

    samples
}

fn word_of(command: &str) -> &str {
    command.split_whitespace().next().unwrap_or(command)
}

// Top-1 of the model alone over the validation events, both query modes
// (first-word and random prefix), sum of the two rates.
fn val_top1(table: &Stats, events: &[Event], model: &Lr) -> f32 {
    let mut rng = Rng::new(0x43);
    let mut total = 0.0;

    for random in [false, true] {
        // replay from the same pre-validation snapshot for every mode and
        // every evaluation; the caller's table must not accumulate the
        // validation events or the early-stop metric leaks the answers.
        // `recent` restarts empty per mode for the same reason
        let mut table = table.clone();
        let mut recent: Vec<String> = Vec::new();
        let mut hits = 0;
        let mut n = 0;
        for event in events {
            let known = table.command_stats(&event.command).is_some();
            let recent_commands: Vec<&str> = recent.iter().map(String::as_str).collect();
            let ctx = QueryContext {
                now: event.time,
                cwd: &event.cwd,
                recent: &recent_commands,
            };

            if known {
                let query = if random {
                    let chars: Vec<char> = event.command.chars().collect();
                    let k = 1 + (rng.next_u64() % chars.len() as u64) as usize;
                    chars[..k].iter().collect()
                } else {
                    word_of(&event.command).to_string()
                };

                let mut best: Option<(f32, Timestamp, &str)> = None;
                for (name, stats) in table.prefix(&query, CANDIDATE_LIMIT) {
                    let score = model.score(&table.features(name, &ctx));
                    // same tie-break chain as recommend(): score desc,
                    // shorter remainder, last run desc, name asc
                    if best.is_none_or(|(top, top_run, top_name)| {
                        score > top
                            || (score == top && (
                                name.len() < top_name.len()
                                    || (name.len() == top_name.len() && (
                                        stats.last_run > top_run
                                            || (stats.last_run == top_run && name < top_name)
                                    ))
                            ))
                    }) {
                        best = Some((score, stats.last_run, name));
                    }
                }
                if best.is_some_and(|(_, _, name)| name == &*event.command) {
                    hits += 1;
                }
                n += 1;
            }

            table.observe(event);
            recent.retain(|command| command != &*event.command);
            recent.insert(0, event.command.to_string());
            recent.truncate(RECENT_LIMIT);
        }
        if n > 0 {
            total += hits as f32 / n as f32;
        }
    }

    total
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn expand_layout_is_base_then_pairs() {
        use crate::model::FEATURES;
        let features = Features { age: 1.0, length: 2.0, ..Default::default() };
        let mut x = [0.0; EXPANDED];
        crate::model::expand_into(&features, &mut x);
        let v = features.vector();
        assert_eq!(&x[..FEATURES], &v);
        // pair block starts right after the base features; (0,0), (0,1) and
        // (1,1) pin the i-then-j ordering
        assert_eq!(x[FEATURES], v[0] * v[0]);
        assert_eq!(x[FEATURES + 1], v[0] * v[1]);
        assert_eq!(x[FEATURES + FEATURES], v[1] * v[1]);
        assert_eq!(x.len(), EXPANDED);
    }
}