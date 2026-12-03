//! Engineer v2's weather model (`ENGINEER_V2_WEATHER.md`): the hidden water on the track behind
//! LMU's wetness steps, rain as steps between the plugin's levels driven by the forecast, the
//! scenarios the strategy search samples, and how surprising the live weather is.
//!
//! Plain Rust over data passed in: nothing here does I/O, starts threads or keeps globals.

// The derived thread and the strategy search will use the model; until they do, parts of it are
// only called by tests, or not yet at all
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

pub mod rain;
pub mod scenario;
pub mod surprise;
pub mod water;

/// The plugin's rain levels (its `rain` only ever takes these values)
pub const LEVELS: [f64; 6] = [0.0, 0.05, 0.15, 0.30, 0.50, 1.00];
/// LMU's wetness steps (`track_wetness_average` only ever takes these values)
pub const STEPS: [f64; 6] = [0.0, 0.05, 0.125, 0.4, 0.6, 1.0];

/// Every fitted number of the model, saved after each refit
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Fitted {
    pub water: WaterParams,
    pub rain: RainParams,
    pub spread: Spread,
    pub track_c: TrackTempFit,
    /// How many sessions the numbers were fitted on
    pub fitted_on: usize,
}

/// The water equation `dW/dt = c·r^p − b·(T/35)·(1 − e^(−max(T − Td, 0)/D))·W` and the wetness
/// step thresholds on W.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WaterParams {
    /// Inflow scale, per second at `raining` 1
    pub c: f64,
    /// Inflow exponent on `raining`
    pub p: f64,
    /// Drying rate per second on a 35 °C track far above the dew point
    pub b: f64,
    /// How close to the dew point (°C) the drying slows
    pub dew_d: f64,
    /// Rising thresholds: step `i` → `i + 1` when W reaches `up[i]` (`up[0]` is 1, the scale)
    pub up: [f64; 5],
    /// Falling thresholds: step `i + 1` → `i` when W drops below `down[i]` (≤ `up[i]`)
    pub down: [f64; 5],
    /// Starting water per unit of LMU's "wet at start" setting
    pub wet_start_scale: f64,
    /// Starting water of a session that loads in rain without a wet start
    pub load_rain_water: f64,
}

/// A rate `exp(a + b·chance)` per second
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct LogLinear {
    pub a: f64,
    pub b: f64,
}

impl LogLinear {
    pub fn rate(&self, chance: f64) -> f64 {
        (self.a + self.b * chance).exp()
    }
}

/// The rain step model: moves between [`LEVELS`] at rates set by the forecast stretch in force
/// at `t + lead`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RainParams {
    /// The lead is `min(lead_fraction × session length, lead_cap_s)`
    pub lead_fraction: f64,
    pub lead_cap_s: f64,
    /// 0 → 1
    pub on: LogLinear,
    /// 1 → 0
    pub off: LogLinear,
    /// k → k + 1 (k ≥ 1), only while k is below the sky's level
    pub up: LogLinear,
    /// k → k − 1 (k ≥ 2) while above the sky's level
    pub back: LogLinear,
    /// k → k − 1 (k ≥ 2) while at or below the sky's level
    pub down: LogLinear,
    /// The rain level each sky implies; index = sky 0..=10
    pub sky_level: [u8; 11],
    /// The typical continuous `raining` at each level
    pub level_raining: [f64; 6],
}

/// Log-sd of the lognormal multipliers each scenario draws
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Spread {
    pub inflow_sd: f64,
    pub drying_sd: f64,
    pub rain_sd: f64,
}

/// Track temperature before a session starts:
/// `intercept + per_air_c·air + rainy_sky (overcast or rain, sky ≥ 4) + night (at night)`
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TrackTempFit {
    pub intercept: f64,
    pub per_air_c: f64,
    pub rainy_sky: f64,
    pub night: f64,
}

/// One point of LMU's forecast
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ForecastPoint {
    /// Where in the session, 0–1
    pub fraction: f64,
    /// LMU's sky, 0–10 (5 and up rain)
    pub sky: i64,
    /// 0–1
    pub rain_chance: f64,
    pub air_c: f64,
    /// 0–1
    pub humidity: f64,
}

/// A session's forecast: its points cover the session, split halfway between them
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Forecast {
    /// The session's timed length the fractions are of
    pub length_s: f64,
    pub points: Vec<ForecastPoint>,
}

/// The spec's numbers, for tests across the model's modules
#[cfg(test)]
pub(crate) mod test_model {
    use super::*;

    pub fn water() -> WaterParams {
        WaterParams {
            c: 0.0639,
            p: 0.850,
            b: 0.00234,
            dew_d: 1.3,
            up: [1.0, 1.87, 3.34, 6.84, 13.06],
            down: [0.01, 0.31, 1.62, 6.84, 13.06],
            wet_start_scale: 0.229,
            load_rain_water: 0.283,
        }
    }

    /// The spec's numbers, with the spread measured so far and a rough track temperature fit
    pub fn fitted() -> Fitted {
        Fitted {
            water: water(),
            rain: rain(),
            spread: Spread {
                inflow_sd: 0.5,
                drying_sd: 0.7,
                rain_sd: 0.75,
            },
            track_c: TrackTempFit {
                intercept: 25.0,
                per_air_c: 0.75,
                rainy_sky: -18.0,
                night: -25.0,
            },
            fitted_on: 36,
        }
    }

    /// The same chance and sky at the five points LMU gives, with 20 °C air at 55% humidity
    pub fn flat_forecast(chance: f64, sky: i64, length_s: f64) -> Forecast {
        Forecast {
            length_s,
            points: [0.0, 0.25, 0.5, 0.75, 1.0]
                .map(|fraction| ForecastPoint {
                    fraction,
                    sky,
                    rain_chance: chance,
                    air_c: 20.0,
                    humidity: 0.55,
                })
                .to_vec(),
        }
    }

    /// The rates fitted in `rain_model.py`'s capped-lead fit, with the seed sky levels
    pub fn rain() -> RainParams {
        RainParams {
            lead_fraction: 0.30,
            lead_cap_s: 1500.0,
            on: LogLinear { a: -9.43, b: 5.69 },
            off: LogLinear { a: -5.60, b: -2.46 },
            up: LogLinear { a: -6.14, b: 0.197 },
            back: LogLinear { a: -5.79, b: 0.863 },
            down: LogLinear { a: -4.54, b: -4.86 },
            sky_level: [0, 0, 0, 0, 0, 1, 2, 2, 3, 4, 5],
            level_raining: [0.0, 0.06, 0.16, 0.30, 0.50, 0.68],
        }
    }
}
