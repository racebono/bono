//! The offline priors shipped with Bono (`shipped_priors.json`): pace, tyre-age slope and tyre
//! wear by compound and wetness, fuel load, pit stop costs, the passing chance and the rival stop
//! model. Stage 1's fits are centred on them, so a weekend with no wet laps still knows that Wets
//! beat slicks on a wet track, and they give way as laps come in (`ENGINEER_V2_STRATEGY.md`, 1.3
//! and 2.3).
//!
//! The numbers are fitted from the LMU recordings in `D:\LMUData` by the ignored test
//! `strategy::offline::writes_shipped_priors`, which rewrites the file; knots the recordings don't
//! reach keep their hand-seeded values. The file's `source` list says where each came from and
//! which are guesses; nothing reads it, and serde ignores fields a struct doesn't name.

use super::Compound;
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

/// The wetness knots of the strategy curves: LMU's `weather::STEPS` with a knee at `0.09`
/// between `0.05` and `0.125`, where slick pace stays nearly flat before the aquaplaning cliff
pub const KNOTS: [f64; 7] = [0.0, 0.05, 0.09, 0.125, 0.4, 0.6, 1.0];
pub const KNOT_COUNT: usize = KNOTS.len();

/// The priors, read once from the file built into Bono. Immutable, so the one static is safe to
/// share between threads
static SHIPPED: LazyLock<ShippedPriors> = LazyLock::new(|| {
    // Pinned by the tests below, which read it
    serde_json::from_str(include_str!("shipped_priors.json"))
        .expect("the shipped strategy priors read")
});

#[derive(Clone, Debug, Deserialize)]
pub struct ShippedPriors {
    /// Universal default curves used across every sim and class
    pub generic: ClassPriors,
    /// Optional per-class prefix overrides (empty in shipped priors; kept for custom fixtures)
    #[serde(default)]
    pub classes: BTreeMap<String, ClassPriors>,
    /// Optional per-sim wetness pace overrides (e.g. sim-specific slick aquaplaning cliff),
    /// defaulting to `generic.pace` for unseen sims
    #[serde(default)]
    pub sims: BTreeMap<String, CompoundCurves>,
    pub load: LoadCoeffPrior,
    pub pit: PitCostPrior,
    #[serde(default)]
    pub warmup: WarmupPrior,
    pub passing: PassingPrior,
    pub stop_model: StopModelPrior,
}

/// One class's curves. The spreads are independent per knot, so they're kept tight enough that
/// draws keep slicks faster on a dry track and Wets faster from 0.4 wetness up
#[derive(Clone, Debug, Deserialize)]
pub struct ClassPriors {
    /// Log lap-time offset from a dry slick on a dry track. Relative, so it transfers across
    /// classes
    pub pace: CompoundCurves,
    /// Log lap time added per lap of effective tyre age
    pub age_slope: CompoundCurves,
    /// Log of the most-worn tyre's wear in % per lap, at tyre-wear multiplier 1. Fit and draw it
    /// in log space, so wear stays positive
    pub wear: CompoundCurves,
}

/// Every non-wet compound (Soft, Medium, Hard, or a name we don't know) shares the dry-slick
/// curve; its spread covers the difference between them
#[derive(Clone, Debug, Deserialize)]
pub struct CompoundCurves {
    pub dry_slick: WetnessPriorCurve,
    pub wet: WetnessPriorCurve,
}

/// A prior mean and spread at each of [`KNOTS`], linear between them
#[derive(Clone, Debug, Deserialize)]
pub struct WetnessPriorCurve {
    pub mean: [f64; KNOT_COUNT],
    pub sd: [f64; KNOT_COUNT],
}

/// Lap time per unit of load, as a log lap-time coefficient
#[derive(Clone, Debug, Deserialize)]
pub struct LoadCoeffPrior {
    pub per_litre: f64,
    #[serde(default = "default_per_litre_sd")]
    pub per_litre_sd: f64,
    pub per_energy_pct: f64,
    #[serde(alias = "sd", default = "default_per_energy_pct_sd")]
    pub per_energy_pct_sd: f64,
}

fn default_per_litre_sd() -> f64 {
    0.000064
}

fn default_per_energy_pct_sd() -> f64 {
    0.0003
}

/// What a stop costs before any of this track's or class's stops are seen. The spreads weigh an
/// observed stop against the prior
#[derive(Clone, Debug, Deserialize)]
pub struct PitCostPrior {
    /// Pit entry to exit, minus the time the lap would have taken there, minus time stationary
    pub lane_loss_s: f64,
    pub lane_loss_sd_s: f64,
    pub refuel_rate_l_per_s: f64,
    pub refuel_rate_sd_l_per_s: f64,
    pub energy_rate_pct_per_s: f64,
    /// All four tyres, at a fuel car's stop
    pub tyre_change_s: f64,
    pub tyre_change_sd_s: f64,
    /// Tyres fitted once refuelling ends, else during it
    pub tyres_after_fuel: bool,
    /// The same at an energy car's stop, which LMU services differently
    pub energy_tyre_change_s: f64,
    pub energy_tyre_change_sd_s: f64,
    pub energy_tyres_after_fill: bool,
    /// Per damage level summed over the body damage zones
    pub repair_s_per_severity: f64,
}

/// Universal cold-tyre thermal warmup priors (sim- and class-agnostic cold-start defaults)
#[derive(Clone, Debug, Deserialize)]
pub struct WarmupPrior {
    /// Per-lap exponential retention of cold-tyre deficit (`D_{k+1} = rho * D_k`)
    pub rho: f64,
    /// Log lap-time loss per °C of force-weighted cold-tyre temperature deficit
    pub g_log_per_c: f64,
    /// Prior spread of `g_log_per_c`
    pub g_log_per_c_sd: f64,
    /// Tyre blanket temperature (°C) when `tire_warmers` is On
    pub blanket_c: f64,
    /// Fallback steady-state operating temperature (°C) for dry slicks
    pub default_t_ss_dry_c: f64,
    /// Fallback steady-state operating temperature (°C) for wets
    pub default_t_ss_wet_c: f64,
}

impl Default for WarmupPrior {
    fn default() -> Self {
        Self {
            rho: 0.70,
            g_log_per_c: 0.0006,
            g_log_per_c_sd: 0.0005,
            blanket_c: 80.0,
            default_t_ss_dry_c: 90.0,
            default_t_ss_wet_c: 52.0,
        }
    }
}

/// `P(pass this lap) = sigmoid(intercept + per_pace_delta_s × pace delta)` for a car close behind,
/// the pace delta in seconds per lap in its favour
#[derive(Clone, Debug, Deserialize)]
pub struct PassingPrior {
    pub intercept: f64,
    pub intercept_sd: f64,
    pub per_pace_delta_s: f64,
    pub per_pace_delta_sd: f64,
    /// Lost by both cars when a pass succeeds
    pub duel_loss_s: f64,
    /// How close a car is held behind when a pass fails
    pub min_blocked_gap_s: f64,
}

/// One draw of the rival stop model: `P(pits) = sigmoid(λ·Δ + φ·ln(laps of fuel left) +
/// κ·cover + δ·damage + b)` (`ENGINEER_V2_STRATEGY.md`, 2.2.3)
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct StopModelParams {
    pub lambda: f64,
    pub phi: f64,
    pub kappa: f64,
    pub delta: f64,
    pub bias: f64,
    /// Time stops on fuel and covering alone, still choosing the compound from the look-ahead,
    /// for when score-and-react fails its bar (2.3)
    pub use_fuel_only_timing: bool,
}

/// The stop model's prior, fitted offline (the `source` list says how). The parameters are
/// drawn independently, and the race seed clamps `lambda`, `kappa` and `delta` at 0 or more: a
/// rival never avoids the better stop, an undercut or a repair
#[derive(Clone, Debug, Deserialize)]
pub struct StopModelPrior {
    pub mean: StopModelParams,
    /// For `lambda`, `phi`, `kappa`, `delta` and `bias`, in that order
    pub sd: [f64; 5],
}

impl ShippedPriors {
    pub fn shipped() -> &'static ShippedPriors {
        &SHIPPED
    }

    /// The pace prior for `compound` in `class`, or the generic class's
    pub fn pace_curve(&self, class: &str, compound: &Compound) -> &WetnessPriorCurve {
        self.class(class).pace.for_compound(compound)
    }

    /// Sim-aware pace prior: uses an explicit class override if present, else a per-sim wetness
    /// curve override from `sims` (case-insensitive), else `generic.pace`.
    pub fn sim_pace_curve(&self, sim: &str, class: &str, compound: &Compound) -> &WetnessPriorCurve {
        if let Some(cls) = self
            .classes
            .iter()
            .filter(|(key, _)| class.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .map(|(_, priors)| priors)
        {
            return cls.pace.for_compound(compound);
        }
        if let Some((_, curves)) = self.sims.iter().find(|(k, _)| k.eq_ignore_ascii_case(sim)) {
            return curves.for_compound(compound);
        }
        self.generic.pace.for_compound(compound)
    }

    /// The tyre-age slope prior for `compound` in `class`, or the generic class's
    pub fn age_slope_curve(&self, class: &str, compound: &Compound) -> &WetnessPriorCurve {
        self.class(class).age_slope.for_compound(compound)
    }

    /// The log wear prior for `compound` in `class`, or the generic class's
    pub fn wear_curve(&self, class: &str, compound: &Compound) -> &WetnessPriorCurve {
        self.class(class).wear.for_compound(compound)
    }

    /// The entry with the longest key `class` starts with, else the generic one
    fn class(&self, class: &str) -> &ClassPriors {
        self.classes
            .iter()
            .filter(|(key, _)| class.starts_with(key.as_str()))
            .max_by_key(|(key, _)| key.len())
            .map_or(&self.generic, |(_, priors)| priors)
    }
}

impl CompoundCurves {
    fn for_compound(&self, compound: &Compound) -> &WetnessPriorCurve {
        if compound.wet {
            &self.wet
        } else {
            &self.dry_slick
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The generic class and every class entry
    fn all_classes(p: &ShippedPriors) -> Vec<(&str, &ClassPriors)> {
        let mut all = vec![("generic", &p.generic)];
        all.extend(p.classes.iter().map(|(k, c)| (k.as_str(), c)));
        all
    }

    #[test]
    fn shipped_priors_extrapolate_wet_vs_slick_and_handle_unknown_compounds() {
        let p = ShippedPriors::shipped();
        let dry = Compound::from_name("Medium");
        let wet = Compound::from_name("Wet");
        let unknown_dry = Compound::from_name("Reifen Weich Localized");

        let dry_curve = p.pace_curve("LMP2", &dry);
        let wet_curve = p.pace_curve("LMP2", &wet);
        let unk_curve = p.pace_curve("UnknownClass", &unknown_dry);

        // Dry track (knot 0): Slicks faster than Wets; wet track (knot 4 = 0.40): Wets faster than Slicks
        assert!(dry_curve.mean[0] < wet_curve.mean[0]);
        assert!(wet_curve.mean[4] < dry_curve.mean[4]);
        // Wets on dry track wear faster than Slicks on dry track
        let wet_wear = p.wear_curve("LMP2", &wet);
        let dry_wear = p.wear_curve("LMP2", &dry);
        assert!(wet_wear.mean[0] > dry_wear.mean[0]);
        // Unknown localized dry compound maps to generic dry slick curve with finite positive SDs
        assert!(unk_curve.sd.iter().all(|&s| s.is_finite() && s > 0.0));
        assert!(unk_curve.mean[4] > unk_curve.mean[0]);
    }

    #[test]
    fn wet_vs_slick_ordering_holds_by_two_combined_sds() {
        let p = ShippedPriors::shipped();
        for (name, class) in all_classes(p) {
            let (slick, wet) = (&class.pace.dry_slick, &class.pace.wet);
            let z = |i: usize| {
                (wet.mean[i] - slick.mean[i]) / (wet.sd[i].powi(2) + slick.sd[i].powi(2)).sqrt()
            };
            // Slicks faster on a dry track, Wets faster from 0.4 (knots 4..) up
            assert!(z(0) >= 2.0, "{name}: knot 0 z = {}", z(0));
            for i in 4..KNOT_COUNT {
                assert!(z(i) <= -2.0, "{name}: knot {i} z = {}", z(i));
            }
        }
    }

    #[test]
    fn every_curve_sd_is_finite_and_positive() {
        let p = ShippedPriors::shipped();
        for (name, class) in all_classes(p) {
            for curves in [&class.pace, &class.age_slope, &class.wear] {
                for curve in [&curves.dry_slick, &curves.wet] {
                    assert!(
                        curve.sd.iter().all(|&s| s.is_finite() && s > 0.0),
                        "{name}: {curve:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn wear_draws_stay_physical() {
        // The 99th percentile of every knot's log-normal wear draw stays a believable % per lap
        let p = ShippedPriors::shipped();
        for (name, class) in all_classes(p) {
            for curve in [&class.wear.dry_slick, &class.wear.wet] {
                for (m, sd) in curve.mean.iter().zip(&curve.sd) {
                    let p99 = (m + 2.3263 * sd).exp();
                    assert!(p99 < 25.0, "{name}: p99 {p99:.1} %/lap in {curve:?}");
                }
            }
        }
    }

    #[test]
    fn class_names_match_by_prefix_and_fall_back_to_generic() {
        let mut p = ShippedPriors::shipped().clone();
        let custom = p.generic.clone();
        p.classes.insert("LMP2".into(), custom);
        let dry = Compound::from_name("Medium");
        let lmp2 = &p.classes["LMP2"].pace.dry_slick;
        // LMU's Imola class name
        assert!(std::ptr::eq(p.pace_curve("LMP2_ELMS", &dry), lmp2));
        // A class the file doesn't name
        assert!(std::ptr::eq(
            p.pace_curve("LMP3", &dry),
            &p.generic.pace.dry_slick
        ));
    }

    #[test]
    fn stop_model_prior_sds_are_finite_and_positive() {
        let p = ShippedPriors::shipped();
        assert!(p.stop_model.sd.iter().all(|&s| s.is_finite() && s > 0.0));
    }

    #[test]
    fn pit_prior_means_and_sds_are_finite_and_positive() {
        // The calibration weighs stops by these spreads and divides by the rates
        let pit = &ShippedPriors::shipped().pit;
        for v in [
            pit.lane_loss_s,
            pit.lane_loss_sd_s,
            pit.refuel_rate_l_per_s,
            pit.refuel_rate_sd_l_per_s,
            pit.energy_rate_pct_per_s,
            pit.tyre_change_s,
            pit.tyre_change_sd_s,
            pit.energy_tyre_change_s,
            pit.energy_tyre_change_sd_s,
        ] {
            assert!(v.is_finite() && v > 0.0, "{pit:?}");
        }
    }

    #[test]
    fn unseen_sim_and_class_names_use_universal_generic_prior() {
        let p = ShippedPriors::shipped();
        assert!(
            p.classes.is_empty(),
            "shipped priors should rely on universal generic curves instead of per-class duplicates"
        );
        let dry = Compound::from_name("Medium");
        for cls in ["LMGT3", "GTP", "GTR 3", "class 1703", "Innovative", "LMP2_ELMS"] {
            assert!(
                std::ptr::eq(p.pace_curve(cls, &dry), &p.generic.pace.dry_slick),
                "{cls} should resolve to universal generic pace curve"
            );
        }
        let age = &p.generic.age_slope.dry_slick;
        assert!(
            age.mean
                .iter()
                .all(|&m| m >= 1e-4 && (m - age.mean[0]).abs() < 1e-12),
            "generic dry_slick age_slope mean must be flat and >= 1e-4 across knots: {:?}",
            age.mean
        );
        let tightest = age
            .mean
            .iter()
            .zip(&age.sd)
            .map(|(m, s)| s / m)
            .fold(f64::INFINITY, f64::min);
        assert!(
            (tightest * age.mean[0] - age.sd[0]).abs() < 1e-12,
            "flat dry_slick mean must keep age_scale_sd * mean[0] == sd[0]"
        );
        assert!(std::ptr::eq(
            p.sim_pace_curve("unseen-sim", "GTP", &dry),
            &p.generic.pace.dry_slick
        ));
    }
}
