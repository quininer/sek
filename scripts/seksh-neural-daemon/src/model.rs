use std::fs;
use std::path::Path;
use anyhow::Context;

pub const MODEL_VERSION: u32 = 3;
pub const FEATURES: usize = 15;
// base features plus all pairwise products (including squares)
pub const EXPANDED: usize = FEATURES + FEATURES * (FEATURES + 1) / 2;

#[derive(Debug, Clone, Copy, Default)]
pub struct Features {
    pub age: f32,
    pub length: f32,
    pub exit: f32,
    pub recent_failure: f32,
    pub selected_dir: f32,
    pub dir: f32,
    pub overlap: f32,
    pub immediate_overlap: f32,
    pub selected_occurrences: f32,
    pub occurrences: f32,
    pub recency: f32,
    pub trans_last: f32,
    pub trans_recent: f32,
    pub trans_smooth: f32,
    // similarity to the most recent failed command in the context, excluding
    // the candidate itself: the "correction" signal
    pub fail_sim: f32,
}

impl Features {
    pub fn vector(&self) -> [f32; FEATURES] {
        [
            self.age, self.length, self.exit, self.recent_failure,
            self.selected_dir, self.dir, self.overlap, self.immediate_overlap,
            self.selected_occurrences, self.occurrences, self.recency,
            self.trans_last, self.trans_recent, self.trans_smooth, self.fail_sim,
        ]
    }
}

// base features followed by all pairwise products (including squares); the
// layout must stay in sync between inference and training
pub fn expand_into(features: &Features, x: &mut [f32; EXPANDED]) {
    let v = features.vector();
    x[..FEATURES].copy_from_slice(&v);
    let mut k = FEATURES;
    for i in 0..FEATURES {
        for j in i..FEATURES {
            x[k] = v[i] * v[j];
            k += 1;
        }
    }
}

// L2-regularized logistic regression over standardized cross-expanded
// features; the score is the logit, used for ranking only
#[derive(Debug, Clone)]
pub struct Lr {
    pub mean: Vec<f32>,
    pub std: Vec<f32>,
    pub w: Vec<f32>,
    pub b: f32,
}

impl Lr {
    pub fn zeros(mean: &[f32], std: &[f32]) -> Self {
        Lr {
            mean: mean.to_vec(),
            std: std.to_vec(),
            w: vec![0.0; EXPANDED],
            b: 0.0,
        }
    }

    pub fn score(&self, features: &Features) -> f32 {
        let mut x = [0.0; EXPANDED];
        expand_into(features, &mut x);

        let mut z = self.b;
        for i in 0..x.len() {
            z += self.w[i] * (x[i] - self.mean[i]) / self.std[i];
        }
        // a corrupted model (e.g. a denormal-but-positive std) can overflow
        // the score; a non-finite score would break the total order the
        // ranking comparators rely on
        if z.is_finite() { z } else { 0.0 }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut buf = Vec::with_capacity(8 + 4 * (3 * EXPANDED + 1));
        buf.extend_from_slice(&MODEL_VERSION.to_le_bytes());
        buf.extend_from_slice(&(EXPANDED as u32).to_le_bytes());
        for value in self.mean.iter().chain(self.std.iter()).chain(self.w.iter()) {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        buf.extend_from_slice(&self.b.to_le_bytes());

        // write-then-rename: a crash mid-write cannot corrupt the model.
        // unique tmp name per call so concurrent writers cannot collide
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = path.with_extension(format!("tmp.{}.{}",
            std::process::id(), TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        fs::write(&tmp, buf)
            .with_context(|| format!("write {}", tmp.display()))?;
        fs::rename(&tmp, path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let data = fs::read(path)
            .with_context(|| format!("read {}", path.display()))?;

        anyhow::ensure!(
            data.len() == 8 + 4 * (3 * EXPANDED + 1),
            "invalid model size"
        );

        let version = u32::from_le_bytes(data[..4].try_into().unwrap());
        anyhow::ensure!(version == MODEL_VERSION, "unsupported model version");

        let d = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        anyhow::ensure!(d == EXPANDED, "unsupported feature dimension");

        let mut values = data[8..].as_chunks::<4>().0.iter()
            .map(|&chunk| f32::from_le_bytes(chunk));

        let mut mean = Vec::with_capacity(EXPANDED);
        let mut std = Vec::with_capacity(EXPANDED);
        let mut w = Vec::with_capacity(EXPANDED);
        for _ in 0..3 * EXPANDED {
            let value = values.next().unwrap();
            if mean.len() < EXPANDED {
                mean.push(value);
            } else if std.len() < EXPANDED {
                std.push(value);
            } else {
                w.push(value);
            }
        }

        let model = Lr { mean, std, w, b: values.next().unwrap() };
        validate(&model)?;
        Ok(model)
    }
}

// a corrupted-but-right-sized file could carry non-finite parameters; NaN
// scores would make the ranking comparators non-transitive
fn validate(model: &Lr) -> anyhow::Result<()> {
    anyhow::ensure!(
        model.b.is_finite()
            && model.mean.iter().all(|v| v.is_finite())
            && model.std.iter().all(|&v| v.is_finite() && v > 0.0)
            && model.w.iter().all(|v| v.is_finite()),
        "invalid model parameters"
    );
    Ok(())
}

// mean/std of each dimension over the training samples
pub fn fit_standardize(samples: &[Vec<f32>]) -> (Vec<f32>, Vec<f32>) {
    debug_assert!(!samples.is_empty());
    let n = samples.len() as f32;
    let mut mean = vec![0.0; samples[0].len()];
    for x in samples {
        for i in 0..x.len() {
            mean[i] += x[i];
        }
    }
    for m in mean.iter_mut() {
        *m /= n;
    }
    let mut std = vec![0.0; mean.len()];
    for x in samples {
        for i in 0..x.len() {
            std[i] += (x[i] - mean[i]) * (x[i] - mean[i]);
        }
    }
    for s in std.iter_mut() {
        *s = (*s / n).sqrt().max(1e-6);
    }
    (mean, std)
}

pub struct Adam {
    m: Vec<f32>,
    v: Vec<f32>,
    t: u32,
    lr: f32,
}

impl Adam {
    pub fn new(len: usize, lr: f32) -> Self {
        Adam { m: vec![0.0; len], v: vec![0.0; len], t: 0, lr }
    }

    pub fn step(&mut self, params: &mut [f32], grads: &[f32]) {
        self.t += 1;
        let bias_corr1 = 1.0 - 0.9f32.powi(self.t as i32);
        let bias_corr2 = 1.0 - 0.999f32.powi(self.t as i32);
        for (i, (p, g)) in params.iter_mut().zip(grads).enumerate() {
            self.m[i] = 0.9 * self.m[i] + 0.1 * g;
            self.v[i] = 0.999 * self.v[i] + 0.001 * g * g;
            let mh = self.m[i] / bias_corr1;
            let vh = self.v[i] / bias_corr2;
            *p -= self.lr * mh / (vh.sqrt() + 1e-8);
        }
    }
}

// SplitMix64
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z ^ (z >> 31)
    }
}