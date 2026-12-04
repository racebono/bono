//! The small numerics the strategy engine shares: a dense Cholesky solve and sampler for the
//! calibration's ridge fit (a few dozen unknowns, so no linear algebra crate), robust weights, and
//! a random source keyed by race, car, lap and purpose, so paired rollouts keep the same luck after
//! their moves diverge.

use crate::engineer::weather::scenario::normal;
use rand::{RngExt, TryRng, rand_core::utils};
use std::convert::Infallible;

/// The lower-triangular factor `L` of a symmetric positive-definite matrix `A = L·Lᵀ`
#[derive(Clone, Debug, PartialEq)]
pub struct Cholesky {
    pub n: usize,
    /// Row-major `n × n`, zero above the diagonal
    pub lower: Vec<f64>,
}

/// Factors a row-major `n × n` symmetric matrix (only its lower triangle is read). `None` when it
/// isn't positive definite, including a NaN entry
pub fn cholesky_decompose(matrix: &[f64], n: usize) -> Option<Cholesky> {
    assert_eq!(matrix.len(), n * n, "matrix isn't {n} × {n}");
    let mut lower = vec![0.0; n * n];
    for i in 0..n {
        for j in 0..=i {
            let dot: f64 = (0..j).map(|k| lower[i * n + k] * lower[j * n + k]).sum();
            let v = matrix[i * n + j] - dot;
            if i == j {
                // `!(v > 0)` also rejects NaN
                if !(v > 0.0) {
                    return None;
                }
                lower[i * n + i] = v.sqrt();
            } else {
                lower[i * n + j] = v / lower[j * n + j];
            }
        }
    }
    Some(Cholesky { n, lower })
}

/// Solves `A·x = rhs` for the factored `A`: `L·y = rhs` forward, then `Lᵀ·x = y` back
pub fn cholesky_solve(chol: &Cholesky, rhs: &[f64]) -> Vec<f64> {
    assert_eq!(rhs.len(), chol.n);
    let y = forward(chol, rhs);
    back(chol, &y)
}

/// Draws `count` vectors around `mean` with the factored `A` as their precision, so their
/// covariance is `A⁻¹`: for `z ~ N(0, I)`, `δ` solving `Lᵀ·δ = z` has covariance
/// `L⁻ᵀ·L⁻¹ = A⁻¹`, without inverting `A`
pub fn cholesky_sample_draws(
    chol: &Cholesky,
    mean: &[f64],
    count: usize,
    rng: &mut impl rand::Rng,
) -> Vec<Vec<f64>> {
    assert_eq!(mean.len(), chol.n);
    (0..count)
        .map(|_| {
            let z: Vec<f64> = (0..chol.n).map(|_| normal(rng)).collect();
            let delta = back(chol, &z);
            mean.iter().zip(delta).map(|(m, d)| m + d).collect()
        })
        .collect()
}

/// Solves `L·y = b`
fn forward(chol: &Cholesky, b: &[f64]) -> Vec<f64> {
    let (n, l) = (chol.n, &chol.lower);
    let mut y = vec![0.0; n];
    for i in 0..n {
        let dot: f64 = (0..i).map(|k| l[i * n + k] * y[k]).sum();
        y[i] = (b[i] - dot) / l[i * n + i];
    }
    y
}

/// Solves `Lᵀ·x = y`
fn back(chol: &Cholesky, y: &[f64]) -> Vec<f64> {
    let (n, l) = (chol.n, &chol.lower);
    let mut x = vec![0.0; n];
    for i in (0..n).rev() {
        let dot: f64 = (i + 1..n).map(|k| l[k * n + i] * x[k]).sum();
        x[i] = (y[i] - dot) / l[i * n + i];
    }
    x
}

/// The Huber weight of a residual in iteratively reweighted least squares: 1 within `delta`, then
/// `delta / |residual|`, so a gross mistake pulls the fit linearly rather than quadratically
pub fn huber_weight(residual: f64, delta: f64) -> f64 {
    let r = residual.abs();
    if r <= delta { 1.0 } else { delta / r }
}

pub fn sigmoid(x: f64) -> f64 {
    1.0 / (1.0 + (-x).exp())
}

/// What a keyed random stream is drawn for, so each use in a rollout has its own stream
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RngPurpose {
    Weather,
    Lookahead,
    ParamDraw,
    RivalInit,
    RivalPit,
    LapNoise,
    Overtake,
}

/// SplitMix64's increment
const GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;

/// A SplitMix64 stream seeded from `(race, car, lap, purpose)`. Two rollouts of the same race that
/// make different moves still draw the same weather, rival stops and lap noise for each car and
/// lap, because no draw shifts another stream
#[derive(Clone, Debug)]
pub struct KeyedRng {
    state: u64,
}

impl KeyedRng {
    pub fn new(race_id: u64, car_id: i64, lap: u32, purpose: RngPurpose) -> Self {
        let key = [race_id, car_id as u64, u64::from(lap), purpose as u64];
        let state = key
            .iter()
            .fold(0, |h: u64, &k| mix(h.wrapping_add(GAMMA) ^ k));
        Self { state }
    }

    /// A uniform draw from [0, 1)
    pub fn next_f64(&mut self) -> f64 {
        self.random()
    }
}

/// SplitMix64's output mix
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

// Never fails, so `rand::Rng` comes with it
impl TryRng for KeyedRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok((self.try_next_u64()? >> 32) as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        self.state = self.state.wrapping_add(GAMMA);
        Ok(mix(self.state))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        utils::fill_bytes_via_next_word(dst, || self.try_next_u64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cholesky_solves_spd_system_and_samples_match_covariance() {
        // Solve A·x = b for A = [[4, 2], [2, 3]], b = [10, 8]: x = [1.75, 1.5]
        let a = vec![4.0, 2.0, 2.0, 3.0];
        let b = vec![10.0, 8.0];
        let chol = cholesky_decompose(&a, 2).expect("SPD");
        let x = cholesky_solve(&chol, &b);
        assert!((x[0] - 1.75).abs() < 1e-10);
        assert!((x[1] - 1.50).abs() < 1e-10);

        // Draws with precision A (covariance A⁻¹): the sample mean is near x, the covariance near
        // A⁻¹ = [[3, −2], [−2, 4]] / (12 − 4) = [[0.375, −0.25], [−0.25, 0.5]]
        let mut rng = KeyedRng::new(42, 0, 0, RngPurpose::ParamDraw);
        let draws = cholesky_sample_draws(&chol, &x, 4000, &mut rng);
        let n = draws.len() as f64;
        let mean = |i: usize| draws.iter().map(|d| d[i]).sum::<f64>() / n;
        let (mean0, mean1) = (mean(0), mean(1));
        let cov = |i: usize, mi: f64, j: usize, mj: f64| {
            draws.iter().map(|d| (d[i] - mi) * (d[j] - mj)).sum::<f64>() / n
        };
        assert!((mean0 - 1.75).abs() < 0.05);
        assert!((mean1 - 1.50).abs() < 0.05);
        assert!((cov(0, mean0, 0, mean0) - 0.375).abs() < 0.05);
        assert!((cov(1, mean1, 1, mean1) - 0.5).abs() < 0.05);
        assert!((cov(0, mean0, 1, mean1) + 0.25).abs() < 0.05);
    }

    #[test]
    fn keyed_rng_stays_aligned_across_divergent_branches() {
        let mut a = KeyedRng::new(17, 4, 30, RngPurpose::RivalPit);
        let mut b = KeyedRng::new(17, 4, 30, RngPurpose::RivalPit);
        let mut c = KeyedRng::new(17, 4, 30, RngPurpose::Overtake);
        assert_eq!(a.next_f64(), b.next_f64());
        assert_ne!(
            KeyedRng::new(17, 4, 30, RngPurpose::RivalPit).next_f64(),
            c.next_f64()
        );
    }

    #[test]
    fn huber_weight_is_one_inside_delta_and_decays_outside() {
        assert_eq!(huber_weight(0.01, 0.025), 1.0);
        assert!((huber_weight(0.10, 0.025) - 0.25).abs() < 1e-12);
    }
}
