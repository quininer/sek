use std::fs;
use std::path::Path;
use anyhow::Context;
use nalgebra::{ SMatrix, SVector };

const MODEL_VERSION: u32 = 1;
const FEATURES: usize = 11;
const HIDDEN: usize = 3;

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
}

impl Features {
    fn vector(&self) -> SVector<f32, FEATURES> {
        let mut vector = SVector::zeros();
        vector[0] = self.age;
        vector[1] = self.length;
        vector[2] = self.exit;
        vector[3] = self.recent_failure;
        vector[4] = self.selected_dir;
        vector[5] = self.dir;
        vector[6] = self.overlap;
        vector[7] = self.immediate_overlap;
        vector[8] = self.selected_occurrences;
        vector[9] = self.occurrences;
        vector[10] = self.recency;
        vector
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Network {
    w1: SMatrix<f32, HIDDEN, FEATURES>,
    b1: SVector<f32, HIDDEN>,
    w2: SVector<f32, HIDDEN>,
    b2: f32,
}

impl Network {
    pub fn zeros() -> Self {
        Network {
            w1: SMatrix::zeros(),
            b1: SVector::zeros(),
            w2: SVector::zeros(),
            b2: 0.0,
        }
    }

    // expected score in [-1, 1], used for ranking only
    pub fn score(&self, features: &Features) -> f32 {
        let hidden = (self.w1 * features.vector() + self.b1).map(|value| value.tanh());
        (self.w2.dot(&hidden) + self.b2).tanh()
    }

    pub fn random(&mut self, rng: &mut Rng) {
        for mut row in self.w1.row_iter_mut() {
            for value in row.iter_mut() {
                *value = rng.f32();
            }
        }
        for value in self.b1.iter_mut() {
            *value = rng.f32();
        }
        for value in self.w2.iter_mut() {
            *value = rng.f32();
        }
        self.b2 = rng.f32();
    }

    // one per-sample SGD step; returns the loss
    pub fn train_sample(&mut self, features: &Features, target: f32, lr: f32) -> f32 {
        let input = features.vector();
        let sums = self.w1 * input + self.b1;
        let hidden = sums.map(|value| value.tanh());
        let output = (self.w2.dot(&hidden) + self.b2).tanh();

        let delta_out = (output - target) * (1.0 - output * output);
        let delta_hidden = (delta_out * self.w2)
            .component_mul(&hidden.map(|value| 1.0 - value * value));

        self.w2 -= (lr * delta_out) * hidden;
        self.b2 -= lr * delta_out;
        self.w1 -= (lr * delta_hidden) * input.transpose();
        self.b1 -= lr * delta_hidden;

        0.5 * (target - output) * (target - output)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let mut buf = Vec::with_capacity(4 + (HIDDEN * FEATURES + 2 * HIDDEN + 1) * 4);
        buf.extend_from_slice(&MODEL_VERSION.to_le_bytes());
        for value in self.w1.iter().chain(self.b1.iter()).chain(self.w2.iter()) {
            buf.extend_from_slice(&value.to_le_bytes());
        }
        buf.extend_from_slice(&self.b2.to_le_bytes());

        fs::write(path, buf)
            .with_context(|| format!("write {}", path.display()))
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let data = fs::read(path)
            .with_context(|| format!("read {}", path.display()))?;

        anyhow::ensure!(
            data.len() == 4 + (HIDDEN * FEATURES + 2 * HIDDEN + 1) * 4,
            "invalid model size"
        );

        let version = u32::from_le_bytes(data[..4].try_into().unwrap());
        anyhow::ensure!(version == MODEL_VERSION, "unsupported model version");

        let mut values = data[4..].as_chunks::<4>().0.iter()
            .map(|&chunk| f32::from_le_bytes(chunk));

        let mut w1 = SMatrix::<f32, HIDDEN, FEATURES>::zeros();
        for mut row in w1.row_iter_mut() {
            for value in row.iter_mut() {
                *value = values.next().unwrap();
            }
        }

        let mut b1 = SVector::<f32, HIDDEN>::zeros();
        for value in b1.iter_mut() {
            *value = values.next().unwrap();
        }

        let mut w2 = SVector::<f32, HIDDEN>::zeros();
        for value in w2.iter_mut() {
            *value = values.next().unwrap();
        }

        Ok(Network {
            w1, b1, w2,
            b2: values.next().unwrap(),
        })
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

    // uniform in [-1, 1)
    pub fn f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    }
}
