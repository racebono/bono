//! The offline priors shipped with Bono (`shipped_priors.json`): pace and tyre wear by compound
//! and wetness, fuel load, pit stop costs, the passing chance and the rival stop model. Stage 1's
//! fits are centred on them, so a weekend with no wet laps still knows that Wets beat slicks on a
//! wet track, and they give way as laps come in (`ENGINEER_V2_STRATEGY.md`, 1.3 and 2.3).
//!
//! The numbers are hand-seeded from the online Imola race until the offline fit over
//! `D:\LMUData` exists; the file's `source` says where each came from and which are guesses.

use super::Compound;
use serde::Deserialize;
use std::{collections::BTreeMap, sync::LazyLock};

/// The priors, read once from the file built into Bono. Immutable, so the one static is safe to
/// share between threads
static SHIPPED: LazyLock<ShippedPriors> = LazyLock::new(|| {
    // Pinned by the tests below, which read it
    serde_json::from_str(include_str!("shipped_priors.json"))
        .expect("the shipped strategy priors read")
});

#[derive(Clone, Debug, Deserialize)]
pub struct ShippedPriors {
    /// Where each number came from, for people reading the file
    pub source: Vec<String>,
    /// For a class with no entry of its own
    pub generic: ClassPriors,
    /// Keyed by the start of LMU's class name, so `LMP2` also covers `LMP2_ELMS`
    pub classes: BTreeMap<String, ClassPriors>,
    pub load: LoadCoeffPrior,
    pub pit: PitCostPrior,
    pub passing: PassingPrior,
    pub stop_model: StopModelPrior,
}

/// One class's pace and wear curves
#[derive(Clone, Debug, Deserialize)]
pub struct ClassPriors {
    /// Log lap-time offset from a dry slick on a dry track. Relative, so it transfers across
    /// classes
    pub pace: CompoundCurves,
    /// Wear of the most-worn tyre, in % per lap at tyre-wear multiplier 1
    pub wear: CompoundCurves,
}

/// Every non-wet compound (Soft, Medium, Hard, or a name we don't know) shares the dry-slick
/// curve; its spread covers the difference between them
#[derive(Clone, Debug, Deserialize)]
pub struct CompoundCurves {
    pub dry_slick: WetnessPriorCurve,
    pub wet: WetnessPriorCurve,
}

/// A prior mean and spread at each of `weather::STEPS`, linear between them
#[derive(Clone, Debug, Deserialize)]
pub struct WetnessPriorCurve {
    pub mean: [f64; 6],
    pub sd: [f64; 6],
}

/// Lap time per unit of load, as a log lap-time coefficient
#[derive(Clone, Debug, Deserialize)]
pub struct LoadCoeffPrior {
    pub per_litre: f64,
    pub per_energy_pct: f64,
    /// For either coefficient
    pub sd: f64,
}

/// What a stop costs before any of this track's or class's stops are seen
#[derive(Clone, Debug, Deserialize)]
pub struct PitCostPrior {
    /// Pit entry to exit, minus the time the lap would have taken there, minus time stationary
    pub lane_loss_s: f64,
    pub refuel_rate_l_per_s: f64,
    pub energy_rate_pct_per_s: f64,
    /// All four tyres
    pub tyre_change_s: f64,
    /// Tyres fitted once refuelling ends, else during it
    pub tyres_after_fuel: bool,
    /// Per damage level summed over the body damage zones
    pub repair_s_per_severity: f64,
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

/// The stop model's prior. Placeholder defaults with wide spreads until the offline fit exists;
/// the parameters are drawn independently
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

    /// The wear prior for `compound` in `class`, or the generic class's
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

    #[test]
    fn shipped_priors_extrapolate_wet_vs_slick_and_handle_unknown_compounds() {
        let p = ShippedPriors::shipped();
        let dry = Compound::from_name("Medium");
        let wet = Compound::from_name("Wet");
        let unknown_dry = Compound::from_name("Reifen Weich Localized");

        let dry_curve = p.pace_curve("LMP2", &dry);
        let wet_curve = p.pace_curve("LMP2", &wet);
        let unk_curve = p.pace_curve("UnknownClass", &unknown_dry);

        // Dry track (step 0): Slicks faster than Wets; wet track (step 3 = 0.40): Wets faster than Slicks
        assert!(dry_curve.mean[0] < wet_curve.mean[0]);
        assert!(wet_curve.mean[3] < dry_curve.mean[3]);
        // Wets on dry track wear faster than Slicks on dry track
        let wet_wear = p.wear_curve("LMP2", &wet);
        let dry_wear = p.wear_curve("LMP2", &dry);
        assert!(wet_wear.mean[0] > dry_wear.mean[0]);
        // Unknown localized dry compound maps to generic dry slick curve with finite positive SDs
        assert!(unk_curve.sd.iter().all(|&s| s.is_finite() && s > 0.0));
        assert!(unk_curve.mean[3] > unk_curve.mean[0]);
    }

    #[test]
    fn class_names_match_by_prefix_and_fall_back_to_generic() {
        let p = ShippedPriors::shipped();
        let dry = Compound::from_name("Medium");
        let lmp2 = &p.classes["LMP2"].pace.dry_slick;
        // LMU's Imola class name
        assert!(std::ptr::eq(p.pace_curve("LMP2_ELMS", &dry), lmp2));
        assert!(std::ptr::eq(
            p.pace_curve("GT3", &dry),
            &p.generic.pace.dry_slick
        ));
    }

    #[test]
    fn stop_model_prior_sds_are_finite_and_positive() {
        let p = ShippedPriors::shipped();
        assert!(p.stop_model.sd.iter().all(|&s| s.is_finite() && s > 0.0));
    }
}
