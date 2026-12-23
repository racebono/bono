//! The tables the model's `sql` reads besides the plugin's own: laps, corner passes and the current
//! state of every car, with the recording's traps already handled (session boundaries, wear
//! direction, Kelvin temperatures, lap distances jumping back).
//!
//! They live in an in-memory database with the recording attached read-only under it, on one
//! connection owned by a background thread, so the app's UI never waits for any of this and the
//! model's query can join both. The thread follows the recording's new rows: `lap_stats`,
//! `lap_wheel_stats`, `lap_sector_stats`, `corner_passes` and `corner_pass_wheels` are updated as
//! they arrive, a corner pass as soon as the car leaves the corner. The `*_now` tables are only worth anything when
//! they're read, so they're written just before each query.

use super::pulse::{FlyingLap, PulseWatch, pulse_sample};
use super::*;
use crate::engineer::{
    analyst::{brief::BriefSnapshot, digest::RivalDigestLine},
    scheduler::{self, TrackWindows},
    weather::{
        LEVELS, STEPS, history,
        live::{LiveWeather, SessionRow},
    },
};
use bono_sim::sql::{Epoch, active_epoch};
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    params_from_iter,
    types::ValueRef,
};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
    sync::mpsc::{self, RecvTimeoutError},
};

mod feed;
#[cfg(test)]
pub(crate) use feed::replay;

pub(crate) use feed::{call_boxes_now, call_text, custom_plan_text};

/// How often the thread looks for new rows
const TICK: Duration = Duration::from_millis(100);
/// How often the thread publishes its progress for the scheduled requests
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// A condition still running after this is stopped, and one that finishes after it anyway counts
/// as failed too: the thread checks every condition with every progress snapshot, so a slow one
/// would hold up the model's queries
const CONDITION_TIME: Duration = Duration::from_millis(50);
/// How long a progress snapshot spends checking conditions, all of them together. The ones it
/// doesn't reach keep their last result and go first next time.
const CONDITION_BUDGET: Duration = Duration::from_millis(300);
/// How often the thread tries again while the recording can't be opened
const RETRY_OPEN: Duration = Duration::from_secs(1);
/// How often the track description is looked at again
const LAYOUT_CHECK: Duration = Duration::from_secs(2);
/// The most rows of a table read at a time: a query waits for no more than this, and the read
/// snapshot on the recording is released between chunks so WAL checkpoints aren't held up
const CHUNK: i64 = 5_000;
/// How long a query waits for the tables to catch up with the recording. Past it, it's answered
/// with what's there and `race_state.derived_catching_up` says so
const CATCH_UP: Duration = Duration::from_secs(3);
/// Bound a model query's strings, blobs and rows inside SQLite, before result formatting.
const SQL_MAX_VALUE_BYTES: i32 = 1024 * 1024;
/// An official lap time belongs to the lap that ended this close to its scoring row
const OFFICIAL_MATCH: f64 = 3.0;
/// The longest race clock taken as one; anything past this is a bad input, not a race.
const MAX_RACE_TIME_LEFT: f64 = 48.0 * 3600.0;
/// Passes with fewer samples than this are marked as low precision
const FEW_SAMPLES: usize = 5;
/// Metres past a corner's exit searched for the throttle coming back
pub(super) const THROTTLE_SEARCH: f64 = 300.0;
/// A lap distance this far ahead of the car's last one, as a share of the lap, isn't believed:
/// the first rows of a lap can still carry the old lap's distance
pub(super) const IMPOSSIBLE_JUMP: f64 = 0.5;
/// Where a lap's first believable distance can be at most, as a share of the lap: past it, it's the
/// old lap's, or a car waiting just short of the line
const FIRST_DISTANCE: f64 = 0.9;
/// How far from the line a lap's rows must start to have seen all of it, as a share of its rows'
/// furthest distance
const SEEN_FROM_THE_START: f64 = 0.05;
/// A lap with more of it than this unseen, as a share of the lap, isn't relied on
pub(super) const WIDEST_GAP: f64 = 0.05;
/// Seconds a row can be before its lap's start and still be the lap's: starts are rounded
const LAP_START_SLACK: f64 = 0.01;
/// Longer than this after the timer started before reaching the line is a real approach: the
/// first rows of a lap can carry the old lap's distance, even several of them advancing, but not
/// for this long. A shorter approach can't be told from them and is taken for an ordinary lap
/// (its time that much long).
const LINE_APPROACH_SECONDS: f64 = 1.0;
/// Allow clock rounding and a delayed first telemetry frame when deciding whether the start
/// was observed. A recording joined later must retain its partial corner evidence.
const START_OBSERVED_SECONDS: f64 = 0.1;
/// Gap ahead (s) below which a corner sample counts toward `corner_passes.traffic_share`
const CORNER_TRAFFIC_S: f64 = 1.5;
/// Gap ahead (s) below which `corner_passes.traffic_class` is looked up (via `car_ahead_id` or,
/// on LMU, one read-only scan of other cars' `Trail`s)
const TRAFFIC_CLASS_GAP_S: f64 = 2.0;
/// Maximum allowed discrepancy (s) between LMU's `gap_to_car_ahead` and a moving `Trail`'s gap
/// ahead when matching a car's class (prevents matching a car far ahead when dodging a spun car)
const LMU_TRAIL_MATCH_TOL_S: f64 = 1.0;
/// Distance (m) within which two cars side-by-side can match when `gap_to_car_ahead` is nearly 0
const SIDE_BY_SIDE_M: f64 = 12.0;
/// Maximum gap (s) searched backward on a car's `Trail` for the RaceRoom `gap_to_car_ahead` fallback
const TRAIL_FALLBACK_MAX_GAP_S: f64 = 15.0;
/// Share of a lap's non-pit corner samples behind a same-class car (< 1 s) that sets `same_class_close`
const SAME_CLASS_CLOSE_SHARE: f64 = 0.20;
/// Minimum relative median pace difference (1.5%) between two named classes to treat one as faster
const CLASS_PACE_RATIO: f64 = 0.985;

pub(super) const TABLES: &str = "
CREATE TABLE lap_stats (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, stint_id INTEGER, stint_boundary INTEGER,
    first_id INTEGER, last_id INTEGER, start_s REAL,
    time_s REAL, official_time_s REAL, top_speed_kmh REAL,
    complete INTEGER, invalid INTEGER, pit INTEGER, refuelled INTEGER, contact INTEGER,
    green INTEGER, track_limit_steps INTEGER,
    fuel_start_l REAL, fuel_end_l REAL, fuel_used_l REAL,
    energy_start_pct REAL, energy_end_pct REAL, energy_used_pct REAL,
    gap_ahead_end_s REAL, gap_behind_end_s REAL,
    min_gap_ahead_s REAL, close_ahead_share REAL,
    slower_cars_lapped INTEGER, faster_cars_passed_by INTEGER, same_class_close INTEGER,
    wetness_avg_pct REAL, rain_avg_pct REAL, front_compound TEXT, rear_compound TEXT,
    PRIMARY KEY (vehicle_id, lap)
) WITHOUT ROWID;
CREATE TABLE lap_wheel_stats (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, wheel INTEGER NOT NULL, wheel_name TEXT,
    life_start_pct REAL, life_end_pct REAL,
    surface_avg_c REAL, surface_peak_c REAL, inner_avg_c REAL, middle_avg_c REAL, outer_avg_c REAL,
    carcass_avg_c REAL, optimal_c REAL, pressure_avg_kpa REAL, brake_avg_c REAL, brake_peak_c REAL,
    grip_force_avg_n REAL,
    PRIMARY KEY (vehicle_id, lap, wheel)
) WITHOUT ROWID;
CREATE TABLE lap_sector_stats (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, sector INTEGER NOT NULL, time_s REAL,
    PRIMARY KEY (vehicle_id, lap, sector)
) WITHOUT ROWID;
CREATE TABLE corner_passes (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, turn_index INTEGER NOT NULL,
    stint_id INTEGER, stint_boundary INTEGER, turn_name TEXT, direction TEXT, scale INTEGER,
    first_id INTEGER, last_id INTEGER, entered_at_s REAL, exited_at_s REAL,
    boundary_m REAL, start_m REAL, apex_m REAL, end_m REAL, next_boundary_m REAL,
    entry_s REAL, apex_to_end_s REAL, straight_s REAL, total_s REAL,
    brake_m_before_apex REAL, min_speed_kmh REAL, min_speed_at_m REAL, exit_speed_kmh REAL,
    throttle_on_m_after_apex REAL, gear_at_min INTEGER,
    braking_source TEXT, sample_count INTEGER, low_precision INTEGER,
    lap_invalid INTEGER, in_pit INTEGER, contact INTEGER,
    min_gap_ahead_s REAL, traffic_share REAL, traffic_class TEXT,
    PRIMARY KEY (vehicle_id, lap, turn_index)
) WITHOUT ROWID;
CREATE TABLE corner_pass_wheels (
    vehicle_id INTEGER NOT NULL, lap INTEGER NOT NULL, turn_index INTEGER NOT NULL,
    wheel INTEGER NOT NULL,
    surface_rise_c REAL, surface_rise_braking_c REAL, surface_rise_off_throttle_c REAL,
    surface_rise_full_throttle_c REAL, surface_end_c REAL,
    brake_rise_c REAL, brake_rise_braking_c REAL, brake_rise_off_throttle_c REAL,
    brake_rise_full_throttle_c REAL, brake_end_c REAL,
    PRIMARY KEY (vehicle_id, lap, turn_index, wheel)
) WITHOUT ROWID;
CREATE TABLE race_state (
    session_type TEXT, session_number INTEGER, phase TEXT, track TEXT, track_length_m REAL,
    max_laps INTEGER, session_time_s REAL, time_left_s REAL, leader_laps_completed INTEGER,
    player_vehicle_id INTEGER, session_first_id INTEGER, latest_telemetry_id INTEGER,
    data_age_s REAL, is_stale INTEGER, corner_source TEXT, derived_catching_up INTEGER,
    full_course_yellow TEXT, local_yellow INTEGER, sector_count INTEGER, start_light INTEGER,
    air_c REAL, track_c REAL, rain_pct REAL,
    wetness_avg_pct REAL, wetness_min_pct REAL, wetness_max_pct REAL, grip_level INTEGER,
    cloudiness_pct REAL, wind_speed_kmh REAL,
    pit_window_status TEXT, pit_window_start_lap REAL, pit_window_end_lap REAL,
    pit_window_opens_in_s REAL, pit_window_closes_in_s REAL, pit_speed_limit_kmh REAL,
    track_limit_steps_per_penalty INTEGER, track_limit_steps_per_point INTEGER,
    max_incident_points REAL, setup_file TEXT, setup_modified INTEGER, setup_as_of_lap INTEGER
);
CREATE TABLE cars_now (
    vehicle_id INTEGER PRIMARY KEY, is_player INTEGER, current_stint_id INTEGER, team TEXT,
    car_number TEXT,
    vehicle TEXT, vehicle_class TEXT, telemetry_id INTEGER, sample_age_s REAL,
    position INTEGER, class_position INTEGER, position_estimated INTEGER,
    qualifying_position INTEGER, place_ahead_vehicle_id INTEGER, place_behind_vehicle_id INTEGER,
    lap INTEGER, laps_completed INTEGER, sector INTEGER, lap_distance_m REAL, lap_elapsed_s REAL,
    laps_behind_leader INTEGER, laps_behind_next INTEGER,
    gap_place_ahead_s REAL, gap_place_behind_s REAL, gap_car_ahead_s REAL, gap_car_behind_s REAL,
    time_behind_leader_s REAL, time_behind_next_s REAL,
    ahead_of_player_m REAL, right_of_player_m REAL,
    race_gap_to_player_s REAL, race_laps_to_player INTEGER, track_gap_to_player_s REAL,
    last_lap_s REAL, best_lap_s REAL, delta_best_s REAL, lap_invalidated INTEGER,
    speed_kmh REAL, gear INTEGER, fuel_l REAL, fuel_fraction REAL, energy_left_pct REAL,
    battery_pct REAL, front_compound TEXT, rear_compound TEXT,
    water_c REAL, oil_c REAL, engine_overheating INTEGER,
    tc INTEGER, tc_slip INTEGER, tc_cut INTEGER, abs INTEGER, engine_map INTEGER,
    front_brake_bias_pct REAL, brake_migration INTEGER, front_arb INTEGER, rear_arb INTEGER,
    limiter_on INTEGER,
    engine_damage REAL, transmission_damage REAL, aero_damage REAL, suspension_damage REAL,
    parts_detached INTEGER, body_damage TEXT, last_impact_ago_s REAL, last_impact_magnitude REAL,
    in_pit_lane INTEGER, in_pits INTEGER, in_garage INTEGER, pit_state TEXT, pit_stops INTEGER,
    scheduled_pit_stops INTEGER, pit_services_selected TEXT, pit_services_active TEXT,
    pit_min_duration_left_s REAL,
    flag TEXT, under_yellow INTEGER, finish_status TEXT, penalties INTEGER, penalty_type TEXT,
    penalty_reason TEXT, track_limit_steps INTEGER, track_limit_points_left INTEGER,
    incident_points REAL
);
CREATE TABLE wheels_now (
    vehicle_id INTEGER NOT NULL, wheel INTEGER NOT NULL, wheel_name TEXT,
    life_left_pct REAL, stint_wear_pct_per_lap REAL, compound, flat INTEGER, detached INTEGER,
    surface_inner_c REAL, surface_middle_c REAL, surface_outer_c REAL, core_c REAL, carcass_c REAL,
    reading_age_s REAL, optimal_c REAL, surface_vs_optimal_c REAL,
    pressure_kpa REAL, cold_pressure_kpa REAL, brake_c REAL, brake_optimal_c REAL, surface_type INTEGER,
    sliding_fraction REAL,
    PRIMARY KEY (vehicle_id, wheel)
) WITHOUT ROWID;
CREATE TABLE sectors_now (
    vehicle_id INTEGER NOT NULL, sector INTEGER NOT NULL,
    last_lap_s REAL, best_lap_s REAL, best_s REAL, current_lap_s REAL,
    PRIMARY KEY (vehicle_id, sector)
) WITHOUT ROWID;
CREATE TABLE drivers_now (
    driver_id INTEGER PRIMARY KEY, vehicle_id INTEGER, name TEXT,
    first_seen_s REAL, last_seen_s REAL
);
CREATE TABLE stints (
    stint_id INTEGER PRIMARY KEY, vehicle_id INTEGER NOT NULL, stint_number INTEGER NOT NULL,
    driver_id INTEGER, start_reason TEXT, start_from_s REAL, start_to_s REAL,
    start_standing_id INTEGER, start_lap INTEGER, end_lap INTEGER, laps_complete INTEGER,
    baseline_laps INTEGER, baseline_source TEXT, baseline_session TEXT, avg_lap_s REAL,
    pace_trend_s_per_lap REAL,
    fuel_per_lap_l REAL, energy_per_lap_pct REAL, calculated_at_s REAL, lap_fraction REAL,
    fuel_l REAL, fuel_laps_left REAL, fuel_runs_out_lap REAL, tank_capacity_l REAL,
    energy_left_pct REAL, energy_laps_left REAL, energy_runs_out_lap REAL,
    game_fuel_per_lap_l REAL, game_energy_per_lap_pct REAL,
    limited_by TEXT, laps_left REAL, last_full_lap INTEGER, laps_needed REAL,
    laps_needed_source TEXT, margin_laps REAL, save_pct_needed REAL,
    stops_needed INTEGER, fuel_to_finish_l REAL, fuel_deficit_l REAL,
    energy_to_finish_pct REAL, energy_deficit_pct REAL
);
CREATE TABLE forecast_now (
    session_type TEXT, is_current_session INTEGER, session_fraction REAL, minutes_from_now REAL,
    part_of_session TEXT, sky TEXT, sky_text TEXT, rain_chance_pct REAL, air_c REAL,
    humidity_pct REAL, wind_speed_kmh REAL, wind_direction TEXT
);
CREATE TABLE sessions_now (
    session_type TEXT, session_number INTEGER, name TEXT, status TEXT, length_min REAL,
    length_laps INTEGER, finish TEXT, time_left_min REAL, skipped INTEGER, start_time_of_day TEXT,
    track_rubber TEXT, compound_change_required INTEGER, expected_laps REAL, pace_s REAL,
    fuel_per_lap_l REAL, energy_per_lap_pct REAL, fuel_to_finish_l REAL, energy_to_finish_pct REAL,
    tank_capacity_l REAL, stops_needed INTEGER, plan_source TEXT
);
CREATE TABLE rules_now (name TEXT, session_type TEXT, value TEXT);
CREATE TABLE weather_now (
    rain_level REAL, raining REAL, water REAL, wetness_step_pct REAL, track_c REAL,
    dew_point_c REAL, forecast_score REAL, plan_score REAL, label TEXT, computed_at REAL,
    rain_in_10_min_pct REAL, rain_in_30_min_pct REAL, dry_in_30_min_pct REAL,
    median_wetness_in_30_min_pct REAL
);
CREATE TABLE earlier_laps (
    session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
    time_s REAL, complete INTEGER, green INTEGER, invalid INTEGER, pit INTEGER, fuel_used_l REAL,
    energy_used_pct REAL, wetness_avg_pct REAL, track_c REAL, compound TEXT
);
CREATE TABLE earlier_lap_wheel_stats (
    session_type TEXT, session_number INTEGER, this_session INTEGER, car TEXT, lap INTEGER,
    wheel INTEGER, wheel_name TEXT, life_start_pct REAL, life_end_pct REAL,
    surface_avg_c REAL, surface_peak_c REAL, inner_avg_c REAL, middle_avg_c REAL, outer_avg_c REAL,
    carcass_avg_c REAL, optimal_c REAL, pressure_avg_kpa REAL, brake_avg_c REAL, brake_peak_c REAL,
    grip_force_avg_n REAL
);
CREATE TABLE setup_now (
    name TEXT PRIMARY KEY, value TEXT, step INTEGER, min_step INTEGER, max_step INTEGER,
    saved_value TEXT, changed_lap INTEGER
);
CREATE TABLE setup_changes (
    name TEXT NOT NULL, lap INTEGER, this_session INTEGER, stint_id INTEGER, old_value TEXT,
    new_value TEXT,
    source TEXT, session_time_s REAL
);
CREATE TABLE brief_now (
    as_of_lap INTEGER, as_of_session_time_s REAL, wake_trigger TEXT, posture TEXT, stale INTEGER,
    brief_text TEXT
);
CREATE TABLE strategy_now (
    kind TEXT, rank INTEGER, subject TEXT, vehicle_id INTEGER, summary TEXT, at_s REAL,
    use_per_lap REAL, use_unit TEXT, laps_to_floor REAL, residual_s REAL, damage_s REAL,
    lane_loss_s REAL, lap_s REAL, lap_sd_s REAL,
    position REAL, position_p10 REAL, position_p90 REAL, time_s REAL, dry_pct REAL,
    lead_position REAL, lead_position_err REAL, lead_s REAL, lead_err_s REAL, held_for INTEGER,
    stop_lap INTEGER, stop_lap_p10 INTEGER, stop_lap_p90 INTEGER, stop_pct REAL,
    stop_compound TEXT, surprise_pct REAL
);
";

const STREAM_TABLES: [&str; 5] = [
    "lap_stats",
    "lap_wheel_stats",
    "lap_sector_stats",
    "corner_passes",
    "corner_pass_wheels",
];
/// The columns `earlier_lap_wheel_stats` has of `lap_wheel_stats`, as one wheel's row has them
const WHEEL_STATS_COLUMNS: [&str; 15] = [
    "wheel",
    "wheel_name",
    "life_start_pct",
    "life_end_pct",
    "surface_avg_c",
    "surface_peak_c",
    "inner_avg_c",
    "middle_avg_c",
    "outer_avg_c",
    "carcass_avg_c",
    "optimal_c",
    "pressure_avg_kpa",
    "brake_avg_c",
    "brake_peak_c",
    "grip_force_avg_n",
];
const NOW_TABLES: [&str; 15] = [
    "race_state",
    "cars_now",
    "drivers_now",
    "stints",
    "wheels_now",
    "sectors_now",
    "forecast_now",
    "sessions_now",
    "rules_now",
    "weather_now",
    "earlier_laps",
    "earlier_lap_wheel_stats",
    "setup_now",
    "setup_changes",
    "strategy_now",
];
/// Rewritten on every refresh; the remaining four (`setup_*`, `earlier_*`) are dirty-gated.
const VOLATILE_NOW_TABLES: [&str; 11] = [
    "race_state",
    "cars_now",
    "drivers_now",
    "stints",
    "wheels_now",
    "sectors_now",
    "forecast_now",
    "sessions_now",
    "rules_now",
    "weather_now",
    "strategy_now",
];

type Columns = Vec<(&'static str, Value)>;
/// Every car's stints, by car
type CarStints = BTreeMap<i64, Vec<Segment>>;

fn real(v: Option<f64>) -> Value {
    v.filter(|v| v.is_finite()).map_or(Value::Null, Value::Real)
}

fn integer(v: Option<i64>) -> Value {
    v.map_or(Value::Null, Value::Integer)
}

fn flag(v: bool) -> Value {
    Value::Integer(i64::from(v))
}

fn text_or_null(v: Option<&str>) -> Value {
    v.map_or(Value::Null, |v| Value::Text(v.to_owned()))
}

fn copy(row: &Row, name: &str) -> Value {
    row.value(name).cloned().unwrap_or(Value::Null)
}

fn km_h(v: Option<f64>) -> Option<f64> {
    v.map(|v| v * 3.6)
}

fn percent(v: Option<f64>) -> Option<f64> {
    v.map(|v| v * 100.0)
}

/// A virtual energy reading as a percentage, when the simulator reports a fraction.
fn energy_percent(v: Option<f64>) -> Option<f64> {
    v.filter(|v| *v <= 1.0).map(|v| v * 100.0)
}

/// A value's average over `start` to `end`, from `changes`: (session time, value) at each change,
/// oldest first. Each value counts for as long as it held within the span, the one in force at
/// `start` from `start`; NULL counts for nothing. None if no value covers any of it.
fn time_weighted(changes: &[(f64, Option<f64>)], start: f64, end: f64) -> Option<f64> {
    // The one in force at the start on
    let from = changes
        .partition_point(|(t, _)| *t <= start)
        .saturating_sub(1);
    let (mut sum, mut weight) = (0.0, 0.0);
    for (k, (t, value)) in changes.iter().enumerate().skip(from) {
        if *t >= end {
            break;
        }
        let until = changes.get(k + 1).map_or(end, |(next, _)| next.min(end));
        let held = until - t.max(start);
        if let Some(value) = value
            && held > 0.0
        {
            sum += value * held;
            weight += held;
        }
    }
    (weight > 0.0).then(|| sum / weight)
}

/// The steps the water's wetness (0 to 1) is kept at in `Stream::water_wetness`: a hundredth of a
/// percent, so a series a session long stays short while the water rises row by row
const WATER_WETNESS_RESOLUTION: f64 = 1e-4;

/// Appends `(t, value)` to a non-decreasing `(session_time, value)` series, keeping timestamps
/// strictly increasing and skipping consecutive duplicate values. Returns whether the series changed.
fn push_series(series: &mut Vec<(f64, Option<f64>)>, t: f64, value: Option<f64>) -> bool {
    match series.last_mut() {
        Some((last_t, last_v)) if *last_t == t => {
            if *last_v == value {
                false
            } else {
                *last_v = value;
                true
            }
        }
        Some((_, last_v)) if *last_v == value => false,
        _ => {
            series.push((t, value));
            true
        }
    }
}

/// Combines front and rear compound names: a single name when they match (or only one is known),
/// `front/rear` when mixed.
pub(super) fn compound_label(front: Option<&str>, rear: Option<&str>) -> Option<String> {
    match (front, rear) {
        (Some(front), Some(rear)) if front != rear => Some(format!("{front}/{rear}")),
        (Some(front), _) => Some(front.to_owned()),
        (None, Some(rear)) => Some(rear.to_owned()),
        (None, None) => None,
    }
}

/// The tyres a lap was driven on as it ended: tyres fitted as it ends are the next lap's.
/// Without an end time, the latest known; nothing known before the end is NULL.
fn lap_tyres<'a>(series: &'a [Fitted], end: Option<f64>) -> (Option<&'a str>, Option<&'a str>) {
    let tyres = end.map_or(series.last(), |end| {
        series.iter().rev().find(|(t, ..)| *t < end)
    });
    (
        tyres.and_then(|(_, front, _)| front.as_deref()),
        tyres.and_then(|(.., rear)| rear.as_deref()),
    )
}

/// Some simulators report Kelvin
fn celsius(v: Option<f64>) -> Option<f64> {
    v.filter(|v| *v != 0.0)
        .map(|v| if v > 200.0 { v - 273.15 } else { v })
}

fn insert(conn: &Connection, table: &str, columns: Columns) -> rusqlite::Result<()> {
    let names = columns
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let marks = vec!["?"; columns.len()].join(", ");
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO {table} ({names}) VALUES ({marks})"
    ))?
    .execute(params_from_iter(columns.into_iter().map(|(_, v)| v)))?;
    Ok(())
}

/// The analyst's latest brief, as its one row in `brief_now`
#[derive(Clone, Debug, PartialEq)]
pub struct BriefRow {
    pub as_of_lap: i64,
    pub as_of_session_time_s: f64,
    /// What woke the analyst (e.g. `full_course_yellow`)
    pub trigger: String,
    pub posture: String,
    pub stale: bool,
    /// The brief as the answer path reads it ([`BriefSnapshot::render_text`])
    pub brief_text: String,
}

impl BriefRow {
    pub fn new(snapshot: &BriefSnapshot, stale: bool) -> Self {
        Self {
            as_of_lap: snapshot.baseline.lap.into(),
            as_of_session_time_s: snapshot.as_of_session_time_s,
            trigger: snapshot.trigger.clone(),
            posture: snapshot.brief.posture.as_str().into(),
            stale,
            brief_text: snapshot.render_text(stale),
        }
    }
}

/// Puts `row` in `brief_now` in place of the brief there, or empties it
fn set_brief(conn: &Connection, row: Option<BriefRow>) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    conn.execute("DELETE FROM brief_now", [])?;
    if let Some(row) = row {
        insert(
            conn,
            "brief_now",
            vec![
                ("as_of_lap", Value::Integer(row.as_of_lap)),
                ("as_of_session_time_s", real(Some(row.as_of_session_time_s))),
                ("wake_trigger", Value::Text(row.trigger)),
                ("posture", Value::Text(row.posture)),
                ("stale", flag(row.stale)),
                ("brief_text", Value::Text(row.brief_text)),
            ],
        )?;
    }
    tx.commit()
}

/// The player's race now, for the race analyst's wake gate: none before the player's car, its
/// lap and the session time are in the tables of how things are now
fn race_now(conn: &Connection) -> rusqlite::Result<Option<RaceNow>> {
    let Some(r) = row(
        conn,
        "SELECT r.session_time_s, r.phase, \
         COALESCE(r.full_course_yellow, 'none') <> 'none' OR r.phase = 'full_course_yellow' \
         AS under_fcy, r.pit_window_status = 'open' AS in_pit_window, c.lap, c.pit_stops, \
         c.penalties, c.track_limit_points_left, c.engine_overheating, c.parts_detached, \
         MAX(COALESCE(c.engine_damage, 0), COALESCE(c.transmission_damage, 0), \
         COALESCE(c.aero_damage, 0), COALESCE(c.suspension_damage, 0)) AS max_damage, \
         c.body_damage, EXISTS (SELECT 1 FROM wheels_now w WHERE w.vehicle_id = c.vehicle_id \
         AND (w.flat OR w.detached)) AS tire_flat_or_detached \
         FROM race_state r JOIN cars_now c ON c.is_player = 1",
        [],
    )?
    else {
        return Ok(None);
    };
    let count = |name| r.i(name).and_then(|n| u32::try_from(n).ok());
    let (Some(session_time_s), Some(lap)) = (r.f("session_time_s"), count("lap")) else {
        return Ok(None);
    };
    Ok(Some(RaceNow {
        session_time_s,
        lap,
        phase: r.text("phase").map(str::to_owned),
        under_fcy: r.b("under_fcy"),
        max_damage: r.f("max_damage").unwrap_or(0.0),
        body_damage: body_severity(r.text("body_damage")),
        parts_detached: r.b("parts_detached"),
        tire_flat_or_detached: r.b("tire_flat_or_detached"),
        engine_overheating: r.b("engine_overheating"),
        penalties: count("penalties").unwrap_or(0),
        track_limit_points_left: count("track_limit_points_left"),
        in_pit_window: r.b("in_pit_window"),
        pit_stops: count("pit_stops").unwrap_or(0),
    }))
}

/// Bodywork damage summed over the zones `cars_now.body_damage` names (`front 2, rear 1`): 0 for
/// `none`, or when it isn't known
pub(super) fn body_severity(zones: Option<&str>) -> u32 {
    (zones.into_iter().flat_map(|zones| zones.split(", ")))
        .filter_map(|zone| zone.rsplit_once(' ')?.1.parse::<u32>().ok())
        .sum()
}

/// The race as the analyst's digest reads it, from the tables of how things are now
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnalystRace {
    pub track: String,
    /// The player's lap
    pub lap: u32,
    pub sector: u8,
    pub class_pos: u32,
    /// e.g. `72:10 left, 14 laps left`
    pub time_or_laps_left: String,
    /// `weather_now`'s row; none until the water is followed
    pub weather: Option<String>,
    /// The event's tyre rules, if it has any
    pub tyre_rules: Option<String>,
    /// `strategy_now`'s rows in words, a line each: none before the strategy engine has any
    pub strategy: Option<String>,
    /// The other cars of the player's class
    pub rivals: Vec<RivalDigestLine>,
    /// What to leave the box with to reach the flag, boxing at the end of this lap
    pub to_finish: ToFinish,
}

/// What to leave the box with to reach the flag when boxing at the end of this lap, at today's
/// use: fuel in an LMU car without virtual energy, energy in one with it. Each `None` until the
/// player's stint knows its use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ToFinish {
    pub fuel_l: Option<LeaveLevel>,
    pub energy_pct: Option<LeaveLevel>,
}

/// A level to leave the box with, and what a lap uses of it
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LeaveLevel {
    /// Capped at the tank, or 100%: more than a full tank can't be taken
    pub leave: f64,
    pub per_lap: f64,
}

/// Laps of use a stop to the flag leaves the box with beyond what reaching it takes: the use a lap
/// drifts over a stint, and a fill that only just reaches the flag leaves nothing for it
const TO_FINISH_MARGIN_LAPS: f64 = 1.0;

/// The level to leave the box with when boxing at the end of this lap, `done` (0-1) of it run:
/// what reaching the flag takes from now (`need`), less the rest of this lap, and
/// [`TO_FINISH_MARGIN_LAPS`] more when there's any left to run, at most `cap`
fn leave_to_finish(need: f64, per_lap: f64, done: f64, cap: f64) -> f64 {
    let rest = 1.0 - done.clamp(0.0, 1.0);
    let remaining = need - rest * per_lap;
    // On the last lap the two cancel out but for rounding
    let margin = if remaining > 1e-6 * per_lap {
        TO_FINISH_MARGIN_LAPS * per_lap
    } else {
        0.0
    };
    (remaining + margin).clamp(0.0, cap)
}

/// [`ToFinish`] from the player's current stint
fn to_finish(conn: &Connection) -> rusqlite::Result<ToFinish> {
    let Some(s) = row(
        conn,
        "SELECT s.* FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id \
         WHERE c.is_player = 1",
        [],
    )?
    else {
        return Ok(ToFinish::default());
    };
    let done = s.f("lap_fraction").unwrap_or(0.0);
    let level = |need: &str, per_lap: &str, cap: f64| {
        let (need, per_lap) = (s.f(need)?, s.f(per_lap)?);
        (need.is_finite() && per_lap.is_finite() && per_lap > 0.0).then(|| LeaveLevel {
            leave: leave_to_finish(need, per_lap, done, cap),
            per_lap,
        })
    };
    let tank = s.f("tank_capacity_l").filter(|tank| *tank > 0.0);
    Ok(ToFinish {
        fuel_l: level("fuel_to_finish_l", "fuel_per_lap_l", tank.unwrap_or(f64::INFINITY)),
        energy_pct: level("energy_to_finish_pct", "energy_per_lap_pct", 100.0),
    })
}

/// The most laps a race counts as having: LMU gives timed races a huge lap limit
pub(super) const MAX_RACE_LAPS: i64 = 10_000;

/// The race for the analyst's digest
fn analyst_race(conn: &Connection) -> anyhow::Result<AnalystRace> {
    let me = row(
        conn,
        "SELECT r.track, r.time_left_s, r.max_laps, r.leader_laps_completed, c.lap, c.sector, \
         c.class_position, c.vehicle_class \
         FROM race_state r JOIN cars_now c ON c.is_player = 1",
        [],
    )?
    .context("the player's car isn't in the session yet")?;
    let mut left = Vec::new();
    if let Some(time) = me.f("time_left_s").filter(|time| *time > 0.0) {
        left.push(format!("{} left", clock(time)));
    }
    if let (Some(max), Some(done)) = (me.i("max_laps"), me.i("leader_laps_completed"))
        && (1..MAX_RACE_LAPS).contains(&max)
    {
        left.push(format!("{} laps left", (max - done).max(0)));
    }
    let count = |r: &Row, name| r.i(name).and_then(|n| u32::try_from(n).ok());

    let weather_columns = [
        "label",
        "rain_level",
        "raining",
        "wetness_step_pct",
        "track_c",
        "rain_in_10_min_pct",
        "rain_in_30_min_pct",
        "dry_in_30_min_pct",
        "median_wetness_in_30_min_pct",
        "forecast_score",
        "plan_score",
    ];
    let weather = row(
        conn,
        &format!("SELECT {} FROM weather_now", weather_columns.join(", ")),
        [],
    )?
    .map(|w| {
        (weather_columns.iter())
            .filter_map(|name| match w.value(name)? {
                Value::Text(text) => Some(format!("{name} {text}")),
                Value::Real(x) => Some(format!("{name} {}", real_text(*x))),
                Value::Integer(n) => Some(format!("{name} {n}")),
                Value::Null | Value::Blob(_) => None,
            })
            .collect::<Vec<_>>()
            .join(", ")
    });

    let tyre_rules = rows(
        conn,
        "SELECT name, session_type, value FROM rules_now \
         WHERE name LIKE '%tire%' OR name LIKE '%tyre%'",
        [],
    )?
    .iter()
    .map(|r| {
        let session = r.text("session_type").unwrap_or("every session");
        let value = r.text("value").unwrap_or("?");
        format!("{} {value} ({session})", r.text("name").unwrap_or("?"))
    })
    .collect::<Vec<_>>();

    // As the answer path reads them (`summary`), in the order `feed::write_strategy_now` writes
    let mut strategy = rows(
        conn,
        "SELECT kind, summary FROM strategy_now ORDER BY CASE kind \
         WHEN 'calibration' THEN 0 WHEN 'pace' THEN 1 WHEN 'search' THEN 2 WHEN 'plan' THEN 3 \
         ELSE 4 END, rank, rowid",
        [],
    )?
    .iter()
    .map(|r| {
        let (kind, summary) = (
            r.text("kind").unwrap_or("?"),
            r.text("summary").unwrap_or(""),
        );
        format!("{kind}: {summary}")
    })
    .collect::<Vec<_>>();
    // The calibration comes in every session, before the race's first plans
    if !strategy.is_empty() && !strategy.iter().any(|line| line.starts_with("plan: ")) {
        strategy.push(
            "plan: none yet, the strategy engine hasn't published plans for this race".into(),
        );
    }

    let rivals = rows(
        conn,
        "SELECT c.vehicle_id, c.class_position, c.car_number, c.team, c.race_gap_to_player_s, \
         c.front_compound, c.rear_compound, c.pit_stops, c.last_lap_s, \
         (SELECT d.name FROM drivers_now d WHERE d.vehicle_id = c.vehicle_id \
         ORDER BY d.last_seen_s DESC LIMIT 1) AS driver \
         FROM cars_now c WHERE c.is_player = 0 AND c.vehicle_class IS ? \
         AND c.class_position IS NOT NULL",
        [me.text("vehicle_class")],
    )?
    .iter()
    .filter_map(|r| {
        Some(RivalDigestLine {
            class_pos: count(r, "class_position")?,
            car_number: r.text("car_number").unwrap_or("?").to_owned(),
            vehicle_id: r.i("vehicle_id"),
            name: (r.text("driver").or(r.text("team")))
                .unwrap_or("unknown")
                .to_owned(),
            gap_to_us_s: r.f("race_gap_to_player_s").unwrap_or(f64::NAN),
            compound: compound_label(r.text("front_compound"), r.text("rear_compound"))
                .unwrap_or_else(|| "unknown".into()),
            summary: format!(
                "pit stops {}, last lap {}",
                int(r.i("pit_stops")),
                fmt_lap(r.f("last_lap_s"))
            ),
        })
    })
    .collect();

    Ok(AnalystRace {
        track: me.text("track").unwrap_or("unknown").to_owned(),
        lap: count(&me, "lap").unwrap_or(0),
        sector: (me.i("sector").and_then(|n| u8::try_from(n).ok())).unwrap_or(0),
        class_pos: count(&me, "class_position").unwrap_or(0),
        time_or_laps_left: match left.is_empty() {
            true => "time and laps left unknown".into(),
            false => left.join(", "),
        },
        weather,
        tyre_rules: (!tyre_rules.is_empty()).then(|| tyre_rules.join("; ")),
        strategy: (!strategy.is_empty()).then(|| strategy.join("\n")),
        rivals,
        to_finish: to_finish(conn)?,
    })
}

// --------------------------------------------------------------------------- the thread

/// What's asked of the thread.
pub(super) enum Job {
    Sql {
        query: String,
        limit: Option<usize>,
    },
    /// The analyst's `sql`: of the derived tables only (see [`Data::analyst_sql`])
    AnalystSql {
        query: String,
        limit: usize,
    },
    /// Mirrors the analyst's brief into `brief_now`, or empties it
    SetBrief(Option<BriefRow>),
    /// The race for the analyst's digest
    AnalystRace,
    /// Whether a scheduled request's condition holds now
    Condition {
        query: String,
    },
    Track,
    /// Waits for the tables to catch up with the recording
    #[cfg(test)]
    Sync,
    /// Publishes a progress snapshot now, once the tables have caught up. From then on the thread
    /// publishes none of its own, so a test's snapshots are the ones it asks for.
    #[cfg(test)]
    Progress,
}

/// What the thread answers.
pub(super) enum Answer {
    /// A query's rows or the track's description, for the model
    Text(String),
    /// Whether a condition returned a row, and the last progress snapshot published by then: a
    /// later one was measured after it
    Holds(Option<bool>, u64, Option<i64>),
    /// The race for the analyst's digest
    AnalystRace(Box<AnalystRace>),
}

impl Answer {
    pub fn text(self) -> anyhow::Result<String> {
        match self {
            Self::Text(text) => Ok(text),
            _ => bail!("the engineer's data thread answered another question"),
        }
    }

    #[cfg(test)]
    pub fn holds(self) -> anyhow::Result<bool> {
        match self {
            Self::Holds(holds, ..) => holds.context("the tables don't show how things are now"),
            _ => bail!("the engineer's data thread answered another question"),
        }
    }

    pub fn holds_at(self) -> anyhow::Result<(Option<bool>, u64, Option<i64>)> {
        match self {
            Self::Holds(holds, seq, epoch) => Ok((holds, seq, epoch)),
            _ => bail!("the engineer's data thread answered another question"),
        }
    }

    pub fn analyst_race(self) -> anyhow::Result<AnalystRace> {
        match self {
            Self::AnalystRace(race) => Ok(*race),
            _ => bail!("the engineer's data thread answered another question"),
        }
    }
}

pub(super) struct Request {
    pub job: Job,
    pub reply: tokio::sync::oneshot::Sender<anyhow::Result<Answer>>,
}

/// Starts the thread, which ends once the sender returned is dropped.
pub(super) fn spawn(
    shared: Arc<Shared>,
) -> (mpsc::Sender<Request>, Option<std::thread::JoinHandle<()>>) {
    let (send, recv) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("engineer data".into())
        .spawn(move || thread(&shared, &recv));
    match thread {
        Ok(thread) => (send, Some(thread)),
        Err(e) => {
            log::warn!("The engineer's data thread didn't start: {e}");
            (send, None)
        }
    }
}

/// Follows the recording and answers the requests until nobody can send any more. Then the
/// session it followed is over for it: its weather log goes to the learning job.
fn thread(shared: &Shared, requests: &mpsc::Receiver<Request>) {
    let mut data = None::<Data>;
    let mut failing = false;
    // Straight away: the sooner it starts following, the less there is to catch up with
    let mut started = false;
    loop {
        let wait = match &data {
            None if !std::mem::replace(&mut started, true) => Duration::ZERO,
            // Reading everything again as fast as it fails helps nobody
            Some(data) if data.stream.failed => RETRY_OPEN,
            Some(data) if data.stream.behind => Duration::ZERO,
            Some(_) => TICK,
            None => RETRY_OPEN,
        };
        let request = match requests.recv_timeout(wait) {
            Ok(request) => Some(request),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(data) = &mut data {
                    data.stream.learn(&data.conn, shared);
                }
                return;
            }
        };
        // A connection the recording couldn't be attached to again (see `Data::analyst_sql`) is
        // opened anew, as one that failed to open is
        if data.as_ref().is_some_and(|data| data.detached) {
            data = None;
            let stale_progress = lock(&shared.progress).take();
            drop(stale_progress);
            *lock(&shared.track_now) = None;
        }
        if data.is_none() {
            match open(&shared.path) {
                Ok(conn) => {
                    let feed = shared.strategy.as_ref().and_then(|_| {
                        feed::Feed::new(&conn)
                            .inspect_err(|e| log::warn!("The strategy engine won't be fed: {e}"))
                            .ok()
                    });
                    data = Some(Data {
                        conn,
                        stream: Stream::default(),
                        watch: Watch::default(),
                        detached: false,
                        feed,
                    });
                }
                Err(e) => {
                    log::debug!("The engineer can't open the recording yet: {e}");
                    if let Some(request) = request {
                        let _ = request.reply.send(
                            Err(anyhow::Error::new(e)).context("the recording can't be opened"),
                        );
                    }
                    continue;
                }
            }
        }
        let Some(data) = &mut data else {
            continue;
        };
        match request {
            // Nobody waits for its answer anymore (a dropped turn's lookup): the jobs after it don't
            // wait for it either. A brief is mirrored all the same: the wake that published it may
            // have been dropped since, and `brief_now` would otherwise keep the one before.
            Some(request)
                if request.reply.is_closed() && !matches!(request.job, Job::SetBrief(_)) =>
            {
                log::debug!("The engineer's data thread skipped a job nobody waits for");
            }
            Some(request) => {
                // Shared with a long query, which stops once nobody waits for it
                let reply = Arc::new(Mutex::new(Some(request.reply)));
                let abandoned = {
                    let reply = reply.clone();
                    move || lock(&reply).as_ref().is_none_or(|reply| reply.is_closed())
                };
                let result = match request.job {
                    Job::Sql { query, limit } => {
                        (data.sql(shared, &query, limit, abandoned)).map(Answer::Text)
                    }
                    Job::AnalystSql { query, limit } => {
                        (data.analyst_sql(shared, &query, limit, abandoned)).map(Answer::Text)
                    }
                    Job::SetBrief(row) => (set_brief(&data.conn, row))
                        .map(|()| Answer::Text(String::new()))
                        .map_err(anyhow::Error::new),
                    Job::AnalystRace => {
                        (data.analyst_race(shared)).map(|race| Answer::AnalystRace(Box::new(race)))
                    }
                    Job::Condition { query } => {
                        let seq = data.watch.seq;
                        // Checked in the epoch the tables are of: `condition` refuses any other
                        let holds = data.condition(shared, &query);
                        holds.map(|holds| Answer::Holds(holds, seq, data.stream.epoch.id))
                    }
                    Job::Track => {
                        // Following the recording's newest epoch, for the session it's about
                        if let Err(e) = data.stream.tick(&data.conn, shared) {
                            log::debug!("The engineer's tables didn't update: {e:#}");
                        }
                        track_json(&data.conn, shared, &data.stream).map(Answer::Text)
                    }
                    #[cfg(test)]
                    Job::Sync => data.sync(shared).map(|()| Answer::Text(String::new())),
                    #[cfg(test)]
                    Job::Progress => data
                        .publish_now(shared)
                        .map(|()| Answer::Text(String::new())),
                };
                if let Some(reply) = lock(&reply).take() {
                    let _ = reply.send(result);
                }
            }
            None => {
                match data.stream.tick(&data.conn, shared) {
                    Ok(()) => failing = false,
                    // The recorder is busy, or hasn't made its tables yet: the next tick tries
                    // again
                    Err(e) => {
                        if !std::mem::replace(&mut failing, true) {
                            log::debug!("The engineer's tables didn't update: {e:#}");
                        }
                    }
                }
                data.follow_progress(shared);
                data.feed_strategy(shared);
            }
        }
    }
}

/// `path` as a URI for `ATTACH`, opening it read-only.
fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    let path = path.to_string_lossy().replace('\\', "/");
    if !path.starts_with('/') {
        uri.push('/');
    }
    for c in path.chars() {
        match c {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            c => uri.push(c),
        }
    }
    uri.push_str("?mode=ro&vfs=bvfs");
    uri
}

/// How much of the recording the data thread keeps in SQLite's page cache (KiB).
const CACHE_KIB: i64 = 32 * 1024;

fn open(path: &Path) -> rusqlite::Result<Connection> {
    bono_sim::recorder::ensure_vfs()
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    // The default flags let `ATTACH` take a URI
    let conn = Connection::open_in_memory()?;
    // The writer can briefly hold the database (a checkpoint, clearing it): wait for it
    conn.busy_timeout(Duration::from_secs(1))?;
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    conn.set_prepared_statement_cache_capacity(64);
    attach(&conn, path)?;
    conn.execute_batch(TABLES)?;
    Ok(conn)
}

/// Attaches the recording at `path` under the derived tables, as `recording`, read-only
fn attach(conn: &Connection, path: &Path) -> rusqlite::Result<()> {
    conn.execute("ATTACH DATABASE ?1 AS recording", [file_uri(path)])?;
    // The default 2 MiB cache is smaller than one 8 MiB BONOVFS1 chunk
    conn.pragma_update(Some("recording"), "cache_size", -CACHE_KIB)?;
    Ok(())
}

struct Data {
    conn: Connection,
    stream: Stream,
    watch: Watch,
    /// The recording couldn't be attached again after the analyst's query: the thread opens a
    /// new connection
    detached: bool,
    /// Feeds the strategy engine, when the tool runs one
    feed: Option<feed::Feed>,
}

/// What the progress snapshots are worked out from, from one to the next.
#[derive(Default)]
struct Watch {
    counters: Counters,
    /// The last snapshot's `seq`
    seq: u64,
    /// The last snapshot's `new_epochs`, as published: carried on to the next while it's unread
    new_epochs: Vec<String>,
    /// The newest epoch the last snapshot saw
    last_epoch: Option<i64>,
    /// Each registered condition's statement and latest result
    results: BTreeMap<ConditionId, (String, ConditionState)>,
    /// The condition the next snapshot checks first: they take turns, so the ones a snapshot
    /// doesn't reach in its budget go first next time
    next: ConditionId,
    /// When the last snapshot was due
    published: Option<Instant>,
    /// Why the race for the race analyst couldn't be read, while it can't: logged once, not at
    /// every snapshot
    race_error: Option<String>,
    pulse: PulseWatch,
    /// Snapshots only when a test asks for them
    #[cfg(test)]
    manual: bool,
}

impl Data {
    /// Sends the strategy engine what's new, on the thread's tick (see [`feed`])
    fn feed_strategy(&mut self, shared: &Shared) {
        let (Some(feed), Some(handle)) = (&mut self.feed, &shared.strategy) else {
            return;
        };
        feed.tick(&self.conn, &mut self.stream, shared, handle);
    }

    fn catch_up(&mut self, shared: &Shared) {
        let started = Instant::now();
        loop {
            if let Err(e) = self.stream.tick(&self.conn, shared) {
                log::debug!("The engineer's tables didn't update: {e:#}");
                return;
            }
            if !self.stream.behind || started.elapsed() > CATCH_UP {
                return;
            }
        }
    }

    #[cfg(test)]
    fn sync(&mut self, shared: &Shared) -> anyhow::Result<()> {
        loop {
            self.stream.tick(&self.conn, shared)?;
            if !self.stream.behind {
                return Ok(());
            }
        }
    }

    /// Runs the model's `query`, stopped early once `abandoned` says nobody waits for its answer.
    fn sql(
        &mut self,
        shared: &Shared,
        query: &str,
        limit: Option<usize>,
        abandoned: impl Fn() -> bool + Send + 'static,
    ) -> anyhow::Result<String> {
        let query = read_only(query)?;
        self.catch_up(shared);
        // Queries of the recording's own tables still work without a player's car
        let note = match self.stream.refresh_if_stale(&self.conn, shared) {
            Ok(note) => note,
            Err(e) => Some(format!("{e:#}")),
        };

        let conn = &self.conn;
        // The query reads one snapshot of the recording, of the epoch the tables were just written
        // for: another one since (a clear reusing the row ids, say) wouldn't match them
        let snapshot = conn.unchecked_transaction()?;
        if active_epoch(conn)?.id != self.stream.epoch.id {
            bail!("the recording moved on to another session: just retry");
        }
        let header = recording_header(conn, &self.stream);
        let result = guarded(conn, || {
            run_query(conn, &header, query, limit, note.as_deref(), abandoned)
        });
        drop(snapshot);
        result
    }

    /// The race for the analyst's digest, read from the tables of how things are now once
    /// they've caught up with the recording
    fn analyst_race(&mut self, shared: &Shared) -> anyhow::Result<AnalystRace> {
        self.catch_up(shared);
        if let Some(note) = self.stream.refresh_if_stale(&self.conn, shared)? {
            log::debug!("The analyst's race is read from incomplete tables: {note}");
        }
        analyst_race(&self.conn)
    }

    /// Runs the analyst's `query` on the derived tables alone (no raw telemetry), as `sql` runs
    /// the model's but without `PRAGMA` or `pragma_*` functions.
    ///
    /// The recording is detached while it runs so no statement (including `NATURAL JOIN` and
    /// `USING`, for which SQLite builds join columns without invoking `SQLITE_READ`) can read it;
    /// [`authorize_analyst`] still keeps the query read-only and forbids `ATTACH` / `PRAGMA`.
    fn analyst_sql(
        &mut self,
        shared: &Shared,
        query: &str,
        limit: usize,
        abandoned: impl Fn() -> bool + Send + 'static,
    ) -> anyhow::Result<String> {
        let query = match read_only(query) {
            Ok(query)
                if !without_leading_comments(query)
                    .to_lowercase()
                    .starts_with("pragma") =>
            {
                query
            }
            _ => bail!("only SELECT / WITH queries are allowed"),
        };
        self.catch_up(shared);
        let note = match self.stream.refresh_if_stale(&self.conn, shared) {
            Ok(note) => note,
            Err(e) => Some(format!("{e:#}")),
        };

        let conn = &self.conn;
        // No statement prepared against the recording outlives its attachment: the cached ones are
        // finalized (`Connection::flush_prepared_statement_cache`), and prepared afresh once it's
        // back. SQLite recompiles a statement as it steps after a schema change
        // (https://sqlite.org/c3ref/prepare.html), but doesn't say a DETACH and ATTACH is one.
        conn.flush_prepared_statement_cache();
        conn.execute("DETACH DATABASE recording", [])?;
        let (header, limit) = (derived_header(&self.stream), Some(limit));
        let result = guarded_with(conn, authorize_analyst, || {
            run_query(conn, &header, query, limit, note.as_deref(), abandoned)
        });
        // Whatever the query did
        if let Err(e) = attach(conn, &shared.path) {
            log::warn!("The engineer's data thread couldn't attach the recording again: {e}");
            self.detached = true;
        } else {
            // Re-attaching resets SQLite's per-attachment `data_version` counter.
            self.stream.refreshed = None;
            self.stream.standings_ver = None;
        }
        result
    }

    /// Whether a condition holds now: checked as `sql` runs a query, against the tables as of now.
    /// `None` while they don't show how things are now: still catching up with the recording, or
    /// without the player's car in it yet.
    fn condition(&mut self, shared: &Shared, query: &str) -> anyhow::Result<Option<bool>> {
        self.catch_up(shared);
        // Not checked against tables that didn't update: left empty, they'd make a condition on them
        // false whatever it is now (one that's partly right, a car missing, still counts)
        self.stream
            .refresh_if_stale(&self.conn, shared)
            .context("the engineer's current-state tables didn't update: just retry")?;
        let conn = &self.conn;
        let snapshot = conn.unchecked_transaction()?;
        if active_epoch(conn)?.id != self.stream.epoch.id {
            bail!("the recording moved on to another session: just retry");
        }
        // Run all the same, so a query that can't run is told now; only its result says nothing
        let holds = guarded(conn, || condition_holds(conn, query))?;
        drop(snapshot);
        let known = !self.stream.behind && !self.stream.failed && self.stream.now_written;
        Ok(known.then_some(holds))
    }

    /// Publishes progress when it's due. Only once the tables have caught up with the recording,
    /// so the laps don't race through its history: while they're catching up, there's none, unless
    /// they're reading the session again (a new layout, say), when the last snapshot stays.
    fn follow_progress(&mut self, shared: &Shared) {
        if self.stream.behind && !self.stream.failed && self.stream.rereading {
            return;
        }
        // A failed tick may have left them behind too
        if self.stream.behind || self.stream.failed {
            let stale = lock(&shared.progress).take();
            drop(stale);
            return;
        }
        #[cfg(test)]
        if self.watch.manual {
            return;
        }
        if self
            .watch
            .published
            .is_some_and(|published| published.elapsed() < PROGRESS_EVERY)
        {
            return;
        }
        self.watch.published = Some(Instant::now());
        if let Err(e) = self.publish(shared) {
            log::debug!("The engineer's progress wasn't measured: {e:#}");
        }
    }

    #[cfg(test)]
    fn publish_now(&mut self, shared: &Shared) -> anyhow::Result<()> {
        self.sync(shared)?;
        self.watch.manual = true;
        self.publish(shared)
    }

    /// Measures progress and publishes it, unless the recording has just moved on to another
    /// epoch: the next tick follows it first.
    fn publish(&mut self, shared: &Shared) -> anyhow::Result<()> {
        let conditions = lock(&shared.conditions).clone();
        if let Some(mut progress) = self.measure(shared, &conditions)? {
            let mut latest = lock(&shared.progress);
            // The last one was never read (a UI hitch, a window not updating while minimized), or
            // was taken unread (the tables catching up with the recording, or a failed tick): its
            // epochs, and the session starts and boundaries they tell of, carry on, so this one
            // lists every epoch since the last read
            if shared.read.load(AtomicOrdering::Relaxed) + 1 < progress.seq {
                let new = std::mem::take(&mut progress.new_epochs);
                progress.new_epochs = std::mem::take(&mut self.watch.new_epochs);
                progress.new_epochs.extend(new);
            }
            self.watch.new_epochs.clone_from(&progress.new_epochs);
            let previous = latest.replace(progress);
            drop(latest);
            drop(previous);
        }
        Ok(())
    }

    /// A new snapshot, measured afresh
    fn measure(
        &mut self,
        shared: &Shared,
        conditions: &[(ConditionId, String)],
    ) -> anyhow::Result<Option<Progress>> {
        let Self {
            conn,
            stream,
            watch,
            ..
        } = self;
        // Once for every condition. What it couldn't write (no player's car yet, say) is missing
        // from the snapshot too.
        stream.refresh_now(conn, shared)?;

        // One snapshot of the recording, of the epoch the tables were just written for
        let snapshot = conn.unchecked_transaction()?;
        if active_epoch(conn)?.id != stream.epoch.id {
            return Ok(None);
        }
        let session_time_s = scalar::<f64>(conn, "SELECT session_time_s FROM race_state", [])?;
        // From the session's own scoring: `race_state` has nothing until the player's first
        // telemetry row of the epoch, which can come well after the session's first scoring row
        let session_row = row(
            conn,
            "SELECT track, session_type, session_number, phase, session_time, time_remaining, \
             session_end_time FROM recording.session \
             WHERE id >= ? AND session_type IS NOT NULL ORDER BY id DESC LIMIT 1",
            [stream.epoch.session_from],
        )?;
        let session_type = session_row
            .as_ref()
            .and_then(|s| s.text("session_type").map(str::to_owned));
        let session = session_row.as_ref().and_then(live_session);
        let laps_completed = scalar::<i64>(
            conn,
            "SELECT laps_completed FROM cars_now WHERE is_player = 1",
            [],
        )?;
        // The game adds a lap on the pilot's return to the garage, which `Counters` doesn't count
        let in_garage = scalar::<i64>(
            conn,
            "SELECT in_garage FROM cars_now WHERE is_player = 1",
            [],
        )?
        .is_some_and(|garaged| garaged != 0);
        let in_race = session_type.as_deref() == Some("race");
        let strategy = strategy_line(conn, in_race)?;
        // The strategy search's outlook in races, once it has one, with the stint's for the levels
        // a stop leaves with. Its snapshot is copied behind the worker's short lock
        let searched = (shared.strategy.as_ref())
            .filter(|_| in_race)
            .and_then(|handle| handle.strategy());
        let strategy_now = match searched {
            Some(searched) => scalar::<i64>(
                conn,
                "SELECT vehicle_id FROM cars_now WHERE is_player = 1",
                [],
            )?
            .map(|vehicle| {
                let stint = strategy.as_ref().map(|(_, line)| line.as_str());
                (vehicle, feed::strategy_now_line(&searched, stint))
            }),
            None => None,
        };
        // What the race analyst's told: the snapshot goes on without it if it can't be read
        let race = match stream.now_written && in_race {
            true => match race_now(conn) {
                Ok(race) => {
                    watch.race_error = None;
                    race
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    if watch.race_error.as_ref() != Some(&error) {
                        log::debug!("Couldn't read the race for the race analyst: {error}");
                    }
                    watch.race_error = Some(error);
                    None
                }
            },
            false => None,
        };
        let changing_conditions = conditions_line(conn, stream.epoch.session_from)?;
        let sessions = sessions_line(conn)?;
        // For `quick`, which can't read these tables
        let last_lap = last_lap(conn, stream)?;
        let pulse = match stream.now_written {
            true => {
                let delta = scalar::<Option<f64>>(
                    conn,
                    "SELECT delta_best_s FROM cars_now WHERE is_player = 1",
                    [],
                )?;
                stream.flying_lap.behind_best(delta.flatten());
                let qualifying = session_type.as_deref() == Some("qualifying");
                pulse_sample(
                    conn,
                    &mut watch.pulse,
                    stream.epoch.id.unwrap_or(0),
                    last_lap.as_ref(),
                    qualifying && stream.on_flying_lap(),
                )
                .inspect_err(|e| log::debug!("Couldn't read the session for the commentary: {e}"))
                .unwrap_or_default()
            }
            false => None,
        };
        let leader_gaps = leader_gaps(conn)?;
        let tyre_wear = tyre_wear(conn)?;
        let epoch = stream.epoch.id;
        let (weekend, new_epochs) = match epoch {
            // A recording without epochs: no weekend to tell from the next
            None => (None, Vec::new()),
            Some(_) => {
                // A clear empties the recording and starts an epoch with a newer id: the oldest
                // one changes exactly when the weekend does
                let weekend = scalar::<i64>(conn, "SELECT MIN(id) FROM recording.epoch", [])?;
                // The first snapshot is where counting starts: no epoch is new to it
                let new_epochs = match watch.seq {
                    0 => Vec::new(),
                    _ => conn
                        .prepare_cached(
                            "SELECT reason FROM recording.epoch WHERE id > ? ORDER BY id",
                        )?
                        .query_map([watch.last_epoch.unwrap_or(i64::MIN)], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<String>>>()?,
                };
                (weekend, new_epochs)
            }
        };

        // The conditions, by id, as they're registered now
        let conditions = conditions
            .iter()
            .map(|(id, query)| (*id, query.as_str()))
            .collect::<BTreeMap<_, _>>();
        watch
            .results
            .retain(|id, (query, _)| conditions.get(id) == Some(&query.as_str()));
        // Another session's results say nothing about this one's: none until checked again
        if epoch != watch.last_epoch {
            watch.results.clear();
        }
        let mut checked = std::collections::BTreeSet::new();
        // Without the tables of how things are now, none is checked: they'd all read false, and a
        // condition's first real result would count as a change
        let now_written = stream.now_written;
        guarded(conn, || {
            if !now_written {
                return Ok(());
            }
            let started = Instant::now();
            let turn = conditions
                .range(watch.next..)
                .chain(conditions.range(..watch.next));
            for (&id, &query) in turn {
                if started.elapsed() >= CONDITION_BUDGET {
                    break;
                }
                let state = match condition_holds(conn, query) {
                    Ok(true) => ConditionState::True,
                    Ok(false) => ConditionState::False,
                    Err(e) => {
                        log::debug!("The engineer's condition {id} failed: {e:#}");
                        ConditionState::Failed
                    }
                };
                watch.results.insert(id, (query.to_owned(), state));
                checked.insert(id);
                watch.next = id.wrapping_add(1);
            }
            Ok(())
        })?;
        drop(snapshot);

        // Nor are the clock and laps read from them: missing then isn't missing from the game, and
        // would start their counting over
        if now_written {
            watch
                .counters
                .observe(epoch, session_time_s, laps_completed, in_garage);
        }
        watch.last_epoch = epoch;
        watch.seq += 1;
        Ok(Some(Progress {
            seq: watch.seq,
            weekend,
            epoch,
            new_epochs,
            session_type,
            session,
            strategy,
            strategy_now,
            last_lap,
            leader_gaps,
            tyre_wear,
            changing_conditions,
            sessions,
            clock_s: watch.counters.clock_s(),
            laps: watch.counters.laps(),
            conditions: watch
                .results
                .iter()
                .map(|(id, (_, state))| (*id, *state))
                .collect(),
            checked,
            race,
            pulse,
        }))
    }
}

/// The player's last complete lap, its validity none while the line may yet cancel it.
fn last_lap(conn: &Connection, stream: &Stream) -> rusqlite::Result<Option<LastLap>> {
    let lap = row(
        conn,
        "SELECT l.vehicle_id, l.lap, COALESCE(l.official_time_s, l.time_s) AS time_s, l.invalid, \
         l.green, l.fuel_used_l, l.energy_used_pct, l.min_gap_ahead_s, l.close_ahead_share, \
         l.slower_cars_lapped, l.faster_cars_passed_by, l.same_class_close \
         FROM lap_stats l JOIN cars_now c ON c.vehicle_id = l.vehicle_id AND c.is_player = 1 \
         WHERE l.complete = 1 ORDER BY l.lap DESC LIMIT 1",
        [],
    )?;
    Ok(lap.and_then(|r| {
        let vehicle = r.i("vehicle_id")?;
        Some(LastLap {
            vehicle,
            lap: r.i("lap")?,
            time_s: r.f("time_s"),
            invalid: (!stream.verdict_pending(vehicle)).then(|| r.b("invalid")),
            green: r.b("green"),
            fuel_used_l: r.f("fuel_used_l"),
            energy_used_pct: r.f("energy_used_pct"),
            min_gap_ahead_s: r.f("min_gap_ahead_s"),
            close_ahead_share: r.f("close_ahead_share"),
            slower_cars_lapped: r.i("slower_cars_lapped").unwrap_or(0),
            faster_cars_passed_by: r.i("faster_cars_passed_by").unwrap_or(0),
            same_class_close: r.b("same_class_close"),
        })
    }))
}

/// The race gaps to the player of the cars leading the race or a class, with the player's car.
fn leader_gaps(conn: &Connection) -> rusqlite::Result<Option<(i64, Vec<LeaderGap>)>> {
    let mut gaps = None::<(i64, Vec<LeaderGap>)>;
    for r in rows(
        conn,
        "SELECT p.vehicle_id AS player, c.vehicle_id, c.race_gap_to_player_s, \
                c.race_laps_to_player \
         FROM cars_now c JOIN cars_now p ON p.is_player = 1 \
         WHERE c.position = 1 OR c.class_position = 1",
        [],
    )? {
        if let (Some(player), Some(vehicle)) = (r.i("player"), r.i("vehicle_id")) {
            gaps.get_or_insert((player, Vec::new())).1.push(LeaderGap {
                vehicle,
                seconds: r.f("race_gap_to_player_s"),
                laps: r.i("race_laps_to_player"),
            });
        }
    }
    Ok(gaps)
}

/// The player's tyres' wear, by wheel, with the player's car.
fn tyre_wear(conn: &Connection) -> rusqlite::Result<Option<(i64, [TyreWear; 4])>> {
    let mut wear = None::<(i64, [TyreWear; 4])>;
    for r in rows(
        conn,
        "SELECT w.vehicle_id, w.wheel, w.life_left_pct, w.stint_wear_pct_per_lap \
         FROM wheels_now w JOIN cars_now c ON c.vehicle_id = w.vehicle_id AND c.is_player = 1",
        [],
    )? {
        let wheel = r.i("wheel").and_then(|w| usize::try_from(w).ok());
        if let (Some(vehicle), Some(wheel)) = (r.i("vehicle_id"), wheel.filter(|w| *w < 4)) {
            wear.get_or_insert((vehicle, Default::default())).1[wheel] = TyreWear {
                life_left_pct: r.f("life_left_pct"),
                per_lap_pct: r.f("stint_wear_pct_per_lap"),
            };
        }
    }
    Ok(wear)
}

/// A model's statement, if it's one that may only read: SELECT, WITH or PRAGMA.
fn read_only(query: &str) -> anyhow::Result<&str> {
    let query = query.trim().trim_end_matches(';');
    let lower = without_leading_comments(query).to_lowercase();
    if !["select", "with", "pragma"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        bail!("only SELECT / WITH / PRAGMA queries are allowed");
    }
    Ok(query)
}

/// Runs `run` on the connection with the given SQLite authorizer and value size cap, restoring
/// defaults afterwards even on error.
fn guarded_with<T>(
    conn: &Connection,
    authorizer: fn(AuthContext<'_>) -> Authorization,
    run: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    conn.authorizer(Some(authorizer))?;
    let result = (|| {
        let previous = conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, SQL_MAX_VALUE_BYTES)?;
        let result = run();
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, previous)?;
        result
    })();
    conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    result
}

/// Runs `run` on the connection as the model's queries get it: only allowed to read (see
/// [`authorize`]), and with values capped. Put back afterwards, even when it fails: the thread's
/// own writes need it.
fn guarded<T>(conn: &Connection, run: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    guarded_with(conn, authorize, run)
}

/// Whether a condition's statement returns at least one row, stopped once it's taken
/// [`CONDITION_TIME`]. Run [`guarded`], as the model's queries are.
///
/// SQLite calls the progress handler between the statement's instructions, so one long
/// instruction (counting a big table, say) can run past the deadline. A check that finishes
/// after it fails all the same: it took the time a slow one does.
fn condition_holds(conn: &Connection, query: &str) -> anyhow::Result<bool> {
    let started = Instant::now();
    let query = read_only(query)?;
    let mut stmt = conn.prepare(query)?;
    if !stmt.readonly() {
        bail!("only queries that read are allowed");
    }
    // Stopped from inside SQLite, as soon after the deadline as it can be
    let deadline = started + CONDITION_TIME;
    conn.progress_handler(1_000, Some(move || Instant::now() > deadline))?;
    let result = stmt.exists([]);
    conn.progress_handler(0, None::<fn() -> bool>)?;
    let took = started.elapsed();
    match result {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            bail!(
                "the condition took longer than {} ms and was stopped: it's checked every second, \
                 so it must be quick (scope it by id, or use the derived tables)",
                CONDITION_TIME.as_millis()
            )
        }
        Ok(_) if took > CONDITION_TIME => bail!(
            "the condition took {} ms, longer than {} ms: it's too slow to check every second \
             (scope it by id, or use the derived tables)",
            took.as_millis(),
            CONDITION_TIME.as_millis()
        ),
        result => Ok(result?),
    }
}

/// A query from its first word on.
fn without_leading_comments(mut query: &str) -> &str {
    loop {
        query = query.trim_start();
        if let Some(rest) = query.strip_prefix("--") {
            query = rest.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(rest) = query.strip_prefix("/*") {
            query = rest.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            return query;
        }
    }
}

/// What the analyst's query may do while `recording` is detached: read-only access to the
/// in-memory derived tables without `PRAGMA` or `pragma_*` table-valued functions.
fn authorize_analyst(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { table_name, .. }
            if table_name.to_ascii_lowercase().starts_with("pragma_") =>
        {
            Authorization::Deny
        }
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

/// What the model's query may do. Nothing but reading: not even in the in-memory tables, or
/// through a `PRAGMA` changing how the connection works, which this thread's writes depend on.
fn authorize(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Pragma { pragma_name, .. }
            if matches!(
                pragma_name,
                "table_info" | "table_xinfo" | "table_list" | "index_list" | "index_info"
            ) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

/// A number for the model: four significant digits, or to the millisecond for the larger ones (a
/// lap time, a session's clock, a distance), which those would blur.
fn real_text(x: f64) -> String {
    match x.abs() >= 10.0 && x.is_finite() {
        true => {
            let text = format!("{x:.3}");
            text.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        false => g4(x),
    }
}

/// The columns (table, column) with lap times in seconds, which receive an inline `m:ss.t`
/// annotation in SQL text output when they round to at least a minute.
const LAP_TIME_COLUMNS: [(&str, &str); 5] = [
    ("lap_stats", "time_s"),
    ("lap_stats", "official_time_s"),
    ("cars_now", "last_lap_s"),
    ("cars_now", "best_lap_s"),
    ("stints", "avg_lap_s"),
];

/// Formats a lap-time column value for SQL text output, appending `(m:ss.t)` when it rounds to at
/// least a minute so the model does not divide seconds by 60 mentally. Rounds tenths before
/// splitting minutes and seconds so values like `119.96` format as `2:00.0` rather than `1:60.0`.
fn format_lap_time(x: f64) -> String {
    let tenths = (x * 10.0).round();
    if tenths >= 600.0 && tenths < u64::MAX as f64 {
        let tenths = tenths as u64;
        let mins = tenths / 600;
        let secs = (tenths % 600) as f64 / 10.0;
        format!("{} ({mins}:{secs:04.1})", real_text(x))
    } else {
        real_text(x)
    }
}

/// The lines before the rows of the model's query: the ids it can scope a query of the recording
/// by, and whether the lap and corner tables are partial.
fn recording_header(conn: &Connection, stream: &Stream) -> String {
    let mut out = String::new();
    let latest = scalar::<i64>(conn, "SELECT MAX(id) FROM telemetry", [])
        .ok()
        .flatten()
        .unwrap_or(stream.cursor);
    // The session's first standings and session rows are known only from its epoch: a recording
    // made before epochs doesn't say where they start
    let firsts = match stream.epoch.id {
        Some(_) => format!(
            ", standings_first_id={}, session_row_first_id={}",
            stream.epoch.standings_from, stream.epoch.session_from
        ),
        None => String::new(),
    };
    say!(
        out,
        "-- player vehicle_id={}, session_first_id={}, latest_telemetry_id={latest}{firsts}",
        int(stream.player),
        stream.session_start,
    );
    if stream.behind || stream.failed {
        say!(
            out,
            "-- the lap and corner tables are still reading the session (up to telemetry row {} of {latest}): their figures are partial",
            stream.cursor
        );
    }
    out
}

/// The same for the analyst's, which can't read the recording: only whether they're partial.
fn derived_header(stream: &Stream) -> String {
    let mut out = String::new();
    if stream.behind || stream.failed {
        say!(
            out,
            "-- the lap and corner tables are still reading the session: their figures are partial"
        );
    }
    out
}

/// Runs `query` after `header`, stopped once it's taken [`SQL_TIME`], or as soon as `abandoned`
/// says nobody waits for its answer.
fn run_query(
    conn: &Connection,
    header: &str,
    query: &str,
    limit: Option<usize>,
    note: Option<&str>,
    abandoned: impl Fn() -> bool + Send + 'static,
) -> anyhow::Result<String> {
    let limit = limit.unwrap_or(60).clamp(1, SQL_MAX_ROWS);
    let mut out = header.to_owned();
    if let Some(note) = note {
        say!(out, "-- the current-state tables are incomplete: {note}");
    }

    // Not from the statement cache: prepared under the authorizer in place (see `guarded`)
    let mut stmt = conn.prepare(query)?;
    if !stmt.readonly() {
        bail!("only queries that read are allowed");
    }

    // Stopped from inside SQLite: a runaway query, or one nobody waits for, would otherwise hold
    // the connection
    let deadline = Instant::now() + SQL_TIME;
    conn.progress_handler(
        10_000,
        Some(move || abandoned() || Instant::now() > deadline),
    )?;
    let result = (|| -> rusqlite::Result<()> {
        // By where a value comes from, whatever the query calls it. A union's column can have
        // several origins: none is annotated
        let union = query.to_lowercase().contains("union");
        let annotate = stmt
            .columns_with_metadata()
            .iter()
            .map(|column| {
                !union
                    && (column.table_name().zip(column.origin_name()))
                        .is_some_and(|origin| LAP_TIME_COLUMNS.contains(&origin))
            })
            .collect::<Vec<_>>();
        let names = stmt
            .column_names()
            .into_iter()
            .map(telemetry_text)
            .collect::<Vec<_>>();
        say!(out, "{}", names.join(" | "));
        if out.len() > SQL_MAX_BYTES {
            out.clear();
            say!(out, "... (SQL output exceeded byte limit)");
            return Ok(());
        }
        let columns = names.len();
        let mut rows = stmt.query([])?;
        let mut n = 0;
        while let Some(row) = rows.next()? {
            let values = (0..columns)
                .map(|i| {
                    Ok(match row.get_ref(i)? {
                        ValueRef::Null => "NULL".into(),
                        ValueRef::Integer(n) => n.to_string(),
                        ValueRef::Real(x) => {
                            if annotate[i] {
                                format_lap_time(x)
                            } else {
                                real_text(x)
                            }
                        }
                        ValueRef::Text(text) => telemetry_text(
                            std::str::from_utf8(text)
                                .map_err(|e| rusqlite::Error::Utf8Error(i, e))?,
                        ),
                        ValueRef::Blob(blob) => format!("<{} bytes>", blob.len()),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let line = values.join(" | ");
            // Leave space for the truncation notice, and never split a UTF-8 string.
            if out.len() + line.len() + 80 > SQL_MAX_BYTES {
                say!(out, "... (SQL output stopped at byte limit)");
                break;
            }
            say!(out, "{line}");
            n += 1;
            if n >= limit {
                say!(out, "... (stopped at {limit} rows)");
                break;
            }
        }
        Ok(())
    })();
    conn.progress_handler(0, None::<fn() -> bool>)?;

    match result {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::OperationInterrupted =>
        {
            if Instant::now() <= deadline {
                bail!("the query was stopped: nobody waits for its answer anymore");
            }
            bail!(
                "the query took longer than {} seconds and was stopped: scope it by id, or use the derived tables",
                SQL_TIME.as_secs()
            )
        }
        result => {
            result?;
            Ok(out)
        }
    }
}

// --------------------------------------------------------------------------- following the recording

/// One telemetry row, as far as laps and corners go.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Sample {
    pub id: i64,
    pub vehicle: i64,
    pub is_player: bool,
    pub session_time: Option<f64>,
    pub lap: Option<i64>,
    pub lap_start: Option<f64>,
    pub lap_distance: Option<f64>,
    pub in_pit: bool,
    pub invalid: bool,
    pub speed: Option<f64>,
    pub brake: Option<f64>,
    pub throttle: Option<f64>,
    pub gear: Option<i64>,
    pub fuel: Option<f64>,
    pub energy: Option<f64>,
    pub gap_ahead: Option<f64>,
    pub gap_behind: Option<f64>,
    /// Whether `gap_to_car_ahead` was non-NULL (even 0.0, which LMU sends when no car is ahead)
    pub has_car_gap: bool,
    /// `ABS(NULLIF(gap_to_car_ahead, 0))` (s): positive gap to the car ahead on track
    pub car_gap_ahead: Option<f64>,
    /// `ABS(NULLIF(gap_to_car_behind, 0))` (s): positive gap to the car behind on track
    pub car_gap_behind: Option<f64>,
    pub car_ahead_id: Option<i64>,
    pub car_behind_id: Option<i64>,
    /// The simulator's timing sector, zero-based
    pub sector: Option<i64>,
}

pub(super) const SAMPLE_COLUMNS: &str = "id, vehicle_id, is_player, session_time, lap, \
     lap_start_time, lap_distance, in_pit_lane, lap_invalidated, speed, brake, throttle, gear, \
     fuel, virtual_energy, gap_to_place_ahead, gap_to_place_behind, \
     gap_to_car_ahead, gap_to_car_behind, car_ahead_id, car_behind_id, sector";

pub(super) fn sample(row: &rusqlite::Row<'_>) -> rusqlite::Result<Sample> {
    let on = |value: Option<f64>| value.is_some_and(|value| value != 0.0);
    // A gap of exactly 0 is to no car (the leader's ahead, say), as the spotter takes it
    let gap = |value: Option<f64>| value.filter(|value| value.is_finite() && *value != 0.0);
    let vehicle = row.get::<_, Option<i64>>(1)?.unwrap_or(-1);
    let raw_car_ahead: Option<f64> = row.get(17)?;
    let raw_car_behind: Option<f64> = row.get(18)?;
    Ok(Sample {
        id: row.get(0)?,
        vehicle,
        is_player: on(row.get(2)?),
        session_time: row.get(3)?,
        lap: row.get(4)?,
        lap_start: row.get(5)?,
        lap_distance: row.get(6)?,
        in_pit: on(row.get(7)?),
        invalid: on(row.get(8)?),
        speed: row.get(9)?,
        brake: row.get(10)?,
        throttle: row.get(11)?,
        gear: row.get(12)?,
        fuel: row.get(13)?,
        energy: row.get(14)?,
        gap_ahead: gap(row.get(15)?),
        gap_behind: gap(row.get(16)?),
        has_car_gap: raw_car_ahead.is_some_and(f64::is_finite),
        car_gap_ahead: gap(raw_car_ahead).map(f64::abs),
        car_gap_behind: gap(raw_car_behind).map(f64::abs),
        car_ahead_id: row.get::<_, Option<i64>>(19)?.filter(|id| *id != vehicle),
        car_behind_id: row.get::<_, Option<i64>>(20)?.filter(|id| *id != vehicle),
        sector: row.get(21)?,
    })
}

/// Summary of a car's pit-lane samples on a single lap, tracked incrementally so `feed::stop_record`
/// avoids scanning unindexed `telemetry` across two full laps after every pit stop.
#[derive(Clone, Copy, Debug)]
pub(super) struct PitSpan {
    pub entry_id: i64,
    pub exit_id: i64,
    pub fuel_in: Option<f64>,
    pub fuel_out: Option<f64>,
    pub energy_in: Option<f64>,
    pub energy_out: Option<f64>,
    pub stopped_first_t: Option<f64>,
    pub stopped_last_t: Option<f64>,
}

/// One lap of one car in the current session.
#[derive(Clone)]
pub(super) struct Lap {
    pub lap: i64,
    pub first_id: i64,
    pub last_id: i64,
    pub start: Option<f64>,
    /// The next lap's start once it's known, or else the session time of its last row
    pub end: Option<f64>,
    pub time: Option<f64>,
    pub complete: bool,
    pub invalid: bool,
    pub pit: bool,
    pub refuelled: bool,
    pub contact: bool,
    pub green: bool,
    pub impact: Option<f64>,
    pub track_limit_steps: Option<i64>,
    pub top_speed: Option<f64>,
    pub fuel_start: Option<f64>,
    pub fuel_end: Option<f64>,
    pub fuel_used: Option<f64>,
    pub energy_start: Option<f64>,
    pub energy_end: Option<f64>,
    pub energy_used: Option<f64>,
    pub gap_ahead_end: Option<f64>,
    pub gap_behind_end: Option<f64>,
    pub min_gap_ahead: Option<f64>,
    pub close_ahead_share: Option<f64>,
    pub slower_cars_lapped: i64,
    pub faster_cars_passed_by: i64,
    pub same_class_close: bool,
    /// Same-class close flag from corner/sample evidence (kept separate so S/F reconciliation
    /// never clears it)
    pub corner_same_class_close: bool,
    pub wear_start: [Option<f64>; 4],
    pub wear_end: [Option<f64>; 4],
    pub pit_span: Option<PitSpan>,
}

impl Lap {
    fn has_wear(wear: &[Option<f64>; 4]) -> bool {
        wear.iter().any(Option::is_some)
    }

    fn span(&self) -> LapSpan {
        LapSpan {
            lap: self.lap,
            start: self.start,
            end: self.end,
            stopped: self.pit || self.refuelled,
        }
    }

    /// The virtual energy it used as a percentage, when the simulator reports a fraction.
    fn energy_used_pct(&self) -> Option<f64> {
        self.energy_used
            .filter(|_| self.energy_start.is_some_and(|e| e <= 1.0))
            .map(|used| used * 100.0)
    }
}

/// One of the player's complete laps of an earlier epoch of the weekend, for `earlier_laps` and
/// `earlier_lap_wheel_stats`.
pub(super) struct EarlierLap {
    pub session_type: Option<String>,
    pub session_number: Option<i64>,
    /// The player's car, as the standings name it (`vehicle`)
    pub car: Option<String>,
    pub lap: Lap,
    pub wetness_avg_pct: Option<f64>,
    pub track_c: Option<f64>,
    pub compound: Option<String>,
    /// The player's tank as of the lap's end (litres), for a plan from it
    pub tank_l: Option<f64>,
    /// Which epoch carried over it was of, counting those without laps (see `Stream::runs`)
    pub run: u64,
    /// The player's tyres on it, a row per wheel as `lap_wheel_stats` had them
    /// (`WHEEL_STATS_COLUMNS`), for `earlier_lap_wheel_stats`
    pub wheels: Vec<Columns>,
}

/// An earlier session's green laps, for a baseline the current session hasn't the laps for.
pub(super) struct Fallback {
    pub laps: Vec<Lap>,
    /// Which session they're from, and how many: "practice 1, 4 green laps"
    pub label: String,
    /// The player's tank on them, the newest known (litres)
    pub tank: Option<f64>,
}

impl EarlierLap {
    /// Whether it's of the same run of laps as `other`: the same session, by type and number, and
    /// the same epoch carried over. Back-to-back runs of one session (a restart, a rejoin) are
    /// kept apart, as only the last can be the current session.
    fn same_run(&self, other: &Self) -> bool {
        (&self.session_type, self.session_number, self.run)
            == (&other.session_type, other.session_number, other.run)
    }

    /// An earlier part of the current `session` (its scoring row), before a restart of it, a replay
    /// or a rejoin: of the same type and number, and of the last epoch carried over (`last_run`).
    /// A lap of one before that is of an earlier session given the same type and number, even
    /// when the epochs between left no laps.
    fn this_session(&self, session: Option<&Row>, last_run: u64) -> bool {
        self.run == last_run
            && session.is_some_and(|s| {
                self.session_type.is_some()
                    && s.text("session_type") == self.session_type.as_deref()
                    && s.i("session_number") == self.session_number
            })
    }
}

/// `vehicle`'s rows of `lap_wheel_stats` as `earlier_lap_wheel_stats` has them, by lap. Only that
/// car's: the table's key starts with the car.
fn player_wheel_stats(
    conn: &Connection,
    vehicle: i64,
) -> rusqlite::Result<HashMap<i64, Vec<Columns>>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT lap, {} FROM lap_wheel_stats WHERE vehicle_id = ? ORDER BY lap, wheel",
        WHEEL_STATS_COLUMNS.join(", ")
    ))?;
    let mut rows = stmt.query([vehicle])?;
    let mut laps = HashMap::<i64, Vec<Columns>>::new();
    while let Some(row) = rows.next()? {
        let columns = WHEEL_STATS_COLUMNS
            .iter()
            .enumerate()
            .map(|(i, name)| Ok((*name, row.get::<_, Value>(i + 1)?)))
            .collect::<rusqlite::Result<Columns>>()?;
        laps.entry(row.get(0)?).or_default().push(columns);
    }
    Ok(laps)
}

/// The newest run of one session's laps in `earlier` with two green complete laps or more (else
/// the newest with one, a rough guide), and its last five, with the tank on them: of the player's
/// `car` alone when both it and the lap's are known. `session`: the current one's scoring row;
/// `last_run`: as `this_session` takes it.
fn fallback(
    earlier: &[EarlierLap],
    last_run: u64,
    session: Option<&Row>,
    car: Option<&str>,
) -> Option<Fallback> {
    let runs = earlier
        .chunk_by(EarlierLap::same_run)
        .rev()
        .map(|laps| {
            // Another car's pace and use say nothing of this one's
            let green = laps
                .iter()
                .filter(|earlier| car.zip(earlier.car.as_deref()).is_none_or(|(a, b)| a == b))
                .filter(|earlier| earlier.lap.complete && earlier.lap.green)
                .collect::<Vec<_>>();
            (&laps[0], green)
        })
        .collect::<Vec<_>>();
    let (first, green) = (runs.iter().find(|(_, green)| green.len() >= 2))
        .or_else(|| runs.iter().find(|(_, green)| green.len() == 1))?;
    let green = &green[green.len().saturating_sub(5)..];
    let tank = green.iter().rev().find_map(|earlier| earlier.tank_l);
    let laps = green
        .iter()
        .map(|earlier| earlier.lap.clone())
        .collect::<Vec<_>>();
    let mut label = first
        .session_type
        .clone()
        .unwrap_or_else(|| "earlier session".into());
    if let Some(number) = first.session_number {
        label.push_str(&format!(" {number}"));
    }
    if first.this_session(session, last_run) {
        label.push_str(", earlier in this session");
    }
    label.push_str(&format!(", {}", green_laps(laps.len())));
    Some(Fallback { laps, label, tank })
}

/// "1 green lap", "4 green laps"
fn green_laps(n: usize) -> String {
    format!("{n} green lap{}", if n == 1 { "" } else { "s" })
}

/// LMU reports tire_wear as the fraction REMAINING (1.0 = new) even though the schema says worn.
/// Decided from the data: if the value falls during a stint it's remaining. A lap in the pits says
/// nothing: new tyres go up either way.
fn wear_remaining(laps: &[Lap]) -> bool {
    for lap in laps.iter().filter(|lap| !lap.pit && !lap.refuelled) {
        if Lap::has_wear(&lap.wear_start) && Lap::has_wear(&lap.wear_end) {
            let d = (0..4)
                .filter_map(|w| Some(lap.wear_end[w]? - lap.wear_start[w]?))
                .collect::<Vec<_>>();
            let sum = d.iter().sum::<f64>();
            if !d.is_empty() && sum.abs() > 1e-4 {
                return sum < 0.0;
            }
        }
    }
    true
}

/// Candidates for finding and aligning corners. A full trace is checked separately: a race's
/// opening lap can supply geometry even when its run to the line excludes it from pace averages.
fn best_laps(laps: &[Lap]) -> Vec<&Lap> {
    let mut laps = laps
        .iter()
        .filter(|lap| lap.complete && !lap.pit && !lap.refuelled && lap.time.is_some())
        .collect::<Vec<_>>();
    laps.sort_by(|a, b| {
        a.invalid
            .cmp(&b.invalid)
            .then_with(|| b.green.cmp(&a.green))
            .then_with(|| a.time.partial_cmp(&b.time).unwrap_or(Ordering::Equal))
    });
    laps
}

/// The preferred representative lap, including invalidated evidence if necessary.
fn best_lap(laps: &[Lap]) -> Option<&Lap> {
    best_laps(laps).first().copied()
}

/// A trace with usable braking zones, preferring clean laps over invalidated laps.
fn best_seen_lap<'a>(
    conn: &Connection,
    vehicle: i64,
    laps: &'a [Lap],
    length: f64,
    allow_invalid: bool,
) -> rusqlite::Result<Option<(&'a Lap, Trace)>> {
    for lap in best_laps(laps)
        .into_iter()
        .filter(|lap| allow_invalid || !lap.invalid)
    {
        let trace = Trace::read(conn, vehicle, lap, length)?;
        if trace.ok && !trace.braking_zones().is_empty() {
            return Ok(Some((lap, trace)));
        }
    }
    Ok(None)
}

/// Whether a row's lap distance `d` can follow the furthest one so far on its lap. The first rows of
/// a lap can still carry the old lap's distance, and a car waiting on the grid or in its pit box can
/// be just short of the line; a car joining midway really does start far on.
pub(super) fn believable(top: f64, d: f64, length: f64) -> bool {
    match top > 0.0 {
        true => d - top <= length * IMPOSSIBLE_JUMP,
        false => d <= length * FIRST_DISTANCE,
    }
}

/// When the car crossed the line after its lap's timer started, if it drove a run to the line
/// under the lap's number before a full circuit (RaceRoom's opening lap). The first wrap of the
/// lap distance the car was seen driving up to decides (before it, stale rows of the old lap's
/// distance are only a lead-in); the crossing's interpolated between the rows either side of the
/// line.
///
/// A full circuit after the wrap, under the same number, makes the lap longer than one, unless
/// the rows before the wrap are only the old lap's distance: the car must be seen advancing to
/// the line for a while after the timer started. Until a circuit's done, the wrap is the lap's
/// end (the distance can wrap before the lap number does) unless the timer was seen starting
/// just short of the line and the car advancing to it.
pub(super) fn line_crossing_after_start(
    samples: &[Sample],
    start: Option<f64>,
    length: f64,
) -> Option<f64> {
    let start = start?;
    let rows = samples
        .iter()
        .filter_map(|sample| Some((sample.lap_distance?, sample.session_time?)))
        .collect::<Vec<_>>();
    // One pass, however many lead-ins: the rows since the last one, the furthest believable
    // distance among them (as the trace believes distances), and whether they advanced
    let mut from = 0;
    let mut top = 0.0f64;
    let mut advanced = false;
    for (i, &(d, t)) in rows.iter().enumerate() {
        if i > from {
            let (before_d, before_t) = rows[i - 1];
            if before_d > length * FIRST_DISTANCE && d <= length * SEEN_FROM_THE_START {
                let (first_d, first_t) = rows[from];
                let approached = first_d > length * FIRST_DISTANCE
                    && advanced
                    && before_t - start > LINE_APPROACH_SECONDS;
                // Not a stale row after the first either
                let drove_to_line = top > length * FIRST_DISTANCE;
                if approached || drove_to_line {
                    // Round the lap, not a distance back and forth at the line: through
                    // mid-lap, and on to where a lap's last rows are (a sparse recording can
                    // miss its last few per cent)
                    let after = &rows[i..];
                    let circuit_after = after
                        .iter()
                        .position(|(d, _)| (length * 0.25..=length * 0.75).contains(d))
                        .is_some_and(|mid| {
                            after[mid..]
                                .iter()
                                .any(|(d, _)| *d > length * FIRST_DISTANCE)
                        });
                    if !circuit_after && !(approached && first_t <= start + START_OBSERVED_SECONDS)
                    {
                        return None;
                    }
                    let distance = (length - before_d).max(0.0);
                    return Some(if distance + d > 0.0 {
                        before_t + (t - before_t) * distance / (distance + d)
                    } else {
                        t
                    });
                }
                // Only the old lap's distance: the lap goes on from the wrap
                from = i;
                top = 0.0;
                advanced = false;
            } else if d > before_d {
                advanced = true;
            }
        }
        let d = d.min(length);
        if believable(top, d, length) {
            top = top.max(d);
        }
    }
    None
}

/// What temperatures rose by in one corner section, for one wheel.
#[derive(Clone, Copy, Default)]
struct Rises {
    /// Tyre surface, brake: each by what the car was doing (braking, off the throttle, full
    /// throttle)
    by_phase: [[f64; 3]; 2],
    /// Rises without pedal data to tell what the car was doing
    other: [f64; 2],
    last: [Option<f64>; 2],
}

/// Traffic observed in one corner section (non-pit samples only).
#[derive(Clone, Debug, Default)]
struct CornerTraffic {
    min_gap_ahead_s: Option<f64>,
    /// Share of non-pit corner samples with gap < [`CORNER_TRAFFIC_S`]
    traffic_share: Option<f64>,
    /// Count of non-pit samples evaluated and those within [`TRAFFIC_CLOSE_S`] (1 s)
    non_pit_samples: usize,
    close_1s_samples: usize,
    /// Class of the nearest non-pit car ahead when `min_gap_ahead_s < TRAFFIC_CLASS_GAP_S`
    traffic_class: Option<String>,
}

/// A lap being recorded.
struct LapBuild {
    lap: i64,
    first_id: i64,
    last_id: i64,
    start: Option<f64>,
    invalid: bool,
    pit: bool,
    /// Under a full course yellow at some point, known once it's over
    caution: bool,
    top_speed: Option<f64>,
    fuel_start: Option<f64>,
    energy_start: Option<f64>,
    fuel_end: Option<f64>,
    energy_end: Option<f64>,
    gap_ahead_end: Option<f64>,
    gap_behind_end: Option<f64>,
    /// Non-pit-lane samples with a reported `gap_to_car_ahead`, and those < 1 s
    car_gap_samples: usize,
    close_ahead_samples: usize,
    /// Closest non-pit-lane positive `gap_to_car_ahead` seen on the lap (s)
    min_gap_ahead: Option<f64>,
    samples: Vec<Sample>,
    /// Each tyre's wear on the lap's first and last rows with wheels: opponents' are throttled
    wear: Option<[[Option<f64>; 4]; 2]>,
    /// By wheel, over its rows so far
    heat: [HeatSums; 4],
    /// The observed opening crossing, once enough evidence distinguishes it from a late wrap.
    line_crossing: Option<f64>,
    /// The furthest believable lap distance so far
    top: f64,
    /// The furthest lap distance of its rows
    furthest: Option<f64>,
    /// A row's been in the middle of the lap (as `length` has it): the car's been round more than
    /// a run to the line
    mid_lap: bool,
    /// When its distance first went round past the line, before any row in the middle of the lap
    first_wrap: Option<f64>,
    /// When its distance last went round past the line
    last_wrap: Option<f64>,
    /// Its rows have a hole a circuit could have gone unseen in: rows without a distance say
    /// nothing of where it went
    hole: bool,
    /// When its last row with a distance was
    seen_at: Option<f64>,
    /// The track's length, as the layout the rows were added with has it
    length: Option<f64>,
    /// What's been written of each corner's pass: how many of its marks the car has passed
    marks_passed: Vec<u8>,
    /// The next distance at which something of a pass can be written
    next_mark: f64,
    /// By corner, by wheel
    rises: Vec<[Rises; 4]>,
    /// Per-corner traffic cached when passes are written (preserves class/gap if a rival later pits)
    corner_traffic: Vec<Option<CornerTraffic>>,
    /// Pit-lane entry/exit fuel, energy, and stopped time span on this lap
    pit_span: Option<PitSpan>,
}

impl LapBuild {
    fn new(sample: &Sample, lap: i64, layout: Option<&Layout>) -> Self {
        let corners = layout.map_or(0, |layout| layout.corners.len());
        Self {
            lap,
            first_id: sample.id,
            last_id: sample.id,
            start: None,
            invalid: false,
            pit: false,
            caution: false,
            top_speed: None,
            fuel_start: sample.fuel,
            energy_start: sample.energy,
            fuel_end: None,
            energy_end: None,
            gap_ahead_end: None,
            gap_behind_end: None,
            car_gap_samples: 0,
            close_ahead_samples: 0,
            min_gap_ahead: None,
            samples: Vec::new(),
            wear: None,
            heat: Default::default(),
            line_crossing: None,
            top: 0.0,
            furthest: None,
            mid_lap: false,
            first_wrap: None,
            last_wrap: None,
            hole: false,
            seen_at: None,
            length: None,
            marks_passed: vec![0; corners],
            next_mark: layout.map_or(f64::INFINITY, |layout| next_mark(layout, 0.0)),
            rises: vec![[Rises::default(); 4]; corners],
            corner_traffic: vec![None; corners],
            pit_span: None,
        }
    }

    fn add(&mut self, sample: &Sample, length: Option<f64>) {
        self.last_id = sample.id;
        if let (Some(t), Some(_)) = (sample.session_time, sample.lap_distance) {
            self.hole |= self.seen_at.is_some_and(|before| t - before > TRAIL_HOLE);
            self.seen_at = Some(t);
        }
        if sample
            .lap_start
            .is_some_and(|start| !self.start.is_some_and(|s| s >= start))
        {
            self.start = sample.lap_start;
        }
        self.invalid |= sample.invalid;
        self.pit |= sample.in_pit;
        if sample.in_pit {
            let stopped_t = sample
                .speed
                .filter(|s| *s < feed::STOPPED_MS)
                .and(sample.session_time);
            match &mut self.pit_span {
                None => {
                    self.pit_span = Some(PitSpan {
                        entry_id: sample.id,
                        exit_id: sample.id,
                        fuel_in: sample.fuel,
                        fuel_out: sample.fuel,
                        energy_in: sample.energy,
                        energy_out: sample.energy,
                        stopped_first_t: stopped_t,
                        stopped_last_t: stopped_t,
                    });
                }
                Some(span) => {
                    if sample.id < span.entry_id {
                        span.entry_id = sample.id;
                        span.fuel_in = sample.fuel;
                        span.energy_in = sample.energy;
                    }
                    if sample.id > span.exit_id {
                        span.exit_id = sample.id;
                        span.fuel_out = sample.fuel;
                        span.energy_out = sample.energy;
                    }
                    if let Some(t) = stopped_t {
                        span.stopped_first_t = Some(span.stopped_first_t.map_or(t, |m| m.min(t)));
                        span.stopped_last_t = Some(span.stopped_last_t.map_or(t, |m| m.max(t)));
                    }
                }
            }
        }
        if sample
            .speed
            .is_some_and(|speed| !self.top_speed.is_some_and(|top| top >= speed))
        {
            self.top_speed = sample.speed;
        }
        self.fuel_end = sample.fuel;
        self.energy_end = sample.energy;
        self.gap_ahead_end = sample.gap_ahead;
        self.gap_behind_end = sample.gap_behind;
        if !sample.in_pit && sample.has_car_gap {
            self.car_gap_samples += 1;
            if let Some(gap) = sample.car_gap_ahead {
                self.min_gap_ahead = Some(self.min_gap_ahead.map_or(gap, |m| m.min(gap)));
                if gap < crate::engineer::strategy::calibration::TRAFFIC_CLOSE_S {
                    self.close_ahead_samples += 1;
                }
            }
        }
        self.samples.push(*sample);
        if let Some(d) = sample.lap_distance {
            self.furthest = Some(self.furthest.map_or(d, |furthest| furthest.max(d)));
        }
        if length.is_some() {
            self.length = length;
        }
        if let (Some(d), Some(length)) = (sample.lap_distance, length) {
            let d = d.min(length);
            self.mid_lap |= (length * 0.25..=length * 0.75).contains(&d);
            // The last row `line_crossing_after_start` can use: a row without a distance or a
            // time can't hide a wrap from the check
            let previous = self
                .samples
                .iter()
                .rev()
                .skip(1)
                .find(|s| s.lap_distance.is_some() && s.session_time.is_some());
            let wrapped = d <= length * SEEN_FROM_THE_START
                && previous
                    .and_then(|before| before.lap_distance)
                    .is_some_and(|before_d| before_d > length * FIRST_DISTANCE);
            if wrapped {
                if self.first_wrap.is_none() && !self.mid_lap {
                    self.first_wrap = sample.session_time;
                }
                self.last_wrap = sample.session_time.or(self.last_wrap);
            }
            // Inspect only a possible wrap or the point where a post-wrap circuit becomes
            // complete enough to identify a late-recorded opening lap. Avoid rescanning per row.
            if self.line_crossing.is_none()
                && previous.is_some_and(|before| {
                    before.lap_distance.is_some_and(|before_d| {
                        (before_d > length * FIRST_DISTANCE && d <= length * SEEN_FROM_THE_START)
                            || (before_d <= length * FIRST_DISTANCE && d > length * FIRST_DISTANCE)
                    })
                })
            {
                self.line_crossing = line_crossing_after_start(&self.samples, self.start, length);
            }
            if self.line_crossing.is_some_and(|crossing| {
                previous
                    .and_then(|s| s.session_time)
                    .is_some_and(|before| crossing > before)
                    && sample.session_time.is_some_and(|now| crossing <= now)
            }) {
                self.top = 0.0;
                self.rises.fill([Rises::default(); 4]);
                self.marks_passed.fill(0);
                self.corner_traffic.fill(None);
                self.car_gap_samples = 0;
                self.close_ahead_samples = 0;
                self.min_gap_ahead = None;
                if !sample.in_pit && sample.has_car_gap {
                    self.car_gap_samples = 1;
                    if let Some(gap) = sample.car_gap_ahead {
                        self.min_gap_ahead = Some(gap);
                        if gap < crate::engineer::strategy::calibration::TRAFFIC_CLOSE_S {
                            self.close_ahead_samples = 1;
                        }
                    }
                }
                self.next_mark = 0.0;
            }
            if believable(self.top, d, length) {
                self.top = self.top.max(d);
            }
        }
    }

    /// Takes in the wheels of the row last added.
    fn add_wheels(&mut self, wheels: &[WheelRow; 4]) {
        let wear = wheels.map(|wheel| wheel.wear);
        self.wear.get_or_insert([wear; 2])[1] = wear;
        for (sums, wheel) in self.heat.iter_mut().zip(wheels) {
            sums.add(wheel);
        }
    }

    /// Whether any of it was driven during one of `cautions` (see `Stream::cautions`).
    fn overlaps(&self, cautions: &[(f64, f64)]) -> bool {
        let mut times = self.samples.iter().filter_map(|s| s.session_time);
        let Some(first) = times.next() else {
            return false;
        };
        let last = times.next_back().unwrap_or(first);
        cautions
            .iter()
            .any(|(from, until)| *from < last && *until > first)
    }

    /// How long it took, when it ended and what it used, `next` being the lap after it (if it's
    /// finished): consumption runs from the start of this lap to the start of the next (or else to
    /// its last row).
    fn timing(&self, next: Option<&LapBuild>) -> Timing {
        // With laps missing after it, the next lap's start says nothing about this one
        let next_lap = next.filter(|next| next.lap == self.lap + 1);
        let (fuel_1, energy_1) = match (next, next_lap) {
            (None, _) => (self.fuel_end, self.energy_end),
            (Some(_), Some(next)) => (next.fuel_start, next.energy_start),
            (Some(_), None) => (None, None),
        };
        let fuel_used = self.fuel_start.zip(fuel_1).map(|(a, b)| a - b);
        let energy_used = self.energy_start.zip(energy_1).map(|(a, b)| a - b);
        let next_start = next_lap.and_then(|next| next.start).filter(|s| *s != 0.0);
        let time = next_start
            .zip(self.start)
            .map(|(next, start)| next - start)
            .filter(|time| *time > 0.0);
        let end = match time {
            Some(_) => next_start,
            None => self.samples.last().and_then(|sample| sample.session_time),
        };
        Timing {
            next_lap: next_lap.is_some(),
            time,
            end,
            fuel_used,
            energy_used,
            refuelled: fuel_used.is_some_and(|f| f < -0.5)
                || energy_used.is_some_and(|v| v < -0.01),
        }
    }

    fn span(&self, next: Option<&LapBuild>) -> LapSpan {
        let timing = self.timing(next);
        LapSpan {
            lap: self.lap,
            start: self.start,
            end: timing.end,
            stopped: self.pit || timing.refuelled,
        }
    }

    /// Whether rows came before the lap's start. A car can drive under a lap's number before its
    /// timer runs (RaceRoom's first lap starts with the session's clock, wherever the car is):
    /// those rows aren't the lap's, and would cover distance it never drove.
    fn has_rows_before_start(&self) -> bool {
        self.start.is_some_and(|start| {
            // A row without a time says nothing: the rows after it do
            self.samples
                .iter()
                .find_map(|sample| sample.session_time)
                .is_some_and(|t| t < start - LAP_START_SLACK)
        })
    }

    /// Whether its rows go back to when its timer started: none of it went unseen.
    fn seen_from_start(&self) -> bool {
        self.start.is_some_and(|start| {
            self.first_seen()
                .is_some_and(|(t, _)| t <= start + START_OBSERVED_SECONDS)
        })
    }

    /// When and where (in metres) it was first seen: rows without a distance say nothing of
    /// where it was.
    fn first_seen(&self) -> Option<(f64, f64)> {
        self.samples
            .iter()
            .find_map(|sample| sample.session_time.zip(sample.lap_distance))
    }

    /// Where it was first seen, as a share of the lap (as `length` has it).
    fn first_share(&self) -> Option<f64> {
        let length = self.length?;
        self.first_seen().map(|(_, d)| d / length)
    }

    /// When it crossed the line after a run to it, as far as is known: the crossing
    /// `line_crossing_after_start` found, or else, seen from its start, the first time its
    /// distance went round past the line (which that leaves undecided until a circuit's done when
    /// the run was short, or began further back than the lap's last part).
    fn crossed(&self) -> Option<f64> {
        self.line_crossing
            .or(self.first_wrap.filter(|_| self.seen_from_start()))
    }

    /// Whether its rows are past its crossing of the line by longer than the lap count can lag
    /// the distance: still under its number, the circuit after the run to the line is the lap's.
    fn stayed_past_its_crossing(&self) -> bool {
        // A wrap `line_crossing_after_start` left undecided, in the lap's first moments: its first
        // rows can still carry the old lap's distance, which is no crossing to have stayed past
        let crossing = self.line_crossing.or(self.crossed().filter(|wrap| {
            self.start
                .is_some_and(|start| wrap - start > LINE_APPROACH_SECONDS)
        }));
        crossing.is_some_and(|crossing| {
            self.samples
                .last()
                .and_then(|sample| sample.session_time)
                .is_some_and(|t| t - crossing > LINE_APPROACH_SECONDS)
        })
    }

    /// Whether it was only a run to the line, from the grid behind it: seen from its start, from
    /// the last part of the lap, never round to the middle of it nor on under its number after
    /// crossing the line, with no hole in its rows (up to `next`, when the lap after it started) a
    /// circuit could have gone unseen in.
    fn only_a_run_to_the_line(&self, next: Option<f64>) -> bool {
        let unbroken = !self.hole
            && self
                .seen_at
                .zip(next)
                .is_none_or(|(last, next)| next - last <= TRAIL_HOLE);
        unbroken
            && self.seen_from_start()
            && !self.mid_lap
            && !self.stayed_past_its_crossing()
            && self
                .first_share()
                .is_some_and(|share| share > FIRST_DISTANCE)
    }

    /// The lap again from its start, without the rows before it (see `has_rows_before_start`).
    /// Its rows' wheels are read again too: the start may arrive in a later telemetry chunk.
    fn restarted(self, conn: &Connection, layout: Option<&Layout>) -> rusqlite::Result<Self> {
        let start = self.start.unwrap_or(f64::NEG_INFINITY) - LAP_START_SLACK;
        let mut kept = self
            .samples
            .iter()
            .skip_while(|sample| sample.session_time.is_none_or(|t| t < start))
            .copied()
            .collect::<Vec<_>>();
        // The row that said when the lap started is the lap's, whatever the clocks say
        if kept.is_empty() {
            kept.extend(self.samples.last().copied());
        }
        let wheels = wheel_rows(conn, kept[0].id, kept.last().unwrap().id)?;
        let mut build = LapBuild::new(&kept[0], self.lap, layout);
        // Earlier retained rows may not carry the start yet; the replay must know it at the
        // first crossing so geometry and temperature sections reset there.
        build.start = self.start;
        build.line_crossing =
            layout.and_then(|layout| line_crossing_after_start(&kept, self.start, layout.length));
        for sample in &kept {
            build.add(sample, layout.map(|layout| layout.length));
            if let Some(wheels) = wheels.get(&sample.id) {
                build.add_wheels(wheels);
                if let Some(layout) = layout.filter(|_| sample.is_player) {
                    add_rises(&mut build, layout, wheels, sample);
                }
            }
        }
        Ok(build)
    }

    /// The lap as it stands, `next` being the lap after it (if it's finished).
    /// When `states` is `Some`, uses the stream's sequentially-read `car_state` history instead of
    /// querying `recording.car_state`.
    fn lap(
        &self,
        conn: &Connection,
        vehicle: i64,
        next: Option<&LapBuild>,
        previous_impact: Option<f64>,
        states: Option<&[CarStatePoint]>,
        track_length: Option<f64>,
    ) -> rusqlite::Result<Lap> {
        let (impact, track_limit_steps) = match states {
            Some(states) => {
                let i = states.partition_point(|s| s.telemetry_id <= self.last_id);
                match i.checked_sub(1).map(|idx| states[idx]) {
                    Some(s) => (s.last_impact_time, s.track_limits_steps),
                    None => (None, None),
                }
            }
            None => {
                let state = car_state(conn, vehicle, self.last_id)?;
                (
                    state.as_ref().and_then(|s| s.f("last_impact_time")),
                    state.as_ref().and_then(|s| s.i("track_limits_steps")),
                )
            }
        };
        let [wear_start, wear_end] = self.wear.unwrap_or_default();
        let Timing {
            next_lap,
            time,
            end,
            fuel_used,
            energy_used,
            refuelled,
        } = self.timing(next);
        let complete = next.is_some();
        // A car joining midway used a fraction of a lap's fuel. The lap has to start near the line
        // and get back round: first rows of the old lap's distance don't count, and near the line
        // an estimated distance can wrap before the lap number does
        let seen_from_the_start = self.furthest.is_none_or(|furthest| {
            let mut rest = self
                .samples
                .iter()
                .filter_map(|sample| sample.lap_distance)
                .skip_while(|d| *d > furthest * FIRST_DISTANCE);
            rest.next()
                .is_some_and(|d| d <= furthest * SEEN_FROM_THE_START)
                && rest.any(|d| d >= furthest * FIRST_DISTANCE)
        });
        // The length the lap's traces are built with: the layout's, or else the session's, as
        // corners are found with; the lap's own furthest distance only without either. The
        // session's is the epoch's: until its first scoring, there's none
        let length = match self.length.or(track_length) {
            Some(length) => Some(length),
            None => active_epoch(conn)
                .and_then(|epoch| {
                    scalar::<f64>(
                        conn,
                        "SELECT track_length FROM session WHERE id >= ?1 ORDER BY id DESC LIMIT 1",
                        [epoch.session_from],
                    )
                })
                .ok()
                .flatten()
                .filter(|length| *length > 0.0)
                .or(self.furthest),
        };
        let extended = length.is_some_and(|length| {
            line_crossing_after_start(&self.samples, self.start, length).is_some()
        });
        Ok(Lap {
            lap: self.lap,
            first_id: self.first_id,
            last_id: self.last_id,
            start: self.start,
            end,
            time,
            complete,
            invalid: self.invalid,
            pit: self.pit,
            refuelled,
            contact: impact.is_some_and(|impact| impact > 0.0) && impact != previous_impact,
            // A pit lap is an in or out lap: the pit lane flag was set at some point during the lap
            green: next_lap
                && seen_from_the_start
                && !extended
                && !self.pit
                && !self.caution
                && !refuelled,
            impact,
            track_limit_steps,
            top_speed: self.top_speed,
            fuel_start: self.fuel_start,
            fuel_end: self.fuel_end,
            fuel_used,
            energy_start: self.energy_start,
            energy_end: self.energy_end,
            energy_used,
            gap_ahead_end: self.gap_ahead_end,
            gap_behind_end: self.gap_behind_end,
            min_gap_ahead: self.min_gap_ahead,
            close_ahead_share: (self.car_gap_samples > 0)
                .then(|| self.close_ahead_samples as f64 / self.car_gap_samples as f64),
            slower_cars_lapped: 0,
            faster_cars_passed_by: 0,
            same_class_close: false,
            corner_same_class_close: false,
            wear_start,
            wear_end,
            pit_span: self.pit_span,
        })
    }
}

/// One `car_state` row kept in memory per car so lap impact / track-limit checks never jump back
/// to cold `BONOVFS1` chunks.
#[derive(Clone, Copy, Debug)]
struct CarStatePoint {
    telemetry_id: i64,
    last_impact_time: Option<f64>,
    track_limits_steps: Option<i64>,
}

/// One car's laps.
#[derive(Default)]
struct Car {
    finished: Vec<Lap>,
    /// Over, but the next lap's start time isn't in yet: the first rows of a lap can still carry
    /// the old one
    waiting: Option<LapBuild>,
    current: Option<LapBuild>,
    /// The last impact as of the last finished lap
    last_impact: Option<f64>,
    /// Wear has been seen to count up, and the life already written was put right
    wear_counts_up: bool,
    /// Its stints as its rows were last written with
    stints: Vec<Segment>,
    /// Where it's been lately, for the gaps on track
    trail: Trail,
    /// Its latest telemetry row with wheels: opponents' are throttled
    wheels_id: Option<i64>,
    /// Sequentially streamed `car_state` rows in this session, sorted by `telemetry_id`
    states: Vec<CarStatePoint>,
    /// True once `Stream::apply_telemetry` has tracked `car_state` sequentially for this car
    states_tracked: bool,
    /// Braking zones of this car's best clean lap (`(lap_number, length, zones)`), computed in
    /// memory when the lap finished to avoid `Trace::read` cold-chunk scans in `calibrate`
    best_zones: Option<(i64, f64, Vec<(f64, f64)>)>,
    /// Quiet windows of this car's latest complete lap (`(lap_number, length, windows)`), for
    /// `refresh_windows` without re-reading `telemetry`
    latest_windows: Option<(i64, f64, TrackWindows)>,
}

/// One point on a car's trail: session time, lap distance, and whether it was in the pit lane.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TrailPoint {
    t: f64,
    d: f64,
    in_pit: bool,
}

/// Where a car has been lately: `(t, d, in_pit)`, oldest first, at most a row every `TRAIL_STEP`
/// and going back `TRAIL_SPAN`; and whether a row since it was last cleared came without a speed
/// (with one on every row, it was seen moving on every row).
#[derive(Default)]
struct Trail(std::collections::VecDeque<TrailPoint>, bool);

/// Seconds between the rows a trail keeps: enough to place a car to a few metres between them
const TRAIL_STEP: f64 = 0.1;
/// Seconds a trail goes back: past half a lap of the slowest car on the longest track, for the
/// gaps on track (a race gap can need up to a lap: without it, there's none)
const TRAIL_SPAN: f64 = 600.0;
/// Seconds between two rows past which where the car went between them isn't known
const TRAIL_HOLE: f64 = 5.0;
/// Metres a car's distance can step back between two rows and still be the same car driving on:
/// further is a reset or a tow, and the trail before it isn't where it drove to here
const TRAIL_JITTER: f64 = 50.0;
/// Metres a second no car drives: a step this fast is a reset or a tow
const TRAIL_TELEPORT: f64 = 150.0;
/// Metres a second below which a car is taken as stopped: how long ago a stopped car was somewhere
/// behind it only says how long it's been stopped
const MOVING: f64 = 5.0;
/// Seconds slower than `MOVING` that make a stop on a trail, rather than a row's short step
const CRAWL: f64 = 1.0;

impl Trail {
    fn push(&mut self, sample: &Sample) {
        // Stopped (on the grid, after a spin, in its pit box): how long ago it was somewhere
        // before then says how long it stopped, not how far ahead it is. Whatever else the row
        // is missing
        if sample.speed.is_some_and(|v| v < MOVING) {
            self.0.clear();
            self.1 = false;
            return;
        }
        // A row without a speed, kept or not: it wasn't seen moving then
        let unclocked = sample.speed.is_none();
        let (Some(t), Some(d)) = (sample.session_time, sample.lap_distance) else {
            self.1 |= unclocked;
            return;
        };
        if !(t.is_finite() && d.is_finite()) {
            self.1 |= unclocked;
            return;
        }
        match self.0.back() {
            // Back in time: another session, or the file started over
            Some(last) if t < last.t - 1.0 => {
                self.0.clear();
                self.1 = false;
            }
            Some(last) if t < last.t + TRAIL_STEP => {
                self.1 |= unclocked;
                return;
            }
            _ => {}
        }
        self.1 |= unclocked;
        self.0.push_back(TrailPoint {
            t,
            d,
            in_pit: sample.in_pit,
        });
        while self
            .0
            .front()
            .is_some_and(|first| first.t < t - TRAIL_SPAN)
        {
            self.0.pop_front();
        }
    }

    /// Seconds before `now` the car was last at `spot` metres into the lap, `at` being where it is
    /// now. `None` when its rows don't show it driving through there: a hole in them, a reset or a
    /// tow, a stop (or a crawl) on the way, or too short a trail.
    fn since_at(&self, now: f64, at: f64, spot: f64, length: f64) -> Option<f64> {
        // Rows from well after now: the trail is of another session's clock, which the stream
        // hasn't caught up to the end of yet
        if self.0.back().is_some_and(|p| p.t > now + TRAIL_HOLE) {
            return None;
        }
        self.walk_back(
            self.0.iter().rev().skip_while(|p| p.t > now).copied(),
            now,
            (now, at),
            spot,
            length,
            false,
            f64::INFINITY,
        )
    }

    /// Seconds before `now` this car passed `spot` (up to `max_gap`), requiring the car to be on
    /// track (`in_pit == false`) at `now` and along the path back to `spot`. Works at any `now`
    /// still inside the trail, so corner-exit and lap-finish lookups agree.
    fn gap_ahead_at(&self, now: f64, spot: f64, length: f64, max_gap: f64) -> Option<f64> {
        if self.0.is_empty() || !length.is_finite() || length <= 0.0 {
            return None;
        }
        let idx = self.0.partition_point(|p| p.t <= now);
        let (start_t, start_d, walk_from) = if idx > 0 && idx < self.0.len() {
            let (lo, hi) = (self.0[idx - 1], self.0[idx]);
            let dt = hi.t - lo.t;
            if dt > TRAIL_HOLE || lo.in_pit || hi.in_pit {
                return None;
            }
            let step = (hi.d - lo.d).rem_euclid(length);
            let d = if dt <= 0.0 {
                lo.d
            } else if step <= length / 2.0 {
                if step > TRAIL_TELEPORT * dt + TRAIL_JITTER {
                    return None;
                }
                (lo.d + step * (now - lo.t) / dt).rem_euclid(length)
            } else if length - step <= TRAIL_JITTER {
                // Small distance jitter back: hold lo.d
                lo.d
            } else {
                return None;
            };
            (now, d, idx)
        } else if idx == self.0.len() {
            let lo = self.0[idx - 1];
            let dt = now - lo.t;
            if dt > TRAIL_HOLE || lo.in_pit {
                return None;
            }
            // If `now` is slightly ahead of this car's newest sample (frame interleaving), project
            // gently forward over up to 0.25 s using the last segment's speed
            let d = if dt > 0.0 && dt <= 0.25 && idx >= 2 {
                let prev = self.0[idx - 2];
                let pdt = lo.t - prev.t;
                let step = (lo.d - prev.d).rem_euclid(length);
                if pdt > 0.0 && pdt <= TRAIL_HOLE && step <= length / 2.0 && !prev.in_pit {
                    let speed = (step / pdt).clamp(0.0, TRAIL_TELEPORT);
                    (lo.d + speed * dt).rem_euclid(length)
                } else {
                    lo.d
                }
            } else {
                lo.d
            };
            let start_t = if dt <= 0.25 { now } else { lo.t };
            let walk_from = if dt <= 0.25 { idx } else { idx - 1 };
            (start_t, d, walk_from)
        } else {
            return None;
        };
        // Quick early-out: car must be ahead of `spot` (within half a lap)
        let ahead_m = (start_d - spot).rem_euclid(length);
        if ahead_m > length / 2.0 {
            return None;
        }
        // Almost level at `spot` (e.g. side-by-side nose ahead): 0 s gap
        if ahead_m < 1e-6 && (now - start_t).abs() <= max_gap {
            return Some((now - start_t).max(0.0));
        }
        let gap = self.walk_back(
            self.0.range(..walk_from).rev().copied(),
            now,
            (start_t, start_d),
            spot,
            length,
            true,
            max_gap,
        )?;
        (gap >= 0.0 && gap <= max_gap).then_some(gap)
    }

    /// Whether this car was on track (`!in_pit`) within `SIDE_BY_SIDE_M` of `spot` at `now`
    /// (handles distance jitter when two cars are side-by-side and `gap_to_car_ahead ≈ 0`).
    fn side_by_side_at(&self, now: f64, spot: f64, length: f64) -> Option<f64> {
        if self.0.is_empty() || !length.is_finite() || length <= 0.0 {
            return None;
        }
        let idx = self.0.partition_point(|p| p.t <= now);
        let p = match (idx.checked_sub(1).and_then(|i| self.0.get(i)), self.0.get(idx)) {
            (Some(lo), Some(hi)) if hi.t - lo.t <= TRAIL_HOLE && !lo.in_pit && !hi.in_pit => {
                if (now - lo.t) <= (hi.t - now) {
                    *lo
                } else {
                    *hi
                }
            }
            (Some(lo), _) if now - lo.t <= 0.5 && !lo.in_pit => *lo,
            (_, Some(hi)) if hi.t - now <= 0.5 && !hi.in_pit => *hi,
            _ => return None,
        };
        let delta = (p.d - spot).rem_euclid(length);
        let dist = delta.min(length - delta);
        (dist <= SIDE_BY_SIDE_M).then_some(dist)
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_back(
        &self,
        older_points: impl Iterator<Item = TrailPoint>,
        now: f64,
        start: (f64, f64),
        spot: f64,
        length: f64,
        require_non_pit: bool,
        max_gap: f64,
    ) -> Option<f64> {
        let mut newer = start;
        // Seconds back and metres on (back counting against) from now. Between any two rows a
        // car drives no further than `TRAIL_TELEPORT` a second, and moving no less than `MOVING`
        // a second, however small the steps between: further is a reset or a tow, and less a
        // stop, a crawl or the car going backwards, whatever speed its rows say (a speed isn't a
        // direction). Either give or take a `TRAIL_JITTER` only once: a distance that's put right
        // is out by as much at most, however many times it's put right. So, by each row so far,
        // the least of metres on less the most a car drives, and the most of metres on less the
        // least a moving car does
        let (mut back, mut on_since) = (0.0, 0.0);
        let (mut least, mut most) = (0.0f64, 0.0f64);
        // Without a speed on every row, the steps (seconds, metres on) of the latest CRAWL's
        // worth, sliding along the trail: slower than a moving car over any one of those is a
        // stop, however its distance jittered. A row's speed says it wasn't stopped
        let mut window = std::collections::VecDeque::new();
        let mut crawl = (0.0, 0.0);
        for older in older_points {
            if require_non_pit && older.in_pit {
                return None;
            }
            let dt = newer.0 - older.t;
            if dt > TRAIL_HOLE {
                return None;
            }
            if dt <= 0.0 {
                continue;
            }
            if max_gap.is_finite() && now - newer.0 > max_gap {
                return None;
            }
            let step = (newer.1 - older.d).rem_euclid(length);
            if step > length / 2.0 {
                // A step back: the distance jittering passes nothing, a jump back breaks the trail
                if length - step > TRAIL_JITTER {
                    return None;
                }
            }
            let on = if step > length / 2.0 {
                step - length
            } else {
                step
            };
            (back, on_since) = (back + dt, on_since + on);
            let (fastest, slowest) = (on_since - TRAIL_TELEPORT * back, on_since - MOVING * back);
            if fastest - least > TRAIL_JITTER || most - slowest > TRAIL_JITTER {
                return None;
            }
            (least, most) = (least.min(fastest), most.max(slowest));
            // Without a speed on every row to say it wasn't stopped, a stop within a second
            if self.1 {
                window.push_back((dt, on));
                crawl = (crawl.0 + dt, crawl.1 + on);
                while window
                    .front()
                    .is_some_and(|&(first, _)| window.len() > 1 && crawl.0 - first >= CRAWL)
                {
                    let (first, first_on) = window.pop_front().unwrap_or_default();
                    crawl = (crawl.0 - first, crawl.1 - first_on);
                }
                if crawl.0 >= CRAWL && crawl.1 < MOVING * crawl.0 {
                    return None;
                }
            }
            if step > 0.0 && step <= length / 2.0 {
                let into = (spot - older.d).rem_euclid(length);
                if into <= step {
                    return Some(now - (older.t + dt * into / step));
                }
            }
            newer = (older.t, older.d);
        }
        None
    }
}

impl Car {
    /// Every lap so far, the one being recorded too.
    fn laps(
        &self,
        conn: &Connection,
        vehicle: i64,
        track_length: Option<f64>,
    ) -> rusqlite::Result<Vec<Lap>> {
        let mut laps = self.finished.clone();
        let mut impact = self.last_impact;
        let states = self.states_tracked.then_some(self.states.as_slice());
        if let Some(waiting) = &self.waiting {
            let lap = waiting.lap(
                conn,
                vehicle,
                self.current.as_ref(),
                impact,
                states,
                track_length,
            )?;
            if lap.impact.is_some_and(|i| i != 0.0) {
                impact = lap.impact;
            }
            laps.push(lap);
        }
        if let Some(current) = &self.current {
            laps.push(current.lap(conn, vehicle, None, impact, states, track_length)?);
        }
        Ok(laps)
    }

    /// When every lap so far was driven, and which were stops: all its stints need.
    fn spans(&self) -> Vec<LapSpan> {
        let mut spans = self.finished.iter().map(Lap::span).collect::<Vec<_>>();
        if let Some(waiting) = &self.waiting {
            spans.push(waiting.span(self.current.as_ref()));
        }
        if let Some(current) = &self.current {
            spans.push(current.span(None));
        }
        spans
    }

    /// A row of an earlier lap than the one under way that's only a late one of a lap just ended,
    /// not another car in the slot.
    fn is_late_row(&self, sample: &Sample, lap: i64) -> bool {
        let same = |start: Option<f64>| sample.lap_start.is_none_or(|s| Some(s) == start);
        self.waiting
            .as_ref()
            .is_some_and(|waiting| waiting.lap == lap && same(waiting.start))
            || self
                .finished
                .last()
                .is_some_and(|finished| finished.lap == lap && same(finished.start))
    }
}

// --------------------------------------------------------------------------- drivers and stints

/// When a lap was driven, and whether it was a stop: all a car's stints need of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LapSpan {
    pub lap: i64,
    pub start: Option<f64>,
    pub end: Option<f64>,
    /// In the pit lane at some point, or refuelled
    pub stopped: bool,
}

/// What a lap took and used, as `LapBuild::timing` works it out.
struct Timing {
    /// The lap after it is the next one, not one further on
    next_lap: bool,
    time: Option<f64>,
    end: Option<f64>,
    fuel_used: Option<f64>,
    energy_used: Option<f64>,
    refuelled: bool,
}

/// Someone the standings named as a car's driver.
struct Driver {
    vehicle: i64,
    name: String,
    first_seen: f64,
    last_seen: f64,
    /// Another car took the slot: they were in the one that left
    gone: bool,
}

/// A spell of one driver in a car, from the first standings row naming them to the last.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Run {
    pub driver: i64,
    pub first: f64,
    pub last: f64,
    /// The standings row first naming them, if it's known which
    pub standing_id: Option<i64>,
}

/// The session's drivers. A name is all the simulator gives, so a driver is a name in a car: the
/// same name in another car is someone else.
#[derive(Default)]
struct Drivers {
    ids: HashMap<(i64, String), i64>,
    /// By id, from 1
    known: Vec<Driver>,
    /// By car, who drove it in turn
    runs: HashMap<i64, Vec<Run>>,
    /// By car, when another car took the slot: standings from before then are the last one's
    replaced: HashMap<i64, f64>,
}

impl Drivers {
    /// The standings name `name` the car's driver at `t`. Whether that starts a spell.
    fn seen(&mut self, vehicle: i64, name: &str, t: f64, standing_id: i64) -> bool {
        if self
            .replaced
            .get(&vehicle)
            .is_some_and(|replaced| t < *replaced)
        {
            return false;
        }
        let next = self.known.len() as i64 + 1;
        let id = *self.ids.entry((vehicle, name.to_owned())).or_insert(next);
        if id == next {
            self.known.push(Driver {
                vehicle,
                name: name.to_owned(),
                first_seen: t,
                last_seen: t,
                gone: false,
            });
        }
        let driver = &mut self.known[(id - 1) as usize];
        driver.first_seen = driver.first_seen.min(t);
        driver.last_seen = driver.last_seen.max(t);
        let runs = self.runs.entry(vehicle).or_default();
        match runs.last_mut() {
            Some(run) if run.driver == id => {
                run.last = run.last.max(t);
                false
            }
            _ => {
                runs.push(Run {
                    driver: id,
                    first: t,
                    last: t,
                    standing_id: Some(standing_id),
                });
                true
            }
        }
    }

    /// Another car took the slot at `t`: what the standings said before then was the last one's,
    /// read or still to be read. A spell going on past it (the same name in the new car) is the
    /// new one's from then on.
    fn replaced(&mut self, vehicle: i64, t: f64) {
        self.replaced.insert(vehicle, t);
        let runs = self.runs.entry(vehicle).or_default();
        runs.retain(|run| run.last >= t);
        for run in runs.iter_mut().filter(|run| run.first < t) {
            run.first = t;
            run.standing_id = None;
        }
        // When each driver staying was first seen in the new car
        let mut staying = HashMap::new();
        for run in runs.iter() {
            let first = staying.entry(run.driver).or_insert(run.first);
            *first = run.first.min(*first);
        }
        let known = &mut self.known;
        self.ids.retain(|(car, _), id| {
            let driver = &mut known[(*id - 1) as usize];
            match (*car == vehicle, staying.get(id)) {
                (false, _) => true,
                (true, Some(first)) => {
                    driver.first_seen = *first;
                    true
                }
                // Named again, they're someone new
                (true, None) => {
                    driver.gone = true;
                    false
                }
            }
        });
    }

    fn runs(&self, vehicle: i64) -> &[Run] {
        self.runs.get(&vehicle).map_or(&[], Vec::as_slice)
    }
}

/// A stint's id goes with its car and number: the same as long as no stint is found to have begun
/// before it.
#[derive(Default)]
struct StintIds(HashMap<(i64, i64), i64>);

impl StintIds {
    fn get(&mut self, vehicle: i64, number: i64) -> i64 {
        let next = self.0.len() as i64 + 1;
        *self.0.entry((vehicle, number)).or_insert(next)
    }
}

/// How a stint began.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct StintStart {
    pub reason: &'static str,
    /// A stop's out lap: laps before it are the stint before's
    pub lap: Option<i64>,
    /// When it began, as observed: at the line between a stop's in and out laps, or between the
    /// last sighting of the driver before and the first of the next (the standings don't say just
    /// when they swapped)
    pub from: Option<f64>,
    pub to: Option<f64>,
    /// Someone else took over: which side of it a lap is on goes by when it was driven
    pub by_time: bool,
    /// The standings row first naming the new driver
    pub standing_id: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Side {
    Before,
    After,
    Across,
    Unknown,
}

impl StintStart {
    /// Where a stretch of lap `lap`, driven from `from` to `to`, is from this start.
    fn side(&self, lap: i64, from: Option<f64>, to: Option<f64>) -> Side {
        if self.by_time {
            return match (self.from, self.to, from, to) {
                (Some(start), _, _, Some(to)) if to <= start => Side::Before,
                (_, Some(end), Some(from), _) if from >= end => Side::After,
                (Some(_), Some(_), Some(_), Some(_)) => Side::Across,
                _ => Side::Unknown,
            };
        }
        match self.lap {
            Some(first) if lap < first => Side::Before,
            Some(_) => Side::After,
            None => Side::Unknown,
        }
    }
}

/// What a stint was on course for when last worked out while current, and which stint that was:
/// its number can change, when another is found to have begun before it.
struct Saved {
    start: StintStart,
    columns: Columns,
}

impl Saved {
    /// Whether it was worked out for this stint, whatever its number is now: when it began says
    /// which it is, though who drove it may only be known later.
    fn is(&self, stint: &Segment) -> bool {
        let (a, b) = (&self.start, &stint.start);
        (a.lap, a.from, a.to) == (b.lap, b.from, b.to)
    }
}

/// What a refresh of the tables works out once for all of them.
#[derive(Default)]
struct Fresh {
    stints: CarStints,
    /// Each car's laps, as read for it
    laps: HashMap<i64, Vec<Lap>>,
    /// What each car's current stint is on course for, and whether that's worth keeping once it's
    /// over: not from the pits, where it's being refuelled
    projections: HashMap<i64, (Columns, bool)>,
    /// The player's earlier session's laps, for a baseline the current one hasn't the laps for
    fallback: Option<Fallback>,
}

/// One of a car's stints.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Segment {
    pub id: i64,
    pub number: i64,
    pub driver: Option<i64>,
    pub start: StintStart,
}

/// Where a lap, or a stretch of one, belongs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Place {
    /// Wholly in this stint, by index
    Stint(usize),
    /// Across the start of one
    Across,
    /// There's no telling: when it was driven isn't known
    Unknown,
}

/// Where each of the laps belongs.
fn places(laps: &[Lap], stints: &[Segment]) -> Vec<Place> {
    laps.iter()
        .map(|lap| place(stints, lap.lap, lap.start, lap.end))
        .collect()
}

pub(super) fn place(stints: &[Segment], lap: i64, from: Option<f64>, to: Option<f64>) -> Place {
    if stints.is_empty() {
        return Place::Unknown;
    }
    let (mut index, mut unknown) = (0, false);
    for (i, stint) in stints.iter().enumerate().skip(1) {
        match stint.start.side(lap, from, to) {
            Side::After => index = i,
            Side::Before => {}
            Side::Across => return Place::Across,
            Side::Unknown => unknown = true,
        }
    }
    match unknown {
        true => Place::Unknown,
        false => Place::Stint(index),
    }
}

/// `stint_id` and `stint_boundary`: NULL and 1 across the start of a stint, NULL and 0 when there's
/// no telling.
fn stint_columns(stints: &[Segment], lap: i64, from: Option<f64>, to: Option<f64>) -> [Value; 2] {
    match place(stints, lap, from, to) {
        Place::Stint(i) => [Value::Integer(stints[i].id), flag(false)],
        Place::Across => [Value::Null, flag(true)],
        Place::Unknown => [Value::Null, flag(false)],
    }
}

/// When a corner pass was driven: from the start of its section to the end, or to the corner's
/// exit until the car gets there.
fn pass_span(
    entered: Option<f64>,
    exited: Option<f64>,
    total: Option<f64>,
) -> (Option<f64>, Option<f64>) {
    (entered, entered.zip(total).map(|(e, t)| e + t).or(exited))
}

/// A car's stints, with who drove each, from its laps and the drivers the standings named. A stop
/// starts one at the line between its in and out laps (leaving the garage isn't one), and so does
/// someone else taking over: during a stop, that's the same new stint.
pub(super) fn segment(spans: &[LapSpan], runs: &[Run]) -> Vec<(Option<i64>, StintStart)> {
    struct Stop {
        start: StintStart,
        /// From the start of its in lap to the end of its last lap in the pits
        window: Option<(f64, f64)>,
        driver: Option<i64>,
    }
    if spans.is_empty() && runs.is_empty() {
        return Vec::new();
    }
    let mut stops = Vec::new();
    // Leaving the garage isn't a stop
    let mut stopped = true;
    for (i, span) in spans.iter().enumerate() {
        // Both the in lap and the out lap show the pit lane when it crosses the line
        if span.stopped
            && !stopped
            && let Some(next) = spans.get(i + 1)
        {
            let at = next.start.or(span.end);
            let last = spans[i..]
                .iter()
                .take_while(|span| span.stopped)
                .last()
                .unwrap_or(span);
            stops.push(Stop {
                start: StintStart {
                    reason: "pit stop",
                    lap: Some(next.lap),
                    from: at,
                    to: at,
                    by_time: false,
                    standing_id: None,
                },
                window: span.start.or(span.end).zip(last.end),
                driver: None,
            });
        }
        stopped = span.stopped;
    }

    let mut starts = Vec::new();
    for pair in runs.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        let (from, to) = (before.last, after.first);
        let stop = stops.iter_mut().find(|stop| {
            stop.window
                .is_some_and(|(start, end)| from <= end && to >= start)
        });
        match stop {
            Some(stop) => {
                let start = &mut stop.start;
                start.reason = "pit stop and driver change";
                start.from = Some(start.from.map_or(from, |f| f.min(from)));
                start.to = Some(start.to.map_or(to, |t| t.max(to)));
                start.by_time = true;
                start.standing_id = after.standing_id;
                stop.driver = Some(after.driver);
            }
            None => starts.push((
                Some(after.driver),
                StintStart {
                    reason: "driver change",
                    lap: None,
                    from: Some(from),
                    to: Some(to),
                    by_time: true,
                    standing_id: after.standing_id,
                },
            )),
        }
    }
    starts.extend(stops.into_iter().map(|stop| (stop.driver, stop.start)));
    starts.sort_by(|(_, a), (_, b)| {
        let at = |start: &StintStart| start.from.unwrap_or(f64::INFINITY);
        at(a).total_cmp(&at(b))
    });

    let first_lap = spans.first().and_then(|span| span.start.or(span.end));
    let first_seen = runs.first().map(|run| run.first);
    let from = match (first_lap, first_seen) {
        (Some(lap), Some(seen)) => Some(lap.min(seen)),
        (lap, seen) => lap.or(seen),
    };
    let mut driver = runs.first().map(|run| run.driver);
    let mut stints = vec![(
        driver,
        StintStart {
            reason: "first seen",
            lap: spans.first().map(|span| span.lap),
            from,
            to: from,
            by_time: false,
            standing_id: runs.first().and_then(|run| run.standing_id),
        },
    )];
    for (new_driver, start) in starts {
        driver = new_driver.or(driver);
        stints.push((driver, start));
    }
    stints
}

fn numbered(
    vehicle: i64,
    stints: Vec<(Option<i64>, StintStart)>,
    ids: &mut StintIds,
) -> Vec<Segment> {
    stints
        .into_iter()
        .zip(1..)
        .map(|((driver, start), number)| Segment {
            id: ids.get(vehicle, number),
            number,
            driver,
            start,
        })
        .collect()
}

/// Works out the car's stints again, and if they've changed, which of them its laps and corner
/// passes are in.
fn resegment(
    conn: &Connection,
    vehicle: i64,
    car: &mut Car,
    runs: &[Run],
    ids: &mut StintIds,
) -> rusqlite::Result<()> {
    let spans = car.spans();
    let stints = numbered(vehicle, segment(&spans, runs), ids);
    if stints == car.stints {
        return Ok(());
    }
    // Until its rows are all right: a failure leaves every one to be put right next time
    car.stints.clear();
    for span in &spans {
        let [id, across] = stint_columns(&stints, span.lap, span.start, span.end);
        conn.prepare_cached(
            "UPDATE lap_stats SET stint_id = ?, stint_boundary = ? WHERE vehicle_id = ? AND lap = ?",
        )?
        .execute(params![id, across, vehicle, span.lap])?;
        if let Place::Stint(_) = place(&stints, span.lap, span.start, span.end) {
            conn.prepare_cached(
                "UPDATE corner_passes SET stint_id = ?, stint_boundary = ? \
                 WHERE vehicle_id = ? AND lap = ?",
            )?
            .execute(params![id, across, vehicle, span.lap])?;
            continue;
        }
        // Each pass by when it was driven
        for r in rows(
            conn,
            "SELECT turn_index, entered_at_s, exited_at_s, total_s FROM corner_passes \
             WHERE vehicle_id = ? AND lap = ?",
            params![vehicle, span.lap],
        )? {
            let (from, to) = pass_span(r.f("entered_at_s"), r.f("exited_at_s"), r.f("total_s"));
            let [id, across] = stint_columns(&stints, span.lap, from, to);
            conn.prepare_cached(
                "UPDATE corner_passes SET stint_id = ?, stint_boundary = ? \
                 WHERE vehicle_id = ? AND lap = ? AND turn_index = ?",
            )?
            .execute(params![id, across, vehicle, span.lap, r.i("turn_index")])?;
        }
    }
    // Only once its rows are right: a failure leaves them to be put right next time
    car.stints = stints;
    Ok(())
}

/// An official lap time, from the standings.
#[derive(Clone)]
struct Official {
    at: f64,
    /// `None`: none came, where that means the lap didn't count (see `Stream::judged`)
    time: Option<f64>,
    /// Each sector's time from the line on, as many as the session has
    sectors: Vec<Option<f64>>,
}

/// Replaces a lap's sector times with the official ones known.
fn write_lap_sectors(
    conn: &Connection,
    vehicle: i64,
    lap: i64,
    sectors: &[Option<f64>],
) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM lap_sector_stats WHERE vehicle_id = ? AND lap = ?")?
        .execute(params![vehicle, lap])?;
    for (sector, time) in sectors.iter().enumerate() {
        if time.is_none() {
            continue;
        }
        insert(
            conn,
            "lap_sector_stats",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("lap", Value::Integer(lap)),
                ("sector", Value::Integer(sector as i64 + 1)),
                ("time_s", real(*time)),
            ],
        )?;
    }
    Ok(())
}

/// A turn's place on the lap, and the section of the lap it's measured over: every lap is split
/// at fixed boundaries, so passes compare across laps and cars, and add up to the lap time.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Corner {
    pub name: String,
    pub direction: Option<&'static str>,
    pub scale: Option<i64>,
    pub boundary: f64,
    pub start: f64,
    pub apex: f64,
    pub end: f64,
    pub next_boundary: f64,
    /// Where the corner ends for the pass: its end, if it's within the section
    pub exit: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Layout {
    pub length: f64,
    pub source: &'static str,
    pub corners: Vec<Corner>,
}

/// The fixed sections of a lap. The first starts at the line and the last ends at it, so a pass
/// only ever needs its own lap's rows. A boundary between two turns is halfway from the end of one
/// to the start of the next, so braking falls in the next turn's section, and between the apexes
/// when turns overlap.
pub(super) fn layout(mut turns: Vec<Turn>, length: f64, source: &'static str) -> Layout {
    turns.sort_by(|a, b| a.apex.partial_cmp(&b.apex).unwrap_or(Ordering::Equal));
    let boundaries = (0..turns.len())
        .map(|k| match k {
            0 => 0.0,
            k => {
                let (before, turn) = (&turns[k - 1], &turns[k]);
                let from = match before.apex < before.end && before.end <= turn.apex {
                    true => before.end,
                    false => before.apex,
                };
                let to = match from <= turn.start && turn.start < turn.apex {
                    true => turn.start,
                    false => turn.apex,
                };
                (from + to) / 2.0
            }
        })
        .collect::<Vec<_>>();
    let corners = turns
        .iter()
        .enumerate()
        .map(|(k, turn)| {
            let next_boundary = boundaries.get(k + 1).copied().unwrap_or(length);
            Corner {
                name: turn.label.clone(),
                direction: turn.direction,
                scale: turn.scale,
                boundary: boundaries[k],
                start: turn.start,
                apex: turn.apex,
                end: turn.end,
                next_boundary,
                exit: match turn.apex < turn.end && turn.end <= next_boundary {
                    true => turn.end,
                    false => next_boundary,
                },
            }
        })
        .collect();
    Layout {
        length,
        source,
        corners,
    }
}

/// The distances at which more of a corner's pass can be written: its exit (the row appears), the
/// end of its section, and the end of the search for the throttle.
fn marks(corner: &Corner, length: f64) -> [f64; 3] {
    [
        corner.exit,
        corner.next_boundary,
        (corner.exit + THROTTLE_SEARCH).min(length),
    ]
}

fn next_mark(layout: &Layout, top: f64) -> f64 {
    layout
        .corners
        .iter()
        .flat_map(|corner| marks(corner, layout.length))
        .filter(|mark| *mark > top)
        .fold(f64::INFINITY, f64::min)
}

/// What's needed to write a lap.
struct Writer<'a> {
    conn: &'a Connection,
    layout: Option<&'a Layout>,
    track_length: Option<f64>,
    official: &'a HashMap<i64, Vec<Official>>,
    player: Option<i64>,
    /// The session's (see `Stream::wetness`)
    wetness: &'a [(f64, Option<f64>)],
    rain: &'a [(f64, Option<f64>)],
    compounds: &'a HashMap<i64, Vec<Fitted>>,
    classes: &'a HashMap<i64, String>,
}

/// Closest non-pit car ahead of `(t, d)` within `max_gap` seconds, from the cars' in-memory trails.
fn nearest_non_pit_car(
    cars: &BTreeMap<i64, Car>,
    vehicle: i64,
    t: f64,
    d: f64,
    length: f64,
    max_gap: f64,
) -> Option<(f64, i64)> {
    cars.iter()
        .filter(|&(&other, _)| other != vehicle)
        .filter_map(|(&other, car)| {
            Some((car.trail.gap_ahead_at(t, d, length, max_gap)?, other))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

/// Class of the closest moving non-pit car ahead of `(t, d)` matching LMU's `reported_gap`.
/// Returns `None` when no moving non-pit trail matches (e.g. dodging a spun/stopped car).
fn nearest_non_pit_class(
    cars: &BTreeMap<i64, Car>,
    classes: &HashMap<i64, String>,
    vehicle: i64,
    t: f64,
    d: f64,
    length: f64,
    reported_gap: f64,
) -> Option<String> {
    let max_gap = (reported_gap + LMU_TRAIL_MATCH_TOL_S)
        .min(TRAFFIC_CLASS_GAP_S + LMU_TRAIL_MATCH_TOL_S);
    let best = cars
        .iter()
        .filter(|&(&other, _)| other != vehicle)
        .filter_map(|(&other, car)| {
            let g = car.trail.gap_ahead_at(t, d, length, max_gap)?;
            ((g - reported_gap).abs() <= LMU_TRAIL_MATCH_TOL_S).then_some((g, other))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, other)| other);
    if let Some(other) = best {
        return classes.get(&other).cloned();
    }
    // Side-by-side tie-breaker: distance jitter when `gap_to_car_ahead` is near zero
    if reported_gap < 0.25 {
        let alongside = cars
            .iter()
            .filter(|&(&other, _)| other != vehicle)
            .filter_map(|(&other, car)| {
                Some((car.trail.side_by_side_at(t, d, length)?, other))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, other)| other);
        if let Some(other) = alongside {
            return classes.get(&other).cloned();
        }
    }
    None
}

/// Median of finite values.
fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(match values.len() % 2 == 1 {
        true => values[mid],
        false => 0.5 * (values[mid - 1] + values[mid]),
    })
}

/// Median lap time (s) per named `vehicle_class`, preferring green non-pit laps and falling back
/// to all complete non-pit laps.
fn class_paces<'a>(
    cars: &BTreeMap<i64, Car>,
    classes: &'a HashMap<i64, String>,
) -> HashMap<&'a str, f64> {
    // Fast path: single-class races never compare inter-class pace
    let mut first_class: Option<&str> = None;
    let mut multiclass = false;
    for class in classes.values().map(String::as_str).filter(|c| !c.is_empty()) {
        match first_class {
            None => first_class = Some(class),
            Some(first) if first != class => {
                multiclass = true;
                break;
            }
            _ => {}
        }
    }
    if !multiclass {
        return HashMap::new();
    }
    let mut green: HashMap<&'a str, Vec<f64>> = HashMap::new();
    let mut all: HashMap<&'a str, Vec<f64>> = HashMap::new();
    for (&vehicle, car) in cars {
        let Some(class) = classes.get(&vehicle).map(String::as_str) else {
            continue;
        };
        for lap in &car.finished {
            if !lap.complete || lap.pit {
                continue;
            }
            let Some(t) = lap.time.filter(|t| t.is_finite() && *t > 0.0) else {
                continue;
            };
            all.entry(class).or_default().push(t);
            if lap.green && !lap.invalid {
                green.entry(class).or_default().push(t);
            }
        }
    }
    let mut paces = HashMap::new();
    for (class, mut times) in all {
        let pace = green
            .get_mut(class)
            .and_then(|g| median_f64(g))
            .or_else(|| median_f64(&mut times));
        if let Some(pace) = pace {
            paces.insert(class, pace);
        }
    }
    paces
}

/// Relative class pace: `Less` when `a` is faster than `b`, `Greater` when `b` is faster,
/// `Equal` when same class or within `CLASS_PACE_RATIO`.
fn class_order(paces: &HashMap<&str, f64>, a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    match (paces.get(a), paces.get(b)) {
        (Some(&pa), Some(&pb)) if pa < pb * CLASS_PACE_RATIO => Ordering::Less,
        (Some(&pa), Some(&pb)) if pb < pa * CLASS_PACE_RATIO => Ordering::Greater,
        _ => Ordering::Equal,
    }
}

/// S/F crossing traffic facts for one completed non-pit lap of `vehicle`:
/// `(slower_cars_lapped, faster_cars_passed_by, sf_same_class_close)`.
fn lap_crossings(
    cars: &BTreeMap<i64, Car>,
    classes: &HashMap<i64, String>,
    vehicle: i64,
    lap: &Lap,
    paces: &HashMap<&str, f64>,
    detached_current: Option<(i64, &LapBuild)>,
) -> (i64, i64, bool) {
    if !lap.complete || lap.pit {
        return (0, 0, false);
    }
    let (Some(s), Some(e)) = (lap.start, lap.end) else {
        return (0, 0, false);
    };
    if !(s.is_finite() && e.is_finite() && e > s) {
        return (0, 0, false);
    }
    let close_s = crate::engineer::strategy::calibration::TRAFFIC_CLOSE_S;
    let own_class = classes.get(&vehicle).map(String::as_str);
    let mut slower_lapped = 0i64;
    let mut faster_passed_by = 0i64;
    let mut close_at_start = false;
    let mut close_at_end = false;

    for (&other_id, other_car) in cars {
        if other_id == vehicle {
            continue;
        }
        let other_class = classes.get(&other_id).map(String::as_str);
        let other_cur = match detached_current {
            Some((id, cur)) if id == other_id => Some(cur),
            _ => other_car.current.as_ref(),
        };
        // Same-class (or unclassed single-class) close at both S/F crossings of this lap
        if own_class == other_class {
            for ol in other_car.finished.iter().rev() {
                if ol.end.is_some_and(|oe| oe < s - 30.0)
                    && ol.start.is_some_and(|os| os < s - 30.0)
                {
                    break;
                }
                if ol.pit {
                    continue;
                }
                if let Some(t) = ol.start {
                    if s >= t && s - t < close_s {
                        close_at_start = true;
                    }
                    if e >= t && e - t < close_s {
                        close_at_end = true;
                    }
                }
                if let Some(t) = ol.end {
                    if s >= t && s - t < close_s {
                        close_at_start = true;
                    }
                    if e >= t && e - t < close_s {
                        close_at_end = true;
                    }
                }
            }
            if let Some(cur) = other_cur
                && !cur.pit
                && let Some(t) = cur.start
            {
                if s >= t && s - t < close_s {
                    close_at_start = true;
                }
                if e >= t && e - t < close_s {
                    close_at_end = true;
                }
            }
            continue;
        }
        let (Some(oc), Some(tc)) = (own_class, other_class) else {
            continue;
        };
        match class_order(paces, oc, tc) {
            Ordering::Less => {
                // Own class is faster: did we overtake `other_id` during [s, e]?
                let mut finished_overlap = false;
                for ol in other_car.finished.iter().rev() {
                    if ol.end.is_some_and(|oe| oe <= e - 30.0) {
                        break;
                    }
                    if ol.complete
                        && !ol.pit
                        && ol.start.is_some_and(|os| os < s)
                        && ol.end.is_some_and(|oe| oe > e)
                    {
                        finished_overlap = true;
                        break;
                    }
                }
                if finished_overlap {
                    slower_lapped += 1;
                } else if other_car.waiting.is_none()
                    && let Some(cur) = other_cur
                    && !cur.pit
                    && cur.start.is_some_and(|os| os < s)
                    && cur.seen_at.is_some_and(|seen| {
                        seen >= e
                            || (seen >= e - 2.0
                                && cur
                                    .samples
                                    .last()
                                    .and_then(|x| x.lap_distance)
                                    .zip(cur.length)
                                    .is_none_or(|(d, len)| d < len * 0.97))
                    })
                {
                    // Slower car started its lap before `s` and is still on track behind us at `e`
                    slower_lapped += 1;
                }
            }
            Ordering::Greater => {
                // Other class is faster: did `other_id` lap us during [s, e]?
                let mut passed = false;
                for ol in other_car.finished.iter().rev() {
                    if ol.end.is_some_and(|oe| oe <= s - 30.0) {
                        break;
                    }
                    if ol.complete
                        && !ol.pit
                        && ol.start.is_some_and(|os| os > s)
                        && ol.end.is_some_and(|oe| oe < e)
                    {
                        passed = true;
                        break;
                    }
                }
                if passed {
                    faster_passed_by += 1;
                }
            }
            Ordering::Equal => {}
        }
    }
    (
        slower_lapped,
        faster_passed_by,
        close_at_start && close_at_end,
    )
}

/// Reconciles S/F crossing counts on already-finished laps of other cars whose span overlaps
/// `[s, e]` of a lap that just completed (so slower cars completing after faster cars finalize
/// exact counts and trigger `feed` updates when needed).
#[allow(clippy::too_many_arguments)]
fn reconcile_overlapping_laps(
    conn: &Connection,
    cars: &mut BTreeMap<i64, Car>,
    classes: &HashMap<i64, String>,
    paces: &HashMap<&str, f64>,
    finished_vehicle: i64,
    s: f64,
    e: f64,
    detached_current: Option<(i64, &LapBuild)>,
) -> rusqlite::Result<()> {
    let mut updates: Vec<(i64, usize, i64, i64, bool)> = Vec::new();
    for (&other_id, other_car) in cars.iter() {
        if other_id == finished_vehicle {
            continue;
        }
        for (idx, ol) in other_car.finished.iter().enumerate().rev().take(4) {
            if ol.pit || !ol.complete {
                continue;
            }
            let Some((os, oe)) = ol.start.zip(ol.end) else {
                continue;
            };
            // Overlap (with small margin for S/F close checks)
            if oe < s - 2.0 || os > e + 2.0 {
                continue;
            }
            let (slower, faster, sf_close) =
                lap_crossings(cars, classes, other_id, ol, paces, detached_current);
            let same_class_close = ol.corner_same_class_close || sf_close;
            if (slower, faster, same_class_close)
                != (ol.slower_cars_lapped, ol.faster_cars_passed_by, ol.same_class_close)
            {
                updates.push((other_id, idx, slower, faster, same_class_close));
            }
        }
    }
    for (other_id, idx, slower, faster, same_class_close) in updates {
        let lap_no = {
            let lap = &mut cars.get_mut(&other_id).expect("car present").finished[idx];
            lap.slower_cars_lapped = slower;
            lap.faster_cars_passed_by = faster;
            lap.same_class_close = same_class_close;
            lap.lap
        };
        conn.prepare_cached(
            "UPDATE lap_stats SET slower_cars_lapped = ?, faster_cars_passed_by = ?, \
             same_class_close = ? WHERE vehicle_id = ? AND lap = ?",
        )?
        .execute(params![
            slower,
            faster,
            flag(same_class_close),
            other_id,
            lap_no
        ])?;
    }
    Ok(())
}

impl Writer<'_> {
    fn sample_added(
        &self,
        vehicle: i64,
        build: &mut LapBuild,
        stints: &[Segment],
        cars: &BTreeMap<i64, Car>,
    ) -> rusqlite::Result<()> {
        let Some(layout) = self.layout else {
            return Ok(());
        };
        if build.top < build.next_mark {
            return Ok(());
        }
        let trace = Trace::build(&build.samples, build.start, None, layout.length);
        self.write_passes(vehicle, build, layout, &trace, true, false, stints, cars)?;
        build.next_mark = next_mark(layout, build.top);
        Ok(())
    }

    /// Writes the passes `trace` adds something to.
    #[allow(clippy::too_many_arguments)]
    fn write_passes(
        &self,
        vehicle: i64,
        build: &mut LapBuild,
        layout: &Layout,
        trace: &Trace,
        reliable: bool,
        all: bool,
        stints: &[Segment],
        cars: &BTreeMap<i64, Car>,
    ) -> rusqlite::Result<()> {
        let top = trace.d.last().copied().unwrap_or(0.0);
        for (k, corner) in layout.corners.iter().enumerate() {
            let passed = marks(corner, layout.length)
                .into_iter()
                .filter(|mark| *mark <= top)
                .count() as u8;
            if top < corner.exit || !(all || passed > build.marks_passed[k]) {
                continue;
            }
            build.marks_passed[k] = passed;
            self.write_pass(vehicle, build, layout, k, trace, reliable, stints, cars)?;
        }
        Ok(())
    }

    /// Computes traffic metrics for corner `k` over non-pit-lane samples in `seen`.
    fn corner_traffic(
        &self,
        vehicle: i64,
        build: &LapBuild,
        layout: &Layout,
        k: usize,
        trace: &Trace,
        seen: std::ops::Range<usize>,
        cars: &BTreeMap<i64, Car>,
    ) -> CornerTraffic {
        let close_1s = crate::engineer::strategy::calibration::TRAFFIC_CLOSE_S;
        let non_pit: Vec<usize> = seen.filter(|&i| !trace.pit[i]).collect();
        if non_pit.is_empty() {
            return CornerTraffic::default();
        }
        let cached = build.corner_traffic.get(k).and_then(|c| c.as_ref());
        let has_raw_gap =
            build.car_gap_samples > 0 || non_pit.iter().any(|&i| trace.car_gap_ahead[i].is_some());
        if has_raw_gap {
            let mut min: Option<(f64, usize)> = None;
            let mut close_1s_count = 0usize;
            let mut close_corner_count = 0usize;
            for &i in &non_pit {
                if let Some(g) = trace.car_gap_ahead[i] {
                    if min.is_none_or(|(mg, _)| g < mg) {
                        min = Some((g, i));
                    }
                    if g < close_1s {
                        close_1s_count += 1;
                    }
                    if g < CORNER_TRAFFIC_S {
                        close_corner_count += 1;
                    }
                }
            }
            let min_gap_ahead_s = min.map(|(g, _)| g);
            let traffic_share = Some(close_corner_count as f64 / non_pit.len() as f64);
            let traffic_class = min.filter(|(g, _)| *g < TRAFFIC_CLASS_GAP_S).and_then(
                |(g, min_idx)| {
                    if let Some(ahead_id) = trace.car_ahead_id[min_idx] {
                        self.classes.get(&ahead_id).cloned()
                    } else {
                        nearest_non_pit_class(
                            cars,
                            self.classes,
                            vehicle,
                            trace.t[min_idx],
                            trace.d[min_idx],
                            layout.length,
                            g,
                        )
                        .or_else(|| {
                            cached.and_then(|prev| {
                                prev.min_gap_ahead_s
                                    .is_some_and(|pg| (pg - g).abs() < 1e-6)
                                    .then(|| prev.traffic_class.clone())
                                    .flatten()
                            })
                        })
                    }
                },
            );
            return CornerTraffic {
                min_gap_ahead_s,
                traffic_share,
                non_pit_samples: non_pit.len(),
                close_1s_samples: close_1s_count,
                traffic_class,
            };
        }

        // RaceRoom fallback: `gap_to_car_ahead` is NULL; measure via `Trail::gap_ahead_at`
        let sampled: Vec<usize> = if non_pit.len() <= 40 {
            non_pit.clone()
        } else {
            let mut out = Vec::with_capacity(42);
            let mut last_t = f64::NEG_INFINITY;
            for &i in &non_pit {
                if trace.t[i] - last_t >= 0.25 {
                    out.push(i);
                    last_t = trace.t[i];
                }
            }
            if out.last() != non_pit.last() {
                out.push(*non_pit.last().unwrap());
            }
            out
        };
        let mut any_car_ahead_id = false;
        let mut min: Option<(f64, i64)> = None;
        let mut close_1s_count = 0usize;
        let mut close_corner_count = 0usize;
        for &i in &sampled {
            let (t, d) = (trace.t[i], trace.d[i]);
            let found = if let Some(ahead_id) = trace.car_ahead_id[i] {
                any_car_ahead_id = true;
                cars.get(&ahead_id)
                    .and_then(|c| c.trail.gap_ahead_at(t, d, layout.length, TRAIL_FALLBACK_MAX_GAP_S))
                    .map(|g| (g, ahead_id))
            } else {
                nearest_non_pit_car(cars, vehicle, t, d, layout.length, TRAIL_FALLBACK_MAX_GAP_S)
            };
            if let Some((g, ahead_id)) = found {
                if min.is_none_or(|(mg, _)| g < mg) {
                    min = Some((g, ahead_id));
                }
                if g < close_1s {
                    close_1s_count += 1;
                }
                if g < CORNER_TRAFFIC_S {
                    close_corner_count += 1;
                }
            }
        }
        if min.is_none()
            && let Some(prev) = cached.filter(|p| p.min_gap_ahead_s.is_some())
        {
            return prev.clone();
        }
        CornerTraffic {
            min_gap_ahead_s: min.map(|(g, _)| g),
            traffic_share: (any_car_ahead_id || min.is_some())
                .then(|| close_corner_count as f64 / sampled.len() as f64),
            non_pit_samples: sampled.len(),
            close_1s_samples: close_1s_count,
            traffic_class: min
                .filter(|(g, _)| *g < TRAFFIC_CLASS_GAP_S)
                .and_then(|(_, id)| self.classes.get(&id).cloned()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_pass(
        &self,
        vehicle: i64,
        build: &mut LapBuild,
        layout: &Layout,
        k: usize,
        trace: &Trace,
        reliable: bool,
        stints: &[Segment],
        cars: &BTreeMap<i64, Car>,
    ) -> rusqlite::Result<()> {
        let corner = &layout.corners[k];
        let top = trace.d.last().copied().unwrap_or(0.0);
        // The car joined after it: there's nothing to say about a corner it wasn't seen in
        if trace.seen(corner.boundary, corner.exit).is_empty() {
            return Ok(());
        }
        let metrics = trace.corner(corner.apex, corner.start, corner.exit);
        let entry = trace.span(corner.boundary, corner.apex);
        let apex_to_end = trace.span(corner.apex, corner.exit);
        let straight =
            (top >= corner.next_boundary).then(|| trace.span(corner.exit, corner.next_boundary));
        let (from, to) = (
            trace.index(corner.boundary),
            trace.index(corner.next_boundary.min(top)),
        );
        let (first_id, last_id) = (trace.id[from], trace.id[to]);
        let seen = trace.seen(corner.boundary, corner.next_boundary.min(top));
        let sample_count = seen.len();
        let traffic = self.corner_traffic(vehicle, build, layout, k, trace, seen, cars);
        if let Some(slot) = build.corner_traffic.get_mut(k) {
            *slot = Some(traffic.clone());
        }
        // Back to the section's start: a car joining midway through it never saw its entry
        let widest = trace.d[from..=to]
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .fold(trace.d[from] - corner.boundary, f64::max);
        let (entered, exited) = (trace.time_at(corner.boundary), trace.time_at(corner.exit));
        let section_end = trace.time_at(corner.next_boundary.min(top));
        let contact = match cars.get(&vehicle).filter(|car| car.states_tracked) {
            Some(car) => {
                let i = car.states.partition_point(|s| s.telemetry_id < first_id);
                let hit = car.states[i..]
                    .iter()
                    .take_while(|s| s.telemetry_id <= last_id)
                    .any(|s| {
                        s.last_impact_time
                            .is_some_and(|t| t >= entered && t <= section_end)
                    });
                hit.then_some(1i64)
            }
            None => scalar::<i64>(
                self.conn,
                "SELECT 1 FROM car_state WHERE vehicle_id = ? AND telemetry_id BETWEEN ? AND ? \
                 AND last_impact_time BETWEEN ? AND ? LIMIT 1",
                params![vehicle, first_id, last_id, entered, section_end],
            )?,
        };
        let is_player = self.player == Some(vehicle);
        let total = straight.map(|s| entry + apex_to_end + s);
        let (driven_from, driven_to) = pass_span(Some(entered), Some(exited), total);
        let [stint_id, boundary] = stint_columns(stints, build.lap, driven_from, driven_to);
        insert(
            self.conn,
            "corner_passes",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("lap", Value::Integer(build.lap)),
                ("turn_index", Value::Integer(k as i64 + 1)),
                ("stint_id", stint_id),
                ("stint_boundary", boundary),
                ("turn_name", Value::Text(corner.name.clone())),
                ("direction", text_or_null(corner.direction)),
                ("scale", integer(corner.scale)),
                ("first_id", Value::Integer(first_id)),
                ("last_id", Value::Integer(last_id)),
                ("entered_at_s", real(Some(entered))),
                ("exited_at_s", real(Some(exited))),
                ("boundary_m", real(Some(corner.boundary))),
                ("start_m", real(Some(corner.start))),
                ("apex_m", real(Some(corner.apex))),
                ("end_m", real(Some(corner.end))),
                ("next_boundary_m", real(Some(corner.next_boundary))),
                ("entry_s", real(Some(entry))),
                ("apex_to_end_s", real(Some(apex_to_end))),
                ("straight_s", real(straight)),
                ("total_s", real(total)),
                (
                    "brake_m_before_apex",
                    real(metrics.brake.map(|b| corner.apex - b)),
                ),
                ("min_speed_kmh", real(km_h(metrics.vmin))),
                ("min_speed_at_m", real(metrics.at_min)),
                ("exit_speed_kmh", real(km_h(metrics.vexit))),
                (
                    "throttle_on_m_after_apex",
                    real(metrics.throttle.map(|x| x - corner.apex)),
                ),
                ("gear_at_min", integer(metrics.gear)),
                (
                    "braking_source",
                    Value::Text(
                        match trace.has_pedals {
                            true => "pedal",
                            false => "deceleration",
                        }
                        .into(),
                    ),
                ),
                ("sample_count", Value::Integer(sample_count as i64)),
                (
                    "low_precision",
                    flag(
                        !reliable
                            || !is_player
                            || sample_count < FEW_SAMPLES
                            || widest > layout.length * WIDEST_GAP,
                    ),
                ),
                ("lap_invalid", flag(build.invalid)),
                ("in_pit", flag(trace.pit[from..=to].iter().any(|pit| *pit))),
                ("contact", flag(contact.is_some())),
                ("min_gap_ahead_s", real(traffic.min_gap_ahead_s)),
                ("traffic_share", real(traffic.traffic_share)),
                (
                    "traffic_class",
                    text_or_null(traffic.traffic_class.as_deref()),
                ),
            ],
        )?;
        if is_player {
            self.write_rises(vehicle, build, k)?;
        }
        Ok(())
    }

    fn write_rises(&self, vehicle: i64, build: &LapBuild, k: usize) -> rusqlite::Result<()> {
        for (wheel, rises) in build.rises[k].iter().enumerate() {
            let total = |kind: usize| rises.by_phase[kind].iter().sum::<f64>() + rises.other[kind];
            let phase = |kind: usize, phase: usize| real(Some(rises.by_phase[kind][phase]));
            insert(
                self.conn,
                "corner_pass_wheels",
                vec![
                    ("vehicle_id", Value::Integer(vehicle)),
                    ("lap", Value::Integer(build.lap)),
                    ("turn_index", Value::Integer(k as i64 + 1)),
                    ("wheel", Value::Integer(wheel as i64)),
                    ("surface_rise_c", real(Some(total(0)))),
                    ("surface_rise_braking_c", phase(0, 0)),
                    ("surface_rise_off_throttle_c", phase(0, 1)),
                    ("surface_rise_full_throttle_c", phase(0, 2)),
                    ("surface_end_c", real(rises.last[0])),
                    ("brake_rise_c", real(Some(total(1)))),
                    ("brake_rise_braking_c", phase(1, 0)),
                    ("brake_rise_off_throttle_c", phase(1, 1)),
                    ("brake_rise_full_throttle_c", phase(1, 2)),
                    ("brake_end_c", real(rises.last[1])),
                ],
            )?;
        }
        Ok(())
    }

    /// `lap` is over: its rows are written for good.
    fn finish(
        &self,
        vehicle: i64,
        cars: &mut BTreeMap<i64, Car>,
        mut build: LapBuild,
        next: Option<&LapBuild>,
    ) -> rusqlite::Result<()> {
        let mut lap = {
            let car = cars.get(&vehicle).expect("car present");
            let next_ref = next.or(car.waiting.as_ref());
            let states = car.states_tracked.then_some(car.states.as_slice());
            build.lap(
                self.conn,
                vehicle,
                next_ref,
                car.last_impact,
                states,
                self.track_length,
            )?
        };
        // Or it ended without an official time (see `Stream::settle_untimed`)
        let untimed = lap.start.zip(lap.time).is_some_and(|(start, time)| {
            self.official.get(&vehicle).is_some_and(|entries| {
                entries.iter().any(|official| {
                    official.time.is_none() && (official.at - (start + time)).abs() < OFFICIAL_MATCH
                })
            })
        });
        if untimed && lap.complete && !lap.pit {
            lap.invalid = true;
            build.invalid = true;
        }
        // Write corner passes first so corner-level traffic (class & RRRE trail fallback) is
        // finalized before rolling up into `lap_stats`.
        if let Some(layout) = self.layout {
            let trace = Trace::build(&build.samples, build.start, lap.time, layout.length);
            // Not always a lap to rely on (the car joined midway, say): what it did get to
            let reliable = trace.ok;
            self.write_passes(
                vehicle,
                &mut build,
                layout,
                &trace,
                reliable,
                true,
                &cars[&vehicle].stints,
                cars,
            )?;
        }
        // Roll up corner traffic into the lap (for RRRE gap fallback & LMU same-class close).
        let own_class = self.classes.get(&vehicle).map(String::as_str);
        if build.car_gap_samples == 0 {
            let mut total = 0usize;
            let mut close = 0usize;
            let mut min_gap: Option<f64> = None;
            let mut any_share = false;
            for ct in build.corner_traffic.iter().flatten() {
                if let Some(g) = ct.min_gap_ahead_s {
                    min_gap = Some(min_gap.map_or(g, |m| m.min(g)));
                }
                if ct.traffic_share.is_some() {
                    any_share = true;
                    total += ct.non_pit_samples;
                    close += ct.close_1s_samples;
                }
            }
            lap.min_gap_ahead = min_gap;
            lap.close_ahead_share = (any_share && total > 0).then(|| close as f64 / total as f64);
        }
        let close_1s = crate::engineer::strategy::calibration::TRAFFIC_CLOSE_S;
        let sample_same_class_close = if let Some(own) = own_class
            && build.car_gap_samples > 0
            && build.samples.iter().any(|s| !s.in_pit && s.car_ahead_id.is_some())
        {
            let mut total = 0usize;
            let mut same_close = 0usize;
            for s in &build.samples {
                if s.in_pit || !s.has_car_gap {
                    continue;
                }
                total += 1;
                if s.car_gap_ahead.is_some_and(|g| g < close_1s)
                    && s.car_ahead_id
                        .and_then(|id| self.classes.get(&id).map(String::as_str))
                        == Some(own)
                {
                    same_close += 1;
                }
            }
            total > 0 && (same_close as f64 / total as f64) >= SAME_CLASS_CLOSE_SHARE
        } else if let Some(own) = own_class {
            let mut total = 0usize;
            let mut same_close = 0usize;
            for ct in build.corner_traffic.iter().flatten() {
                total += ct.non_pit_samples;
                if ct.traffic_class.as_deref() == Some(own) {
                    same_close += ct.close_1s_samples;
                }
            }
            total > 0 && (same_close as f64 / total as f64) >= SAME_CLASS_CLOSE_SHARE
        } else {
            false
        };
        lap.corner_same_class_close = sample_same_class_close;

        // Cache braking zones (for `calibrate`) and quiet windows (for `refresh_windows`) from
        // the in-memory samples while `build` is still alive, avoiding later `Trace::read` scans.
        let mut cached_zones: Option<(f64, Vec<(f64, f64)>)> = None;
        let mut cached_windows: Option<(f64, TrackWindows)> = None;
        let whole_lap = lap.complete && !lap.pit && !lap.refuelled && lap.time.is_some();
        let cache_length = self
            .layout
            .map(|l| l.length)
            .or(self.track_length)
            .filter(|l| *l > 0.0);
        if whole_lap && let Some(length) = cache_length {
            let is_player = self.player == Some(vehicle);
            let is_clean = !lap.invalid && lap.green;
            if is_player || is_clean {
                let trace = Trace::build(&build.samples, build.start, lap.time, length);
                if trace.ok {
                    let zones = trace.braking_zones();
                    if is_player
                        && let Some(windows) = TrackWindows::from_trace(
                            length,
                            &trace.d,
                            &trace.t,
                            &trace.brake,
                            &trace.throttle,
                            &trace.v,
                            &zones,
                        )
                    {
                        cached_windows = Some((length, windows));
                    }
                    if is_clean {
                        cached_zones = Some((length, zones));
                    }
                }
            }
        }

        // Record the lap on `car`, then compute class-aware S/F crossings and write `lap_stats`.
        {
            let car = cars.get_mut(&vehicle).expect("car present");
            if lap.impact.is_some_and(|impact| impact != 0.0) {
                car.last_impact = lap.impact;
            }
            let lap_no = lap.lap;
            let lap_time = lap.time;
            // Only finished laps settle what the wear means
            car.finished.push(lap);
            if let Some((length, windows)) = cached_windows {
                car.latest_windows = Some((lap_no, length, windows));
            }
            if let Some((length, zones)) = cached_zones {
                let best_now = best_lap(&car.finished);
                if best_now.is_some_and(|b| b.lap == lap_no && b.time == lap_time) {
                    car.best_zones = Some((lap_no, length, zones));
                }
            }
            if !car.wear_counts_up && !wear_remaining(&car.finished) {
                car.wear_counts_up = true;
                self.conn.execute(
                    "UPDATE lap_wheel_stats SET life_start_pct = 100 - life_start_pct, \
                     life_end_pct = 100 - life_end_pct WHERE vehicle_id = ?",
                    [vehicle],
                )?;
            }
        }
        let detached_current = next.map(|cur| (vehicle, cur));
        let paces = class_paces(cars, self.classes);
        let (slower, faster, sf_close) = {
            let finished = cars[&vehicle].finished.last().expect("just pushed");
            lap_crossings(cars, self.classes, vehicle, finished, &paces, detached_current)
        };
        let (lap_start, lap_end) = {
            let car = cars.get_mut(&vehicle).expect("car present");
            let finished = car.finished.last_mut().expect("just pushed");
            finished.slower_cars_lapped = slower;
            finished.faster_cars_passed_by = faster;
            finished.same_class_close = finished.corner_same_class_close || sf_close;
            let span = (finished.start, finished.end);
            let lap_copy = finished.clone();
            self.write_lap(vehicle, car, &lap_copy, Some(&build))?;
            span
        };
        if let (Some(s), Some(e)) = (lap_start, lap_end)
            && e > s
        {
            reconcile_overlapping_laps(
                self.conn,
                cars,
                self.classes,
                &paces,
                vehicle,
                s,
                e,
                detached_current,
            )?;
        }
        Ok(())
    }

    /// `tyres`: the lap as it was recorded, to add what its tyres did over it.
    fn write_lap(
        &self,
        vehicle: i64,
        car: &Car,
        lap: &Lap,
        tyres: Option<&LapBuild>,
    ) -> rusqlite::Result<()> {
        let end = lap.start.zip(lap.time).map(|(start, time)| start + time);
        let official = end.and_then(|end| {
            self.official
                .get(&vehicle)?
                .iter()
                .filter(|official| (official.at - end).abs() < OFFICIAL_MATCH)
                .min_by(|a, b| {
                    (a.at - end)
                        .abs()
                        .partial_cmp(&(b.at - end).abs())
                        .unwrap_or(Ordering::Equal)
                })
        });
        let [stint_id, boundary] = stint_columns(&car.stints, lap.lap, lap.start, lap.end);
        let over_the_lap = |changes| {
            let (start, end) = lap.start.zip(lap.end)?;
            percent(time_weighted(changes, start, end))
        };
        let (front_compound, rear_compound) = self
            .compounds
            .get(&vehicle)
            .map_or((None, None), |series| lap_tyres(series, lap.end));
        insert(
            self.conn,
            "lap_stats",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("lap", Value::Integer(lap.lap)),
                ("stint_id", stint_id),
                ("stint_boundary", boundary),
                ("first_id", Value::Integer(lap.first_id)),
                ("last_id", Value::Integer(lap.last_id)),
                ("start_s", real(lap.start)),
                ("time_s", real(lap.time)),
                ("official_time_s", real(official.and_then(|o| o.time))),
                ("top_speed_kmh", real(km_h(lap.top_speed))),
                ("complete", flag(lap.complete)),
                ("invalid", flag(lap.invalid)),
                ("pit", flag(lap.pit)),
                ("refuelled", flag(lap.refuelled)),
                ("contact", flag(lap.contact)),
                ("green", flag(lap.green)),
                ("track_limit_steps", integer(lap.track_limit_steps)),
                ("fuel_start_l", real(lap.fuel_start)),
                ("fuel_end_l", real(lap.fuel_end)),
                ("fuel_used_l", real(lap.fuel_used)),
                ("energy_start_pct", real(energy_percent(lap.energy_start))),
                ("energy_end_pct", real(energy_percent(lap.energy_end))),
                ("energy_used_pct", real(lap.energy_used_pct())),
                ("gap_ahead_end_s", real(lap.gap_ahead_end)),
                ("gap_behind_end_s", real(lap.gap_behind_end)),
                ("min_gap_ahead_s", real(lap.min_gap_ahead)),
                ("close_ahead_share", real(lap.close_ahead_share)),
                ("slower_cars_lapped", Value::Integer(lap.slower_cars_lapped)),
                (
                    "faster_cars_passed_by",
                    Value::Integer(lap.faster_cars_passed_by),
                ),
                ("same_class_close", flag(lap.same_class_close)),
                ("wetness_avg_pct", real(over_the_lap(self.wetness))),
                ("rain_avg_pct", real(over_the_lap(self.rain))),
                ("front_compound", text_or_null(front_compound)),
                ("rear_compound", text_or_null(rear_compound)),
            ],
        )?;
        let sectors = official.map_or(&[][..], |o| &o.sectors[..]);
        write_lap_sectors(self.conn, vehicle, lap.lap, sectors)?;

        let Some(tyres) = tyres else {
            return Ok(());
        };
        let life = |wear: Option<f64>| {
            wear.map(|wear| match car.wear_counts_up {
                true => (1.0 - wear) * 100.0,
                false => wear * 100.0,
            })
        };
        for (wheel, sums) in tyres.heat.iter().enumerate() {
            let h = sums.heat(wheel);
            if h.is_empty() && lap.wear_end[wheel].is_none() {
                continue;
            }
            insert(
                self.conn,
                "lap_wheel_stats",
                vec![
                    ("vehicle_id", Value::Integer(vehicle)),
                    ("lap", Value::Integer(lap.lap)),
                    ("wheel", Value::Integer(wheel as i64)),
                    ("wheel_name", Value::Text(WHEELS[wheel].into())),
                    ("life_start_pct", real(life(lap.wear_start[wheel]))),
                    ("life_end_pct", real(life(lap.wear_end[wheel]))),
                    ("surface_avg_c", real(h.surface)),
                    ("surface_peak_c", real(h.peak)),
                    ("inner_avg_c", real(h.strips[0])),
                    ("middle_avg_c", real(h.strips[1])),
                    ("outer_avg_c", real(h.strips[2])),
                    ("carcass_avg_c", real(h.carcass)),
                    ("optimal_c", real(celsius(h.optimal))),
                    ("pressure_avg_kpa", real(h.pressure)),
                    ("brake_avg_c", real(h.brake)),
                    ("brake_peak_c", real(h.brake_peak)),
                    ("grip_force_avg_n", real(h.grip_force)),
                ],
            )?;
        }
        Ok(())
    }
}

/// Who's led the standings: a car's time behind the leader is against whoever led when its row
/// was written, and one leader's gaps don't subtract from another's.
#[derive(Default)]
struct Leaders {
    leader: Option<i64>,
    /// Changes of leader so far: 0 before any leader's been seen
    changes: u64,
    /// Each car's last standings row (its id and session time) and how many changes of leader
    /// there had been by it
    rows: HashMap<i64, (i64, Option<f64>, u64)>,
}

impl Leaders {
    fn read(&mut self, r: &Row) {
        let Some(vehicle) = r.i("vehicle_id") else {
            return;
        };
        let t = r.f("session_time");
        if r.i("position") == Some(1) && self.leader != Some(vehicle) {
            self.leader = Some(vehicle);
            self.changes += 1;
            // The rest of its update is against it too, the rows read before the leader's as well
            for (_, at, changes) in self.rows.values_mut() {
                if t.is_some() && *at == t {
                    *changes = self.changes;
                }
            }
        }
        if let Some(id) = r.i("id") {
            self.rows.insert(vehicle, (id, t, self.changes));
        }
    }

    /// Whether the two standings rows were written under the same leader, as far as is known.
    fn same(&self, a: &Row, b: &Row) -> bool {
        let under = |r: &Row| {
            let (id, _, changes) = self.rows.get(&r.i("vehicle_id")?)?;
            (r.i("id") == Some(*id) && *changes > 0).then_some(*changes)
        };
        under(a).is_some_and(|a| under(b) == Some(a))
    }
}

/// How a session numbers its opening lap, as far as its cars have shown it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct OpeningLap {
    /// A car stayed on lap 1 past its first crossing of the line (for longer than the lap count
    /// can lag the distance): the run to the line and the circuit after it are one lap
    run_and_circuit: bool,
    /// A car's run to the line ended its lap 1: it went on to lap 2 at its first crossing
    run_only: bool,
}

/// How cars still running to the line count their lap 1.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counting {
    /// Under the same number as the circuit after it: a lap short of the cars past the line
    RunAndCircuit,
    /// On its own, the cars past the line being on lap 2: the count is right as it is
    RunOnly,
}

impl OpeningLap {
    /// How the session counts, once only one way's been seen.
    fn counting(self) -> Option<Counting> {
        match (self.run_and_circuit, self.run_only) {
            (true, false) => Some(Counting::RunAndCircuit),
            (false, true) => Some(Counting::RunOnly),
            _ => None,
        }
    }
}

/// A car's tyres from when they were first seen: (session time, front compound, rear compound), as
/// the simulator names them
type Fitted = (f64, Option<String>, Option<String>);

/// Follows the recording, from its current session on.
#[derive(Default)]
pub(super) struct Stream {
    started: bool,
    /// The telemetry rows are behind the recording's, or the standings' are
    pub behind: bool,
    /// The last tick failed: the tables may be behind, whatever `behind` says
    pub failed: bool,
    /// The last refresh wrote the tables of how things are now: without a player's car in the epoch
    /// yet (or failing to read it), they're empty, and a condition on them says nothing
    pub now_written: bool,
    /// When the tables of how things are now were last refreshed, written or not
    pub refreshed_at: Option<Instant>,
    pub session_start: i64,
    /// The recording's epoch the tables are about: its rows are the session's, whatever the clock
    pub epoch: Epoch,
    /// The last telemetry row read
    pub cursor: i64,
    /// The session's rows are being read again: rewound (a new layout, say) after the session had
    /// caught up with the recording, until caught up again. What was published of how things are
    /// now stays
    pub rereading: bool,
    /// The stream has caught up with the recording at least once in this session
    caught_up: bool,
    /// A new session started since `shared.progress` was last cleared
    session_reset: bool,
    /// (session_time, vehicle_id) of the row at `cursor`, to notice a recreated file
    last_row: Option<(Option<f64>, Option<i64>)>,
    player_t: Option<f64>,
    pub player: Option<i64>,
    cars: BTreeMap<i64, Car>,
    layout: Option<Layout>,
    checked_layout: Option<Instant>,
    /// How many laps the player had when the description was last lined up with them
    calibrated_laps: Option<(usize, usize)>,
    /// The `(vehicle, lap)` whose trace was last calibrated against, to avoid re-scanning unchanged
    /// best laps on every subsequent player lap
    calibrated_best: Option<(i64, i64)>,
    /// How many laps the player had when braking zones were last looked for (car and laps)
    zones_from: Option<(i64, usize)>,
    /// The braking zones are a fallback, from a lap that isn't a pace reference (invalidated,
    /// under caution, or a run to the line and a circuit): replaced when a clean green lap's are
    /// available.
    zones_from_fallback: bool,
    session_cursor: i64,
    /// Latest positive `track_length` seen in `session`, cached so `LapBuild::lap` avoids tail jumps
    track_length: Option<f64>,
    /// Last `car_state.id` consumed into `Car.states` (initialized per session/rewind)
    car_state_cursor: Option<i64>,
    /// Latest full `car_state` row per car (`(telemetry_id, Row)`), maintained sequentially so
    /// `write_car_now` avoids cold-chunk `car_state` lookups for every opponent
    latest_car_state: HashMap<i64, (i64, Row)>,
    /// The epoch's full course yellows: from when until when, the one still on until infinity
    cautions: Vec<(f64, f64)>,
    /// The epoch's track wetness and rain (fractions), as (session time, value) at each change
    wetness: Vec<(f64, Option<f64>)>,
    rain: Vec<(f64, Option<f64>)>,
    /// The track's wetness (0 to 1) by the live weather's water, which rises within LMU's steps,
    /// as (session time, value) at each change of [`WATER_WETNESS_RESOLUTION`] or more: the
    /// strategy engine's laps read it (`feed::lap_row`)
    water_wetness: Arc<Vec<(f64, Option<f64>)>>,
    /// The session time of the last session row read
    session_t: Option<f64>,
    standings_cursor: i64,
    standings_t: Option<f64>,
    /// Latest full `standings` row per car in the current session, maintained sequentially so
    /// `refresh_now` avoids `Scoring::load`'s 60,000-row backwards scan
    latest_standings: BTreeMap<i64, Row>,
    /// Latest `standing_sector` rows per car (`(standing_id, rows)`), maintained alongside
    /// `latest_standings` so `write_sectors` avoids cold-chunk lookups for every car
    latest_standing_sectors: HashMap<i64, (i64, Vec<Row>)>,
    /// Latest positive `estimated_lap_time` per car seen in `standings`, used to seed `Feed`
    /// without a full-table `GROUP BY` scan
    latest_estimated_lap_time: BTreeMap<i64, f64>,
    /// `(data_version, max_telemetry, max_standings)` when `latest_standings` was last synced, to
    /// detect in-place `UPDATE standings` edits without overhead during append-only live recording
    standings_ver: Option<(i64, i64, i64)>,
    /// Each car's tyres, as the standings give them at each change
    compounds: HashMap<i64, Vec<Fitted>>,
    /// Each car's latest `vehicle_class`, as the standings name it
    classes: HashMap<i64, String>,
    /// The standings' laps completed, by car, and when that last changed
    laps_completed: HashMap<i64, (i64, f64)>,
    /// Who's led the standings, as of each car's last row
    leaders: Leaders,
    /// How the cars followed have been seen to count their opening lap, as of the opening laps over
    /// (the one under way can still be replayed from a later start: see `Stream::counting`)
    opening_lap: OpeningLap,
    official: HashMap<i64, Vec<Official>>,
    /// The cars whose lap under way started where one without an official time didn't count:
    /// outside races, under green and not yet finished, with the standings saying whether a lap's
    /// time counts (LMU's do, and give no time for a lap that doesn't)
    judged: HashSet<i64>,
    /// When their last such lap ended, until its official time comes or can't any more
    awaiting: HashMap<i64, f64>,
    drivers: Drivers,
    stint_ids: StintIds,
    /// What each car's stints were on course for when last worked out, kept once they're over
    projections: HashMap<i64, Vec<Saved>>,
    /// Where on the lap (m) the player went from each of the simulator's timing sectors
    /// (zero-based) to the next, out of the pit lane, this session
    sector_lines: HashMap<i64, Vec<f64>>,
    /// The previous player sample seen by `sector_lines`, cleared on rewind so crossings aren't
    /// duplicated or bridged across a rewind
    sector_prev: Option<(i64, Option<i64>, bool, Option<f64>)>,
    /// Fingerprint of the last written `setup_now` / `setup_changes` tables and `race_state` summary
    setup_cache: Option<SetupCache>,
    /// Fingerprint of the last written `earlier_laps` / `earlier_lap_wheel_stats` tables
    earlier_cache: Option<(Option<i64>, u64, usize, Option<String>, Option<i64>)>,
    /// Fingerprint of the last completed `refresh_now`, to skip redundant rebuilds on back-to-back queries
    refreshed: Option<RefreshState>,
    /// The player's complete laps of the weekend's earlier epochs, oldest first (see `carry_over`)
    earlier: Vec<EarlierLap>,
    /// The epochs carried over so far, with laps or without: the last one's number, which its
    /// laps have as their `run`
    runs: u64,
    /// The epoch's weather, from its session rows
    weather: Option<LiveWeather>,
    /// The player's newest row of the epoch
    player_row: Option<Sample>,
    flying_lap: FlyingLap,
    /// The epoch's track length and the track description's pit entry, once the player's car is
    /// in the standings
    epoch_track: Option<EpochTrack>,
    /// What's known of the track and car the player last drove this weekend, kept across its
    /// epochs: a race starts with practice's quiet windows
    track_memory: Option<TrackMemory>,
    /// The player's car and laps when quiet windows were last looked for
    windows_from: Option<(i64, usize)>,
}

/// The epoch's track, for the track now
struct EpochTrack {
    length: Option<f64>,
    /// The track description's pit entry (m), lined up with the laps
    pit_entry_m: Option<f64>,
}

/// How far the player can move between two telemetry rows driving (m): ~10 rows a second at
/// most ~90 m/s, with room for a dropped row or two
const PIT_ENTRY_STEP_M: f64 = 50.0;

/// The player's quiet windows on a track in a car, and where they entered the pit lane there
#[derive(Default)]
struct TrackMemory {
    track: Option<String>,
    car: Option<String>,
    windows: Option<TrackWindows>,
    /// The windows are from a lap that isn't clean: replaced by the first clean one's
    fallback: bool,
    /// Where the player was first seen in the pit lane (m)
    observed_pit_entry_m: Option<f64>,
}

impl Stream {
    pub fn tick(&mut self, conn: &Connection, shared: &Shared) -> anyhow::Result<()> {
        let result = self.advance(conn, shared);
        self.failed = result.is_err();
        let reset = std::mem::take(&mut self.session_reset);
        if reset {
            let stale = lock(&shared.progress).take();
            drop(stale);
        }
        let weather = self.weather.as_ref().and_then(LiveWeather::now);
        let track_now = self.track_now(shared, weather.as_ref());
        // Reading the session again (a new layout, say), the player's rows are the past: the track
        // now stays as it was until they're caught up
        if reset || !self.rereading {
            *lock(&shared.track_now) = track_now;
        }
        let replaced = std::mem::replace(&mut *lock(&shared.weather), weather);
        drop(replaced);
        result
    }

    /// The track now, from the player's newest row: none before it
    fn track_now(&self, shared: &Shared, weather: Option<&WeatherNow>) -> Option<TrackNow> {
        let row = self.player_row?;
        let session_time_s = row.session_time?;
        let lap = u32::try_from(row.lap?).ok()?;
        let lap_distance_m = row.lap_distance.unwrap_or(0.0);
        // The flags and stops as the race analyst was last told them, once a snapshot
        let (under_fcy, pit_stops, qualifying) = lock(&shared.progress)
            .as_ref()
            .filter(|progress| progress.epoch == self.epoch.id)
            .map_or((false, 0, false), |progress| {
                let (under_fcy, pit_stops) = (progress.race.as_ref())
                    .map_or((false, 0), |race| (race.under_fcy, race.pit_stops));
                let qualifying = progress.session_type.as_deref() == Some("qualifying");
                (under_fcy, pit_stops, qualifying)
            });
        let track = self.epoch_track.as_ref();
        let length = track.and_then(|track| track.length);
        // Only once the epoch's track and car are known to be the memory's
        let memory = self.track_memory.as_ref().filter(|_| track.is_some());
        let windows = memory.and_then(|memory| memory.windows.as_ref());
        let sample = windows.map(|windows| windows.query(lap_distance_m));
        let known_pit_entry = (track.and_then(|track| track.pit_entry_m))
            .or(memory.and_then(|memory| memory.observed_pit_entry_m));
        Some(TrackNow {
            epoch: self.epoch.id.unwrap_or(0),
            session_time_s,
            lap,
            lap_distance_m,
            track_length_m: length.unwrap_or(0.0),
            braking: row.brake.is_some_and(|brake| brake >= BRAKE_ON),
            stopped: row
                .speed
                .is_some_and(|speed| speed < scheduler::STOPPED_SPEED_MPS),
            in_pit_lane: row.in_pit,
            in_quali_hot_lap: qualifying && self.on_flying_lap(),
            under_fcy,
            pit_stops,
            wetness_step: weather.map_or(0, |weather| weather.state.step),
            rain_level: weather.map_or(0, |weather| weather.state.level),
            has_windows: windows.is_some(),
            time_to_next_brake_s: sample.and_then(|sample| sample.time_to_next_brake_s),
            max_quiet_window_s: sample.map_or(0.0, |sample| sample.max_quiet_window_s),
            at_longest_window_entry: sample.is_some_and(|sample| sample.at_longest_window_entry),
            pit_entry_m: length
                .map(|length| scheduler::pit_entry_m(length, known_pit_entry))
                .or(known_pit_entry),
        })
    }

    /// Whether the player is on a flying lap that still counts
    fn on_flying_lap(&self) -> bool {
        self.flying_lap.is_flying()
            && self.player_row.is_some_and(|row| {
                !row.invalid && row.speed.is_none_or(|speed| speed >= scheduler::STOPPED_SPEED_MPS)
            })
    }

    /// Keeps the player's newest row, where they were first seen entering the pit lane, and where
    /// they crossed the timing sectors' lines
    fn follow_player(&mut self, samples: &[Sample]) {
        let length = self.epoch_track.as_ref().and_then(|track| track.length);
        for sample in samples.iter().filter(|sample| sample.is_player) {
            // Driven in: moving, a step further on, late in the lap. Anything else is a teleport
            // to the garage (a jump on escape, the same spot as LMU ends the session), not where
            // the lane starts
            let entered = sample.in_pit
                && (sample.speed).is_some_and(|speed| speed >= scheduler::STOPPED_SPEED_MPS)
                && self.player_row.is_some_and(|before| {
                    !before.in_pit
                        && (before.lap_distance.zip(sample.lap_distance)).is_some_and(
                            |(before, now)| {
                                now > before
                                    && now - before <= PIT_ENTRY_STEP_M
                                    && length.is_none_or(|length| now >= length / 2.0)
                            },
                        )
                });
            if entered
                && let (Some(memory), Some(d)) = (&mut self.track_memory, sample.lap_distance)
            {
                memory.observed_pit_entry_m.get_or_insert(d);
            }
            if let Some((before_vehicle, before_sector, before_pit, before_t)) = self.sector_prev {
                if (sample.session_time.zip(before_t)).is_some_and(|(t, b)| t < b - 1.0) {
                    // The clock went back: another session's lines, or this one's read again
                    self.sector_lines.clear();
                } else if let (Some(from), Some(to), Some(d)) =
                    (before_sector, sample.sector, sample.lap_distance)
                    && to == from + 1
                    && before_vehicle == sample.vehicle
                    && !before_pit
                    && !sample.in_pit
                {
                    self.sector_lines.entry(from).or_default().push(d);
                }
            }
            self.sector_prev = Some((
                sample.vehicle,
                sample.sector,
                sample.in_pit,
                sample.session_time,
            ));
            self.player_row = Some(*sample);
            (self.flying_lap).follow(sample.lap, sample.lap_distance, sample.in_pit);
        }
    }

    /// Builds the player's quiet windows from their newest clean lap (not a session's first, from
    /// the grid or the pits), or from any lap while there's no clean one, once the epoch's track
    /// and car are known
    fn refresh_windows(&mut self, conn: &Connection, shared: &Shared) -> rusqlite::Result<()> {
        let Some(vehicle) = self.player else {
            return Ok(());
        };
        if self.epoch_track.is_none() {
            // The car as the standings name it: looked for again until they have the player's row
            let Some(car) = row(
                conn,
                "SELECT vehicle FROM standings WHERE id >= ? AND vehicle_id = ? \
                 ORDER BY id DESC LIMIT 1",
                params![self.epoch.standings_from, vehicle],
            )?
            else {
                return Ok(());
            };
            let car = car.text("vehicle").map(str::to_owned);
            let session = row(
                conn,
                "SELECT track, track_length FROM session WHERE id >= ? ORDER BY id DESC LIMIT 1",
                [self.epoch.session_from],
            )?;
            let track = (session.as_ref())
                .and_then(|session| session.text("track"))
                .map(str::to_owned);
            let length = (session.as_ref())
                .and_then(|session| session.f("track_length"))
                .filter(|length| *length > 0.0);
            // Moved with the description, as its turns are (see `check_layout`)
            let pit_entry_m = read_track(&shared.path, track.as_deref()).and_then(|mut found| {
                let length = track_length(&found, length).filter(|length| *length > 0.0)?;
                if let Some(applied) = applied_shift(shared, &found) {
                    shift_track(&mut found, applied / length);
                }
                Some(num(&found, "pitentry")?.rem_euclid(1.0) * length)
            });
            if (self.track_memory.as_ref())
                .is_none_or(|memory| (&memory.track, &memory.car) != (&track, &car))
            {
                self.track_memory = Some(TrackMemory {
                    track,
                    car,
                    ..TrackMemory::default()
                });
            }
            self.epoch_track = Some(EpochTrack {
                length,
                pit_entry_m,
            });
        }

        let Some(length) = self.epoch_track.as_ref().and_then(|track| track.length) else {
            return Ok(());
        };
        if self.verdict_pending(vehicle) {
            return Ok(());
        }
        let (Some(car), Some(memory)) = (self.cars.get(&vehicle), &mut self.track_memory) else {
            return Ok(());
        };
        let tried = (vehicle, car.finished.len());
        if self.windows_from == Some(tried) {
            return Ok(());
        }
        self.windows_from = Some(tried);
        let whole = |lap: &&Lap| lap.complete && !lap.pit && !lap.refuelled && lap.time.is_some();
        let clean = (car.finished.iter().rev().filter(whole))
            .find(|lap| !lap.invalid && lap.green && lap.lap > 1);
        let (lap, fallback) = match clean {
            Some(lap) => (lap, false),
            None if memory.windows.is_none() || memory.fallback => {
                match car.finished.iter().rev().find(whole) {
                    Some(lap) => (lap, true),
                    None => return Ok(()),
                }
            }
            None => return Ok(()),
        };
        if let Some((cached_lap, cached_len, windows)) = &car.latest_windows
            && *cached_lap == lap.lap
            && (*cached_len - length).abs() < 1e-6
        {
            memory.windows = Some(windows.clone());
            memory.fallback = fallback;
            return Ok(());
        }
        let trace = Trace::read(conn, vehicle, lap, length)?;
        if !trace.ok {
            return Ok(());
        }
        let zones = trace.braking_zones();
        let (d, t, brake, throttle, v) = (
            &trace.d,
            &trace.t,
            &trace.brake,
            &trace.throttle,
            &trace.v,
        );
        if let Some(windows) = TrackWindows::from_trace(length, d, t, brake, throttle, v, &zones) {
            memory.windows = Some(windows);
            memory.fallback = fallback;
        }
        Ok(())
    }

    fn advance(&mut self, conn: &Connection, shared: &Shared) -> anyhow::Result<()> {
        self.behind = false;
        let epoch = active_epoch(conn)?;
        if !self.started {
            self.epoch = epoch;
            self.session_cursor = epoch.session_from - 1;
            self.standings_cursor = epoch.standings_from - 1;
            self.session_start = session_start(conn, epoch)?;
            self.cursor = self.session_start - 1;
            self.weather = live_weather(shared);
            // Started mid-weekend (Bono restarted, say): the epochs before it weren't followed
            self.hydrate_earlier(conn, epoch)?;
            self.started = true;
            self.session_reset = true;
        } else if epoch.id != self.epoch.id {
            // Another session (or another part of the timeline), with or without the player's
            // rows or the clock going back to say so
            self.enter_epoch(conn, shared, epoch)?;
        }
        self.notice_recreated_file(conn, shared)?;
        if self
            .checked_layout
            .is_none_or(|checked| checked.elapsed() >= LAYOUT_CHECK)
        {
            self.check_layout(conn, shared)?;
        }

        // One snapshot of the recording from here on. Read first: a failed read (the logger
        // mid-checkpoint, say) changes nothing
        let tx = conn.unchecked_transaction()?;
        // Another epoch written since it was looked at: its rows aren't this one's, and the next
        // tick starts it
        if active_epoch(conn)?.id != self.epoch.id {
            self.behind = true;
            return Ok(());
        }
        let samples = conn
            .prepare_cached(&format!(
                "SELECT {SAMPLE_COLUMNS} FROM telemetry WHERE id > ? ORDER BY id LIMIT ?"
            ))?
            .query_map(params![self.cursor, CHUNK], sample)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let session_from = self.session_cursor;
        let weather_rewrote = match self.read_cautions(conn, i64::MAX) {
            Ok(rewrote) => rewrote,
            Err(e) => {
                drop(tx);
                if self.session_cursor != session_from {
                    self.rewind(conn)?;
                }
                return Err(e.into());
            }
        };
        let standings_from = self.standings_cursor;
        let standings_behind = match self.read_standings(conn) {
            Ok(behind) => behind,
            Err(e) => {
                drop(tx);
                match !weather_rewrote && self.standings_cursor == standings_from {
                    // Nothing read, but stints worked out with rows put right that are now gone
                    true => self.forget_stints(),
                    // Official times, tyres or weather put on laps written for good are gone too: write them again
                    false => self.rewind(conn)?,
                }
                return Err(e.into());
            }
        };
        let newest = samples
            .iter()
            .filter_map(|sample| sample.session_time)
            .reduce(f64::max)
            .filter(|_| !standings_behind);
        let telemetry_behind = match self
            .apply_telemetry(conn, &samples)
            .and_then(|behind| self.settle_from_telemetry(conn, newest).map(|()| behind))
        {
            Ok(behind) => behind,
            Err(e) => {
                // What was applied of those rows is gone with the transaction: read them again
                drop(tx);
                self.rewind(conn)?;
                return Err(e.into());
            }
        };
        self.behind |= standings_behind || telemetry_behind;
        if let Err(e) = tx.commit() {
            // What was applied of those rows is gone: read them again
            self.rewind(conn)?;
            return Err(e.into());
        }
        if !self.behind {
            self.caught_up = true;
            self.rereading = false;
        }
        self.follow_player(&samples);
        self.follow_weather(conn, shared);

        // Lined up with clean laps only: not one that may yet be lost at the line
        if !self.behind
            && !self
                .player
                .is_some_and(|player| self.verdict_pending(player))
        {
            self.calibrate(conn, shared)?;
        }
        self.find_braking_zones(conn)?;
        self.refresh_windows(conn, shared)?;
        Ok(())
    }

    /// The rows' stints may not be what the cars' say, the writes having been undone: they're all
    /// put right next time.
    fn forget_stints(&mut self) {
        for car in self.cars.values_mut() {
            car.stints.clear();
        }
    }

    fn rewind_memory(&mut self) {
        self.rereading |= self.caught_up;
        self.cars.clear();
        self.opening_lap = OpeningLap::default();
        self.cursor = self.session_start - 1;
        self.car_state_cursor = None;
        self.latest_car_state.clear();
        self.last_row = None;
        self.player_t = None;
        self.sector_lines.clear();
        self.sector_prev = None;
        self.setup_cache = None;
        self.earlier_cache = None;
        self.refreshed = None;
        self.behind = true;
    }

    fn clear_stream_tables(&self, conn: &Connection) -> rusqlite::Result<()> {
        for table in STREAM_TABLES {
            conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
        Ok(())
    }

    /// Everything of the session is read again (the layout's changed, or it's another session).
    fn rewind(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        self.rewind_memory();
        self.clear_stream_tables(conn)
    }

    fn start_session(&mut self, conn: &Connection, start: i64) -> rusqlite::Result<()> {
        self.session_start = start;
        self.stint_ids = StintIds::default();
        self.projections.clear();
        self.calibrated_laps = None;
        self.calibrated_best = None;
        self.zones_from = None;
        self.zones_from_fallback = false;
        if self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.source != TRACK_DATA)
        {
            self.layout = None;
        }
        // Another session's rows, or another file's: none of them caught up before
        self.caught_up = false;
        self.rereading = false;
        self.session_reset = true;
        self.player_row = None;
        self.rewind(conn)
    }

    /// The row last read must still be the same row, or the file's a new one.
    fn notice_recreated_file(
        &mut self,
        conn: &Connection,
        shared: &Shared,
    ) -> rusqlite::Result<()> {
        let top = |table: &str| {
            scalar::<i64>(conn, &format!("SELECT MAX(id) FROM {table}"), [])
                .map(|top| top.unwrap_or(0))
        };
        let same = match self.last_row {
            Some(last_row) => {
                let r = row(
                    conn,
                    "SELECT session_time, vehicle_id FROM telemetry WHERE id = ?",
                    [self.cursor],
                )?;
                r.map(|r| (r.f("session_time"), Some(r.i("vehicle_id").unwrap_or(-1))))
                    == Some(last_row)
            }
            // Nothing read since a rewind: there must still be rows that far on
            None => top("telemetry")? >= self.cursor,
        };
        if same && top("standings")? >= self.standings_cursor {
            return Ok(());
        }
        let epoch = active_epoch(conn)?;
        self.enter_epoch(conn, shared, epoch)
    }

    /// Everything is read again from `epoch`'s first rows: nothing of another epoch's cars,
    /// drivers or laps carries over, even in the same slots. The session left is over: its
    /// weather log goes to the learning job.
    fn enter_epoch(
        &mut self,
        conn: &Connection,
        shared: &Shared,
        epoch: Epoch,
    ) -> rusqlite::Result<()> {
        // Read before anything changes: failing, it's tried again next tick
        let start = session_start(conn, epoch)?;
        match self.carry_over(conn, epoch)? {
            Some(laps) => {
                // Left, even without laps: a lap before it isn't of the session it's left for.
                // Not when it's read again
                if self.epoch.id != epoch.id {
                    self.runs += 1;
                }
                self.earlier.extend(laps);
            }
            None => {
                self.earlier.clear();
                // Another weekend's windows and pit entry: maybe another layout
                self.track_memory = None;
            }
        }
        // Past the reads that, failing, have all this tried again next tick. Not for a recreated
        // file: its rows are another recording's
        if self.epoch.id != epoch.id {
            self.learn(conn, shared);
        }
        self.weather = live_weather(shared);
        self.epoch = epoch;
        self.session_cursor = epoch.session_from - 1;
        self.track_length = None;
        self.car_state_cursor = None;
        self.latest_car_state.clear();
        self.cautions.clear();
        self.wetness.clear();
        self.rain.clear();
        Arc::make_mut(&mut self.water_wetness).clear();
        self.session_t = None;
        self.standings_cursor = epoch.standings_from - 1;
        self.standings_t = None;
        self.latest_standings.clear();
        self.latest_standing_sectors.clear();
        self.latest_estimated_lap_time.clear();
        self.standings_ver = None;
        self.compounds.clear();
        self.classes.clear();
        self.laps_completed.clear();
        self.leaders = Leaders::default();
        self.official.clear();
        self.judged.clear();
        self.awaiting.clear();
        self.drivers = Drivers::default();
        // Whose car is whose, the epoch's player rows say again
        self.player = None;
        // Maybe another track: its layout is looked for before the epoch's rows are read, and its
        // timing lines again
        self.checked_layout = None;
        self.sector_lines.clear();
        self.sector_prev = None;
        self.setup_cache = None;
        self.earlier_cache = None;
        self.refreshed = None;
        // The track and car the epoch's rows say, and the windows looked for with its laps
        self.player_row = None;
        self.flying_lap = FlyingLap::default();
        self.epoch_track = None;
        self.windows_from = None;
        self.start_session(conn, start)
    }

    /// The player's complete laps of the weekend's epochs before `epoch`, which the stream starts
    /// at without having followed them: as `carry_over` would have kept them, each epoch a run.
    /// Their laps are built as the stream builds them, from the player's rows alone, and what
    /// that writes is undone. No standings are read: their official times only mark laps invalid,
    /// which says nothing of a lap being green.
    fn hydrate_earlier(&mut self, conn: &Connection, epoch: Epoch) -> rusqlite::Result<()> {
        let Some(id) = epoch.id else {
            return Ok(());
        };
        let epochs = rows(
            conn,
            "SELECT id, telemetry_from, session_from, standings_from FROM epoch WHERE id < ? \
             ORDER BY id",
            [id],
        )?
        .iter()
        .map(|r| Epoch {
            id: r.i("id"),
            telemetry_from: r.i("telemetry_from").unwrap_or(1),
            session_from: r.i("session_from").unwrap_or(1),
            standings_from: r.i("standings_from").unwrap_or(1),
        })
        .collect::<Vec<_>>();
        if epochs.is_empty() {
            return Ok(());
        }
        // The lap rows written building them are undone when it's dropped
        let _undone = conn.unchecked_transaction()?;
        let (mut earlier, mut runs) = (Vec::new(), self.runs);
        for (i, &old) in epochs.iter().enumerate() {
            let next = epochs.get(i + 1).copied().unwrap_or(epoch);
            let mut past = Stream {
                epoch: old,
                runs,
                cursor: old.telemetry_from - 1,
                session_start: old.telemetry_from,
                session_cursor: old.session_from - 1,
                ..Stream::default()
            };
            // Without the last epoch's lap rows, whose laps are numbered again
            past.clear_stream_tables(conn)?;
            // Its cautions, for which laps were green
            past.read_cautions(conn, next.session_from)?;
            // The player's rows alone: a weekend's are a fraction of every car's. Without an index
            // by car, the epoch's ids are scanned, but only the player's rows are read out
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT {SAMPLE_COLUMNS} FROM telemetry WHERE id > ? AND id < ? AND is_player <> 0 \
                 ORDER BY id LIMIT ?"
            ))?;
            loop {
                let samples = stmt
                    .query_map(params![past.cursor, next.telemetry_from, CHUNK], sample)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                if samples.is_empty() {
                    break;
                }
                past.apply_telemetry(conn, &samples)?;
            }
            if let Some(laps) = past.carry_over(conn, next)? {
                earlier.extend(laps);
            }
            runs += 1;
        }
        self.earlier = earlier;
        self.runs = runs;
        Ok(())
    }

    /// The player's complete laps of the epoch being left for `epoch`, for `earlier_laps` and
    /// `earlier_lap_wheel_stats`; `None`
    /// when `epoch` is of another weekend (a new event, or the recording cleared), and those kept
    /// so far are the last one's. Only an epoch the stream followed adds laps: one it never read
    /// adds nothing, and one it was behind on only what it had read. Bono's recording starts
    /// afresh when Bono starts, so normally that's every epoch, read to its end; a stream started
    /// mid-weekend reads the epochs before its first (`hydrate_earlier`).
    fn carry_over(
        &self,
        conn: &Connection,
        epoch: Epoch,
    ) -> rusqlite::Result<Option<Vec<EarlierLap>>> {
        // Without epochs, no weekend to tell from the next
        let (Some(old), Some(new)) = (self.epoch.id, epoch.id) else {
            return Ok(None);
        };
        // The same epoch read again (a recreated file): its laps are read again too
        if old == new {
            return Ok(Some(Vec::new()));
        }
        // A clear empties the recording and starts an epoch with a newer id: one older than the
        // oldest left is of the last weekend. The same test the snapshot's weekend makes
        let weekend = scalar::<i64>(conn, "SELECT MIN(id) FROM epoch", [])?;
        if weekend.is_none_or(|weekend| old < weekend) {
            return Ok(None);
        }
        let Some((player, car)) =
            (self.player).and_then(|player| self.cars.get(&player).map(|car| (player, car)))
        else {
            return Ok(Some(Vec::new()));
        };
        // Its rows end where the next epoch's start: the stream can skip epochs to the newest
        let next = row(
            conn,
            "SELECT telemetry_from, session_from, standings_from FROM epoch WHERE id > ? \
             ORDER BY id LIMIT 1",
            [old],
        )?;
        let next_from = |column, newest| next.as_ref().and_then(|r| r.i(column)).unwrap_or(newest);
        let (from, to) = (
            self.epoch.session_from,
            next_from("session_from", epoch.session_from),
        );
        let standings_to = next_from("standings_from", epoch.standings_from);
        let telemetry_to = next_from("telemetry_from", epoch.telemetry_from);
        let last = row(
            conn,
            "SELECT session_type, session_number FROM session WHERE id >= ? AND id < ? \
             ORDER BY id DESC LIMIT 1",
            [from, to],
        )?;
        let session_type = last
            .as_ref()
            .and_then(|r| r.text("session_type"))
            .map(str::to_owned);
        let session_number = last.as_ref().and_then(|r| r.i("session_number"));

        // Read once each, not once a lap: a weekend's standings run to millions of rows
        let weather = rows(
            conn,
            "SELECT session_time, track_wetness_average, track_temperature FROM session \
             WHERE id >= ? AND id < ? AND session_time IS NOT NULL ORDER BY id",
            [from, to],
        )?;
        // As (session time, value) at each row, monotonic for `time_weighted`
        let mut wetness = Vec::new();
        let mut track = Vec::new();
        let mut prev_t: Option<f64> = None;
        for r in &weather {
            let Some(raw_t) = r.f("session_time") else {
                continue;
            };
            let t = prev_t.map_or(raw_t, |before| raw_t.max(before));
            prev_t = Some(t);
            push_series(&mut wetness, t, percent(r.f("track_wetness_average")));
            push_series(&mut track, t, r.f("track_temperature"));
        }
        let compounds = rows(
            conn,
            "SELECT session_time, front_tire_compound_name, rear_tire_compound_name, vehicle \
             FROM standings WHERE id >= ? AND id < ? AND vehicle_id = ? AND session_time IS NOT NULL \
             ORDER BY id",
            [self.epoch.standings_from, standings_to, player],
        )?;
        // The car the player drove: the newest name the standings gave it
        let player_car = compounds
            .iter()
            .rev()
            .find_map(|r| r.text("vehicle"))
            .map(str::to_owned);
        let compounds = compounds
            .iter()
            .map(|r| {
                (
                    r.f("session_time").unwrap_or(0.0),
                    compound_label(
                        r.text("front_tire_compound_name"),
                        r.text("rear_tire_compound_name"),
                    ),
                )
            })
            .collect::<Vec<_>>();
        // The tank as each car_state row of the player's gives it: the one at or before a row is
        // in force then
        let tanks = rows(
            conn,
            "SELECT telemetry_id, fuel_capacity FROM car_state \
             WHERE vehicle_id = ? AND telemetry_id >= ? AND telemetry_id < ? ORDER BY telemetry_id",
            [player, self.epoch.telemetry_from, telemetry_to],
        )?
        .iter()
        .map(|r| (r.i("telemetry_id").unwrap_or(0), r.f("fuel_capacity")))
        .collect::<Vec<_>>();

        // The tyres the stream wrote for each of the player's laps, before the next epoch's
        // session start clears them
        let mut wheels = player_wheel_stats(conn, player)?;
        let mut laps = Vec::new();
        for lap in car.laps(conn, player, self.track_length)? {
            if !lap.complete {
                continue;
            }
            // Weighted by how long each value held, as `lap_stats` has it
            let over_the_lap = |changes: &[(f64, Option<f64>)]| {
                let (start, end) = lap.start.zip(lap.end)?;
                time_weighted(changes, start, end)
            };
            // What it was driven on as it ended: tyres fitted as it ends are the next lap's
            let compound = lap.end.and_then(|end| {
                compounds
                    .iter()
                    .rev()
                    .find(|(t, _)| *t < end)
                    .and_then(|(_, compound)| compound.clone())
            });
            let tank_l = tanks
                .iter()
                .rev()
                .find(|(id, _)| *id <= lap.last_id)
                .and_then(|(_, tank)| *tank)
                .filter(|tank| tank.is_finite() && *tank > 0.0);
            laps.push(EarlierLap {
                session_type: session_type.clone(),
                session_number,
                car: player_car.clone(),
                wetness_avg_pct: over_the_lap(&wetness),
                track_c: over_the_lap(&track),
                compound,
                tank_l,
                // As `enter_epoch` counts it
                run: self.runs + 1,
                wheels: wheels.remove(&lap.lap).unwrap_or_default(),
                lap,
            });
        }
        Ok(Some(laps))
    }

    /// Reads the session's new rows for when the full course yellows were, and the weather. All of
    /// them at once (a row only comes as something changes): the telemetry's laps can be told with
    /// them. The live weather follows them too. Returns whether any already-written `lap_stats`
    /// rows had their weather backfilled. Only rows before `to` (an earlier epoch's end).
    fn read_cautions(&mut self, conn: &Connection, to: i64) -> rusqlite::Result<bool> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT id, session_time, track_wetness_average, rain, \
             full_course_yellow <> 'none' OR phase = 'full_course_yellow', \
             vehicle_count, session_type, phase, time_remaining, {}, track_temperature, \
             time_of_day, track_length \
             FROM session WHERE id > ? AND id < ? AND session_time IS NOT NULL ORDER BY id",
            history::session_column(conn, "raining")?,
        ))?;
        let mut rows = stmt.query([self.session_cursor, to])?;
        let mut changed_from: Option<f64> = None;
        let mut advanced = false;
        while let Some(row) = rows.next()? {
            let t = row.get::<_, f64>(1)?;
            // NULL: the simulator doesn't say
            let caution = row.get::<_, Option<bool>>(4)?.unwrap_or(false);
            self.session_cursor = row.get(0)?;
            if let Some(len) = row.get::<_, Option<f64>>(12)?.filter(|l| *l > 0.0) {
                self.track_length = Some(len);
            }
            // The clock going back: another session's; small jitter stays monotonic for `time_weighted`
            let t = match self.session_t {
                Some(before) if t < before - 1.0 => {
                    self.cautions.clear();
                    self.wetness.clear();
                    self.rain.clear();
                    Arc::make_mut(&mut self.water_wetness).clear();
                    changed_from = Some(f64::NEG_INFINITY);
                    t
                }
                Some(before) => t.max(before),
                None => t,
            };
            self.session_t = Some(t);
            let wetness_changed = push_series(&mut self.wetness, t, row.get(2)?);
            let rain_changed = push_series(&mut self.rain, t, row.get(3)?);
            if wetness_changed || rain_changed {
                changed_from = Some(changed_from.map_or(t, |from| from.min(t)));
            }
            match self.cautions.last_mut().filter(|last| last.1.is_infinite()) {
                Some(on) if !caution => on.1 = t,
                None if caution => self.cautions.push((t, f64::INFINITY)),
                _ => {}
            }
            if let Some(weather) = &mut self.weather {
                if !std::mem::replace(&mut advanced, true) {
                    weather.rows_advanced(conn);
                }
                let session = SessionRow {
                    t,
                    cars: row.get(5)?,
                    session_type: row.get(6)?,
                    phase: row.get(7)?,
                    remaining: row.get(8)?,
                    rain: row.get(3)?,
                    raining: row.get(9)?,
                    wetness: row.get(2)?,
                    track_c: row.get(10)?,
                    time_of_day: row.get(11)?,
                };
                weather.row(conn, &session);
                let wetness = (weather.wetness())
                    .map(|w| (w / WATER_WETNESS_RESOLUTION).round() * WATER_WETNESS_RESOLUTION);
                push_series(Arc::make_mut(&mut self.water_wetness), t, wetness);
            }
        }
        drop(rows);
        drop(stmt);
        let mut rewrote = false;
        // Scoring can commit session rows after telemetry finishes a lap (live lag or an epochless
        // session reset): backfill finished laps whose span can be affected
        if let Some(from) = changed_from {
            for (vehicle, car) in &self.cars {
                for lap in &car.finished {
                    let Some((start, end)) = lap.start.zip(lap.end) else {
                        continue;
                    };
                    if end <= from {
                        continue;
                    }
                    let wetness = percent(time_weighted(&self.wetness, start, end));
                    let rain = percent(time_weighted(&self.rain, start, end));
                    conn.prepare_cached(
                        "UPDATE lap_stats SET wetness_avg_pct = ?, rain_avg_pct = ? \
                         WHERE vehicle_id = ? AND lap = ?",
                    )?
                    .execute(params![real(wetness), real(rain), *vehicle, lap.lap])?;
                    rewrote = true;
                }
            }
        }
        Ok(rewrote)
    }

    /// The weather after a tick's rows: the time the player's telemetry has reached, the scenarios
    /// drawn at the player's lap start once the laps have caught up with the recording, and the
    /// session's log learned from once it's over.
    fn follow_weather(&mut self, conn: &Connection, shared: &Shared) {
        if self.weather.as_ref().is_some_and(LiveWeather::session_over) {
            self.learn(conn, shared);
        }
        let Some(weather) = &mut self.weather else {
            return;
        };
        if let Some(t) = self.player_t {
            weather.time_passed(t);
        }
        if self.behind {
            return;
        }
        let Some(car) = self.player.and_then(|player| self.cars.get(&player)) else {
            return;
        };
        let Some(current) = &car.current else {
            return;
        };
        let last_lap_s = car.finished.last().and_then(|lap| lap.time);
        if weather.lap_started(current.lap, last_lap_s) && shared.learning.is_some() {
            // Read at each lap start too: loading a new event clears the recording before the
            // stream sees the session left
            match history::extract(conn, &self.epoch, weather.upto()) {
                Ok(Some(log)) => weather.keep_log(log),
                Ok(None) => {}
                Err(e) => log::debug!("The session's weather wasn't read at the lap start: {e}"),
            }
        }
    }

    /// Keeps the epoch's weather log in the history, once: when its session's over, when the
    /// stream leaves it, or when the thread ends. Nothing without a learning job. Read on the
    /// connection the thread holds: the game deletes the recording as it closes, but can't while
    /// it's open. When the rows are gone, the log as read at the last lap start.
    fn learn(&mut self, conn: &Connection, shared: &Shared) {
        let (Some(learning), Some(weather)) = (&shared.learning, &mut self.weather) else {
            return;
        };
        if !weather.learn_once() {
            return;
        }
        // Without one, rain would be learned as rain under a 0% chance
        if weather.upto().forecast.is_none() {
            log::info!("The session's weather isn't learned from: its forecast wasn't read");
            return;
        }
        let log = match history::extract(conn, &self.epoch, weather.upto()) {
            Ok(Some(log)) => Some(log),
            Ok(None) => weather.take_log(),
            Err(e) => {
                log::warn!("The session's weather wasn't read as it ended: {e}");
                weather.take_log()
            }
        };
        if let Some(log) = log {
            learning.keep(&log);
        }
    }

    /// Reads the standings' new rows for official lap times and who's driving. Whether there are
    /// more to read.
    fn read_standings(&mut self, conn: &Connection) -> rusqlite::Result<bool> {
        let standings = rows(
            conn,
            "SELECT * FROM standings WHERE id > ? ORDER BY id LIMIT ?",
            params![self.standings_cursor, CHUNK],
        )?;
        let race = scalar::<String>(
            conn,
            "SELECT session_type FROM session ORDER BY id DESC LIMIT 1",
            [],
        )?
        .as_deref()
            == Some("race");
        let behind = standings.len() as i64 == CHUNK;
        // Bulk-load `standing_sector` for this chunk in one sequential PK range scan instead of
        // jumping back to cold `BONOVFS1` chunks per completed lap or per `refresh_now`.
        let mut chunk_sectors: HashMap<i64, Vec<Row>> = HashMap::new();
        if let (Some(first_id), Some(last_id)) = (
            standings.first().and_then(|r| r.i("id")),
            standings.last().and_then(|r| r.i("id")),
        ) {
            for s in rows(
                conn,
                "SELECT * FROM standing_sector WHERE standing_id BETWEEN ?1 AND ?2 \
                 ORDER BY standing_id, sector",
                params![first_id, last_id],
            )? {
                if let Some(sid) = s.i("standing_id") {
                    chunk_sectors.entry(sid).or_default().push(s);
                }
            }
        }
        // The cars someone else has taken over, or whose tyres changed, or all of them
        let mut taken_over = BTreeSet::new();
        let mut compounds_changed = BTreeSet::new();
        let mut everyone = false;
        for r in standings {
            self.standings_cursor = r.i("id").unwrap_or(self.standings_cursor);
            let t = r.f("session_time");
            // The clock going back: another session's
            if let (Some(t), Some(before)) = (t, self.standings_t)
                && t < before - 1.0
            {
                self.laps_completed.clear();
                self.official.clear();
                self.judged.clear();
                self.awaiting.clear();
                self.drivers = Drivers::default();
                self.leaders = Leaders::default();
                self.compounds.clear();
                self.classes.clear();
                self.latest_standings.clear();
                self.latest_standing_sectors.clear();
                self.latest_estimated_lap_time.clear();
                everyone = true;
            }
            if let Some(vehicle) = r.i("vehicle_id") {
                if let Some(sid) = r.i("id") {
                    let srows = chunk_sectors.get(&sid).cloned().unwrap_or_default();
                    self.latest_standing_sectors.insert(vehicle, (sid, srows));
                }
                if let Some(est) = r
                    .f("estimated_lap_time")
                    .filter(|est| est.is_finite() && *est > 0.0)
                {
                    self.latest_estimated_lap_time.insert(vehicle, est);
                }
                self.latest_standings.insert(vehicle, r.clone());
            }
            if let Some(t) = t {
                self.standings_t = Some(t);
                self.settle_untimed(conn, t)?;
            }
            self.leaders.read(&r);
            // Fewer laps than the car had: another car in the slot. Found here, the standings'
            // drivers and its cut-off are always in the same session. iRacing's -1 (no lap
            // started yet) is no fewer than 0
            if let (Some(vehicle), Some(laps), Some(t)) =
                (r.i("vehicle_id"), r.i("laps_completed"), t)
                && self
                    .laps_completed
                    .get(&vehicle)
                    .is_some_and(|(before, _)| laps.max(0) < (*before).max(0))
            {
                self.drivers.replaced(vehicle, t);
                self.compounds.remove(&vehicle);
                self.classes.remove(&vehicle);
                compounds_changed.insert(vehicle);
                taken_over.insert(vehicle);
            }
            if let (Some(vehicle), Some(class)) = (r.i("vehicle_id"), r.text("vehicle_class")) {
                if self.classes.get(&vehicle).map(String::as_str) != Some(class) {
                    self.classes.insert(vehicle, class.to_owned());
                }
            }
            if let (Some(vehicle), Some(t)) = (r.i("vehicle_id"), t) {
                let front = r.text("front_tire_compound_name").map(str::to_owned);
                let rear = r.text("rear_tire_compound_name").map(str::to_owned);
                let series = self.compounds.entry(vehicle).or_default();
                if series
                    .last()
                    .is_none_or(|(_, f, r)| (f, r) != (&front, &rear))
                {
                    series.push((t, front, rear));
                    compounds_changed.insert(vehicle);
                }
            }
            if let (Some(vehicle), Some(name), Some(t)) = (
                r.i("vehicle_id"),
                r.text("driver").filter(|name| !name.is_empty()),
                t,
            ) && self.drivers.seen(vehicle, name, t, self.standings_cursor)
            {
                taken_over.insert(vehicle);
            }

            let (Some(vehicle), Some(laps), Some(at)) =
                (r.i("vehicle_id"), r.i("laps_completed"), t)
            else {
                continue;
            };
            let before = self.laps_completed.get(&vehicle).copied();
            let new_lap = before.is_some_and(|(before, _)| before != laps);
            let ended = match new_lap {
                true => at,
                false => before.map_or(at, |(_, ended)| ended),
            };
            self.laps_completed.insert(vehicle, (laps, ended));
            if new_lap {
                // A lap ended, not another car in the slot (fewer laps), whose lap began unseen
                let ended_lap = before.is_some_and(|(before, _)| laps > before);
                if self.judged.remove(&vehicle) && ended_lap {
                    self.awaiting.insert(vehicle, ended);
                }
                // The lap starting now, judged by how it starts: with the session green, whatever
                // flag the car itself is shown
                // Seen as it began, not after rows went unrecorded (a replay)
                let seen_begin = r
                    .f("lap_start_time")
                    .is_none_or(|start| at - start < OFFICIAL_MATCH);
                if ended_lap
                    && seen_begin
                    && !race
                    && r.i("lap_time_counts").is_some()
                    && matches!(
                        r.text("phase"),
                        Some("green" | "under_yellow" | "under_blue")
                    )
                    && r.text("finish_status")
                        .is_none_or(|status| status == "none")
                {
                    self.judged.insert(vehicle);
                }
            }
            // The first we hear of a car says nothing about a lap ending
            let Some(_) = before else {
                continue;
            };
            let Some(time) = r.f("last_lap_time").filter(|time| *time > 0.0) else {
                continue;
            };
            // Of a lap the line is checked for (LMU, whose times don't repeat to the digit), the
            // last lap's time still showing as, or after, the count changes isn't this lap's
            let checked = self.awaiting.get(&vehicle) == Some(&ended);
            let entries = self.official.entry(vehicle).or_default();
            if checked
                && entries
                    .iter()
                    .rev()
                    .find(|official| official.at < ended)
                    .is_some_and(|before| before.time == Some(time))
            {
                continue;
            }
            // The lap count and its time can come a row apart: the time goes with the count
            let same_lap = entries.last().is_some_and(|last| last.at == ended);
            let late = !new_lap
                && (at - ended) < OFFICIAL_MATCH
                && entries
                    .last()
                    .is_none_or(|last| last.at < ended || last.time != Some(time));
            if !new_lap && !late {
                continue;
            }
            let sectors = chunk_sectors
                .get(&self.standings_cursor)
                .map(|srows| {
                    let mut out = Vec::new();
                    for s in srows {
                        let Some(sec) = s.i("sector").and_then(|sec| usize::try_from(sec).ok())
                        else {
                            continue;
                        };
                        if out.len() <= sec {
                            out.resize(sec + 1, None);
                        }
                        out[sec] = s.f("last_lap").filter(|time| *time > 0.0);
                    }
                    out
                })
                .unwrap_or_default();
            let official = Official {
                at: ended,
                time: Some(time),
                sectors,
            };
            if same_lap {
                entries.pop();
            }
            // The telemetry may have seen the lap end first
            conn.prepare_cached(
                "UPDATE lap_stats SET official_time_s = ? WHERE vehicle_id = ? AND complete = 1 \
                 AND ABS(start_s + time_s - ?) < ?",
            )?
            .execute(params![time, vehicle, ended, OFFICIAL_MATCH])?;
            let laps = rows(
                conn,
                "SELECT lap FROM lap_stats WHERE vehicle_id = ? AND complete = 1 \
                 AND ABS(start_s + time_s - ?) < ?",
                params![vehicle, ended, OFFICIAL_MATCH],
            )?;
            for lap in laps.iter().filter_map(|r| r.i("lap")) {
                write_lap_sectors(conn, vehicle, lap, &official.sectors)?;
            }
            entries.push(official);
        }
        let Self {
            cars,
            drivers,
            stint_ids,
            compounds,
            ..
        } = self;
        for (vehicle, car) in cars
            .iter_mut()
            .filter(|(vehicle, _)| everyone || taken_over.contains(*vehicle))
        {
            resegment(conn, *vehicle, car, drivers.runs(*vehicle), stint_ids)?;
        }
        // Telemetry can finish laps ahead of standings (live lag or chunked catch-up): backfill
        // the tyres now that standings have reached them
        for (vehicle, car) in cars
            .iter()
            .filter(|(vehicle, _)| everyone || compounds_changed.contains(*vehicle))
        {
            let series = compounds.get(vehicle).map_or(&[][..], Vec::as_slice);
            for lap in &car.finished {
                let (front, rear) = lap_tyres(series, lap.end);
                conn.prepare_cached(
                    "UPDATE lap_stats SET front_compound = ?, rear_compound = ? \
                     WHERE vehicle_id = ? AND lap = ?",
                )?
                .execute(params![
                    text_or_null(front),
                    text_or_null(rear),
                    *vehicle,
                    lap.lap
                ])?;
            }
        }
        if let Ok(dv) = conn.query_row("PRAGMA recording.data_version", [], |r| r.get::<_, i64>(0)) {
            let max_t = scalar::<i64>(conn, "SELECT MAX(id) FROM telemetry", [])?.unwrap_or(0);
            let max_s = scalar::<i64>(conn, "SELECT MAX(id) FROM standings", [])?.unwrap_or(0);
            self.standings_ver = Some((dv, max_t, max_s));
        }
        Ok(behind)
    }

    /// Builds `Scoring` from the stream's incrementally-tracked `latest_standings` (+ any brand-new
    /// rows past `standings_cursor`), avoiding `Scoring::load`'s 60,000-row backwards scan.
    fn scoring(&mut self, conn: &Connection, vehicle: Option<i64>) -> anyhow::Result<Scoring> {
        if self.standings_cursor < self.epoch.standings_from && self.latest_standings.is_empty() {
            return Scoring::load(conn, self.epoch, vehicle);
        }
        // Detect rare in-place `UPDATE standings` mutations (used in tests) when `data_version`
        // advances without either `telemetry` or `standings` appending any new rows.
        if let Ok(dv) = conn.query_row("PRAGMA recording.data_version", [], |r| r.get::<_, i64>(0)) {
            let max_t = scalar::<i64>(conn, "SELECT MAX(id) FROM telemetry", [])?.unwrap_or(0);
            let max_s = scalar::<i64>(conn, "SELECT MAX(id) FROM standings", [])?.unwrap_or(0);
            if let Some((prev_dv, prev_t, prev_s)) = self.standings_ver
                && dv != prev_dv
                && max_t == prev_t
                && max_s == prev_s
            {
                let ids: Vec<(i64, i64)> = self
                    .latest_standings
                    .iter()
                    .filter_map(|(&v, r)| Some((v, r.i("id")?)))
                    .collect();
                for (v, id) in ids {
                    if let Some(fresh) = row(conn, "SELECT * FROM standings WHERE id = ?", [id])? {
                        self.latest_standings.insert(v, fresh);
                    }
                }
            }
            self.standings_ver = Some((dv, max_t, max_s));
        }
        let mut cars = self.latest_standings.clone();
        // Catch any tail rows committed since the last `read_standings` chunk without advancing
        // `standings_cursor` (so `read_standings` still processes official times & compounds).
        let after = self.standings_cursor.max(self.epoch.standings_from - 1);
        for r in rows(
            conn,
            "SELECT * FROM standings WHERE id > ? ORDER BY id LIMIT ?",
            params![after, CHUNK],
        )? {
            if let Some(v) = r.i("vehicle_id") {
                cars.insert(v, r);
            }
        }
        Scoring::from_cars(conn, self.epoch, vehicle, cars)
    }

    /// Streams `car_state` rows sequentially up to `last_id` into `Car.states` and
    /// `latest_car_state`, avoiding random cold-chunk lookups in `LapBuild::lap`,
    /// `Writer::write_pass`, and `write_car_now`.
    fn read_car_states(&mut self, conn: &Connection, last_id: i64) -> rusqlite::Result<()> {
        let mut cursor = match self.car_state_cursor {
            Some(c) => c,
            None => {
                let start = car_state_start_cursor(conn, self.session_start)?;
                self.car_state_cursor = Some(start);
                start
            }
        };
        loop {
            let batch = rows(
                conn,
                "SELECT * FROM car_state WHERE id > ?1 ORDER BY id LIMIT ?",
                params![cursor, CHUNK],
            )?;
            let n = batch.len();
            let mut reached_end = false;
            for r in batch {
                let Some(id) = r.i("id") else {
                    continue;
                };
                let Some(tid) = r.i("telemetry_id") else {
                    continue;
                };
                if tid > last_id {
                    reached_end = true;
                    break;
                }
                cursor = id;
                if let Some(vehicle) = r.i("vehicle_id") {
                    let point = CarStatePoint {
                        telemetry_id: tid,
                        last_impact_time: r.f("last_impact_time"),
                        track_limits_steps: r.i("track_limits_steps"),
                    };
                    let car = self.cars.entry(vehicle).or_default();
                    car.states_tracked = true;
                    // Keep sorted by telemetry_id (monotonic in real recordings; safe on out-of-order tests)
                    if car
                        .states
                        .last()
                        .is_none_or(|last| last.telemetry_id <= point.telemetry_id)
                    {
                        car.states.push(point);
                    } else {
                        let pos = car
                            .states
                            .partition_point(|s| s.telemetry_id <= point.telemetry_id);
                        car.states.insert(pos, point);
                    }
                    self.latest_car_state
                        .entry(vehicle)
                        .and_modify(|entry| {
                            if tid >= entry.0 {
                                *entry = (tid, r.clone());
                            }
                        })
                        .or_insert((tid, r));
                }
            }
            self.car_state_cursor = Some(cursor);
            if reached_end || (n as i64) < CHUNK {
                break;
            }
        }
        Ok(())
    }

    /// The car's newest lap may yet be lost at the line: its verdict is to come, or, a lap the
    /// line is checked for, its count isn't in the standings yet. Not to be taken for clean
    /// evidence until then.
    fn verdict_pending(&self, vehicle: i64) -> bool {
        if self.awaiting.contains_key(&vehicle) {
            return true;
        }
        let end = self
            .cars
            .get(&vehicle)
            .and_then(|car| car.finished.last())
            .and_then(|lap| lap.start.zip(lap.time))
            .map(|(start, time)| start + time);
        end.is_some_and(|end| {
            self.judged.contains(&vehicle)
                && self
                    .laps_completed
                    .get(&vehicle)
                    .is_none_or(|(_, ended)| *ended < end - OFFICIAL_MATCH)
        })
    }

    /// Settles the laps whose time can't come any more by the newest telemetry, `now`: standings
    /// rows only come as something changes. With a second's slack, telemetry being written a
    /// little ahead of scoring.
    fn settle_from_telemetry(
        &mut self,
        conn: &Connection,
        now: Option<f64>,
    ) -> rusqlite::Result<()> {
        match now {
            Some(now) => self.settle_untimed(conn, now - 1.0),
            None => Ok(()),
        }
    }

    /// The laps `awaiting` an official time that would have come by `now`, the standings' time:
    /// without one they didn't count, so they're invalid, and so are their corner passes. Not a
    /// lap through the pit lane, which has no time for that.
    fn settle_untimed(&mut self, conn: &Connection, now: f64) -> rusqlite::Result<()> {
        let due = self
            .awaiting
            .iter()
            .filter(|(_, ended)| now - **ended >= OFFICIAL_MATCH)
            .map(|(vehicle, ended)| (*vehicle, *ended))
            .collect::<Vec<_>>();
        for (vehicle, ended) in due {
            self.awaiting.remove(&vehicle);
            let entries = self.official.entry(vehicle).or_default();
            if entries
                .iter()
                .any(|official| (official.at - ended).abs() < OFFICIAL_MATCH)
            {
                continue;
            }
            entries.push(Official {
                at: ended,
                time: None,
                sectors: Vec::new(),
            });
            // The telemetry may have seen the lap end first
            if let Some(car) = self.cars.get_mut(&vehicle) {
                for lap in &mut car.finished {
                    if lap.complete
                        && !lap.pit
                        && lap
                            .start
                            .zip(lap.time)
                            .is_some_and(|(start, time)| (start + time - ended).abs() < OFFICIAL_MATCH)
                    {
                        lap.invalid = true;
                        if car.best_zones.as_ref().is_some_and(|(n, _, _)| *n == lap.lap) {
                            car.best_zones = None;
                        }
                        if car
                            .latest_windows
                            .as_ref()
                            .is_some_and(|(n, _, _)| *n == lap.lap)
                        {
                            car.latest_windows = None;
                        }
                        if self.calibrated_best == Some((vehicle, lap.lap)) {
                            self.calibrated_best = None;
                        }
                    }
                }
            }
            let laps = "SELECT lap FROM lap_stats WHERE vehicle_id = ?1 AND complete = 1 \
                        AND pit = 0 AND ABS(start_s + time_s - ?2) < ?3";
            conn.prepare_cached(&format!(
                "UPDATE corner_passes SET lap_invalid = 1 WHERE vehicle_id = ?1 AND lap IN ({laps})"
            ))?
            .execute(params![vehicle, ended, OFFICIAL_MATCH])?;
            conn.prepare_cached(&format!(
                "UPDATE lap_stats SET invalid = 1 WHERE vehicle_id = ?1 AND lap IN ({laps})"
            ))?
            .execute(params![vehicle, ended, OFFICIAL_MATCH])?;
        }
        Ok(())
    }

    /// Takes in the telemetry's new rows. Whether there are more to read.
    fn apply_telemetry(&mut self, conn: &Connection, samples: &[Sample]) -> rusqlite::Result<bool> {
        let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
            return Ok(false);
        };
        let (first_id, last_id) = (first.id, last.id);

        // Session boundaries belong to the real player
        let mut player_t = self.player_t;
        for sample in samples.iter().filter(|sample| sample.is_player) {
            if let (Some(t), Some(before)) = (sample.session_time, player_t)
                && t < before - 1.0
            {
                let start = frame_start(conn, sample.id, t)?;
                self.start_session(conn, start)?;
                return Ok(true);
            }
            if sample.session_time.is_some() {
                player_t = sample.session_time;
            }
            self.player = Some(sample.vehicle);
        }
        self.player_t = player_t;

        self.read_car_states(conn, last_id)?;
        let wheels = wheel_rows(conn, first_id, last_id)?;
        let Self {
            cars,
            layout,
            track_length,
            official,
            player,
            drivers,
            stint_ids,
            opening_lap,
            cautions,
            wetness,
            rain,
            compounds,
            classes,
            ..
        } = self;
        let writer = Writer {
            conn,
            layout: layout.as_ref(),
            track_length: *track_length,
            official,
            player: *player,
            wetness,
            rain,
            compounds,
            classes,
        };
        let length = writer.layout.map(|layout| layout.length);
        for sample in samples {
            let Some(lap) = sample.lap else {
                // Of no lap, but a stop all the same
                if let Some(car) = cars.get_mut(&sample.vehicle) {
                    car.trail.push(sample);
                }
                continue;
            };
            let vehicle = sample.vehicle;
            // A lap's started or ended: its stints may have too
            let mut laps_changed = false;
            let mut finish_prev: Option<LapBuild> = None;
            {
                let car = cars.entry(vehicle).or_default();
                car.states_tracked = true;
                if car
                    .current
                    .as_ref()
                    .is_some_and(|current| lap < current.lap)
                {
                    if car.is_late_row(sample, lap) {
                        continue;
                    }
                    // Another car in the slot: nothing of the last one's is this one's
                    for table in STREAM_TABLES {
                        conn.execute(
                            &format!("DELETE FROM {table} WHERE vehicle_id = ?"),
                            [vehicle],
                        )?;
                    }
                    // Its drivers the standings leave behind themselves: the telemetry can be in
                    // another session than they are
                    let states = std::mem::take(&mut car.states);
                    *car = Car::default();
                    car.states = states;
                    car.states_tracked = true;
                }
                car.trail.push(sample);
                if wheels.contains_key(&sample.id) {
                    car.wheels_id = Some(sample.id);
                }
                if car
                    .current
                    .as_ref()
                    .is_none_or(|current| current.lap != lap)
                {
                    let mut current = car.current.take();
                    if let Some(ended) = &mut current {
                        ended.caution = ended.overlaps(cautions);
                    }
                    // Its lap 1 over, nothing can replay it now: what it showed of the session's
                    // counting holds for good
                    if let Some(current) = current
                        .as_ref()
                        .filter(|current| current.lap == 1 && lap == 2)
                    {
                        opening_lap.run_and_circuit |= current.stayed_past_its_crossing();
                        opening_lap.run_only |= current.only_a_run_to_the_line(sample.session_time);
                    }
                    // The lap after it is over too, without ever saying when it started
                    let waiting = car.waiting.take();
                    car.waiting = current;
                    if car.waiting.is_some() {
                        finish_prev = waiting;
                    }
                    car.current = Some(LapBuild::new(sample, lap, writer.layout));
                    laps_changed = true;
                }
            }
            if let Some(waiting) = finish_prev {
                writer.finish(vehicle, cars, waiting, None)?;
            }
            let Some(mut current) = cars.get_mut(&vehicle).and_then(|car| car.current.take()) else {
                continue;
            };
            let was_invalid = current.invalid;
            let before_top = current.top;
            let before_crossing = current.line_crossing;
            let start_was_unknown = current.start.is_none();
            current.add(sample, length);
            let before_start = current.has_rows_before_start();
            // A start first reported after crossing requires replay even if recording began
            // exactly at that start: no pre-timer rows need dropping, but geometry needs reset.
            let replay = before_start
                || before_crossing != current.line_crossing
                || (start_was_unknown
                    && length.is_some_and(|length| {
                        line_crossing_after_start(&current.samples, current.start, length).is_some()
                    }));
            if replay || current.top < before_top {
                // What was written of the lap is from before it started
                for table in ["corner_passes", "corner_pass_wheels"] {
                    conn.prepare_cached(&format!(
                        "DELETE FROM {table} WHERE vehicle_id = ? AND lap = ?"
                    ))?
                    .execute(params![vehicle, lap])?;
                }
            }
            if replay {
                current = current.restarted(conn, writer.layout)?;
                // Without the rows before its start, the lap may not have been in the pits
                laps_changed = true;
            } else if let Some(wheels) = wheels.get(&sample.id) {
                current.add_wheels(wheels);
                if let Some(layout) = writer.layout.filter(|_| sample.is_player) {
                    add_rises(&mut current, layout, wheels, sample);
                }
            }
            if current.invalid && !was_invalid {
                // Earlier corners may already be queryable before a later cut invalidates the
                // lap. Keep their flag current so they cannot look like clean references.
                conn.prepare_cached(
                    "UPDATE corner_passes SET lap_invalid = 1 WHERE vehicle_id = ? AND lap = ?",
                )?
                .execute(params![vehicle, lap])?;
            }
            // The next lap's start says this one's time
            let finish_waiting = {
                let car = cars.get_mut(&vehicle).expect("car present");
                if let Some(waiting) = car.waiting.take() {
                    let started = current
                        .start
                        .is_some_and(|start| !waiting.start.is_some_and(|before| before >= start));
                    match started {
                        true => {
                            laps_changed = true;
                            Some(waiting)
                        }
                        false => {
                            car.waiting = Some(waiting);
                            None
                        }
                    }
                } else {
                    None
                }
            };
            if let Some(waiting) = finish_waiting {
                writer.finish(vehicle, cars, waiting, Some(&current))?;
            }
            writer.sample_added(vehicle, &mut current, &cars[&vehicle].stints, cars)?;
            let car = cars.get_mut(&vehicle).expect("car present");
            car.current = Some(current);
            if laps_changed {
                resegment(conn, vehicle, car, drivers.runs(vehicle), stint_ids)?;
            }
        }

        self.cursor = last_id;
        self.last_row = samples
            .last()
            .map(|sample| (sample.session_time, Some(sample.vehicle)));
        Ok(samples.len() as i64 == CHUNK)
    }

    /// The description's layout, if it isn't the one in use: everything's read again with it.
    fn check_layout(&mut self, conn: &Connection, shared: &Shared) -> rusqlite::Result<()> {
        self.checked_layout = Some(Instant::now());
        let session = row(
            conn,
            "SELECT * FROM session WHERE id >= ? ORDER BY id DESC LIMIT 1",
            [self.epoch.session_from],
        )?;
        let name = session.as_ref().and_then(|s| s.text("track"));
        let session_length = session.as_ref().and_then(|s| s.f("track_length"));
        // Without one, the layout comes from the player's lap (see `find_braking_zones`)
        let found = read_track(&shared.path, name).and_then(|mut track| {
            let length = track_length(&track, session_length).filter(|l| *l > 0.0)?;
            if let Some(applied) = applied_shift(shared, &track) {
                shift_track(&mut track, applied / length);
            }
            let pit_entry_m = num(&track, "pitentry").map(|entry| entry.rem_euclid(1.0) * length);
            let turns = track_turns(&track, length);
            (!turns.is_empty()).then_some((turns, length, pit_entry_m))
        });
        let Some((turns, length, pit_entry_m)) = found else {
            if self.layout.as_ref().is_some_and(|l| l.source == TRACK_DATA) {
                self.layout = None;
                if let Some(epoch_track) = &mut self.epoch_track {
                    epoch_track.pit_entry_m = None;
                }
                self.rewind(conn)?;
            }
            return Ok(());
        };
        let layout = layout(turns, length, TRACK_DATA);
        if self.layout.as_ref() != Some(&layout) {
            self.layout = Some(layout);
            if let Some(epoch_track) = &mut self.epoch_track {
                epoch_track.pit_entry_m = pit_entry_m;
            }
            // Another description (or the first) is lined up with the laps there are, not only
            // the next; moved by a calibration, the same lap again leaves it be (see `calibrate`)
            self.calibrated_laps = None;
            self.calibrated_best = None;
            self.rewind(conn)?;
        }
        Ok(())
    }

    /// Lines the description up with the laps, once the player has completed another: the layout
    /// moves if that takes more than a car's error in finding its apexes.
    fn calibrate(&mut self, conn: &Connection, shared: &Shared) -> anyhow::Result<()> {
        let player_laps = self
            .player
            .and_then(|player| self.cars.get(&player))
            .map_or(0, |car| car.finished.len());
        let all_laps = self
            .cars
            .values()
            .map(|car| car.finished.len())
            .sum::<usize>();
        // Once the player has laps, only theirs count; until then, anyone's might be usable
        let laps = (player_laps, if player_laps > 0 { 0 } else { all_laps });
        if all_laps == 0 || self.calibrated_laps.is_some_and(|before| before >= laps) {
            return Ok(());
        }
        // One snapshot of the recording, of the epoch the laps are from: another one's track isn't
        // fitted to them (the next tick starts it)
        let snapshot = conn.unchecked_transaction()?;
        if active_epoch(conn)?.id != self.epoch.id {
            return Ok(());
        }
        self.calibrated_laps = Some(laps);

        let session = row(
            conn,
            "SELECT * FROM session WHERE id >= ? ORDER BY id DESC LIMIT 1",
            [self.epoch.session_from],
        )?;
        let name = session.as_ref().and_then(|s| s.text("track"));
        let session_length = session.as_ref().and_then(|s| s.f("track_length"));
        let Some(track) = read_track(&shared.path, name) else {
            return Ok(());
        };
        let Some(length) = track_length(&track, session_length).filter(|l| *l > 0.0) else {
            return Ok(());
        };
        let Some(calibration) = self.fit_calibration(conn, &track, length)? else {
            return Ok(());
        };
        // Read: the layout below may write
        drop(snapshot);
        let track = track_key(&track);
        let applied = lock(&shared.calibration)
            .as_ref()
            .filter(|applied| applied.track == track)
            .map(|applied| applied.calibration);
        if applied.is_some_and(|applied| !calibration.improves_on(&applied)) {
            return Ok(());
        }
        // Less than `SHIFT_MIN` from where it is (not moved, without a calibration), the
        // description stays there: later laps are held to this one's turns all the same
        let current = applied.map_or(0.0, |applied| applied.shift);
        let moved = (calibration.shift - current).abs() >= SHIFT_MIN;
        let calibration = Calibration {
            shift: if moved { calibration.shift } else { current },
            ..calibration
        };
        if moved {
            log::info!(
                "Track description moved {:+.0} m to line up with lap {} ({} of {} turns)",
                calibration.shift,
                calibration.lap,
                calibration.matched,
                calibration.turns
            );
        }
        *lock(&shared.calibration) = Some(AppliedCalibration { track, calibration });
        if moved {
            self.check_layout(conn, shared)?;
        }
        Ok(())
    }

    /// Lines the description's turns up with the corners of the player's best lap (or, before the
    /// player has one, the quickest cars'). `None` when that lap was lined up with already, or
    /// there's no telling.
    fn fit_calibration(
        &mut self,
        conn: &Connection,
        track: &Json,
        length: f64,
    ) -> anyhow::Result<Option<Calibration>> {
        let apexes = track_turns(track, length)
            .into_iter()
            .map(|turn| turn.apex)
            .collect::<Vec<_>>();
        if apexes.len() < SHIFT_MIN_MATCHED {
            return Ok(None);
        }

        let mut vehicles = self.player.into_iter().collect::<Vec<_>>();
        let player_has_clean = self.player.is_some_and(|p| {
            self.cars.get(&p).is_some_and(|car| {
                car.finished
                    .iter()
                    .any(|lap| lap.complete && !lap.pit && !lap.refuelled && lap.green && !lap.invalid && lap.time.is_some())
            })
        });
        if !player_has_clean {
            let mut others = self
                .latest_standings
                .iter()
                .filter(|(vehicle, _)| Some(**vehicle) != self.player)
                .filter_map(|(vehicle, car)| {
                    Some((car.f("best_lap_time").filter(|t| *t > 0.0)?, *vehicle))
                })
                .collect::<Vec<_>>();
            others.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal));
            vehicles.extend(others.into_iter().take(3).map(|(_, v)| v));
        }

        // Not another car's lap that may yet be lost at the line (the player's is waited for)
        for vehicle in vehicles
            .into_iter()
            .filter(|vehicle| !self.verdict_pending(*vehicle))
        {
            let Some(car) = self.cars.get(&vehicle) else {
                continue;
            };
            // Check cached best-lap braking zones first to avoid re-scanning old `telemetry` chunks,
            // only when the cached lap is still the car's top clean candidate.
            let top_clean_lap = best_laps(&car.finished)
                .into_iter()
                .find(|lap| !lap.invalid)
                .map(|lap| lap.lap);
            if let Some((best_no, best_len, zones)) = &car.best_zones
                && (*best_len - length).abs() < 1e-6
                && top_clean_lap == Some(*best_no)
            {
                let candidate = (vehicle, *best_no);
                if self.calibrated_best == Some(candidate) {
                    return Ok(None);
                }
                self.calibrated_best = Some(candidate);
                let corners = zones.iter().map(|&(_, apex)| apex).collect::<Vec<_>>();
                return Ok(
                    fit_shift(&apexes, &corners, length).map(|(shift, matched)| Calibration {
                        shift,
                        matched,
                        turns: apexes.len(),
                        vehicle,
                        lap: *best_no,
                        player: self.player == Some(vehicle),
                    }),
                );
            }
            // A cut can distort the alignment of a published description. Keep calibration
            // clean-only; its uncalibrated description still supplies corner observations.
            let Some((lap, trace)) = best_seen_lap(conn, vehicle, &car.finished, length, false)?
            else {
                continue;
            };
            let candidate = (vehicle, lap.lap);
            if self.calibrated_best == Some(candidate) {
                return Ok(None);
            }
            self.calibrated_best = Some(candidate);
            let corners = trace
                .braking_zones()
                .into_iter()
                .map(|(_, apex)| apex)
                .collect::<Vec<_>>();
            return Ok(
                fit_shift(&apexes, &corners, length).map(|(shift, matched)| Calibration {
                    shift,
                    matched,
                    turns: apexes.len(),
                    vehicle,
                    lap: lap.lap,
                    player: self.player == Some(vehicle),
                }),
            );
        }
        Ok(None)
    }

    /// Without a description, find corners from a representative player lap (invalidated is
    /// usable too): everything's read again with them, earlier laps included.
    fn find_braking_zones(&mut self, conn: &Connection) -> anyhow::Result<()> {
        if self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.source != "braking zones" || !self.zones_from_fallback)
        {
            return Ok(());
        }
        let Some(vehicle) = self.player else {
            return Ok(());
        };
        if self.verdict_pending(vehicle) {
            return Ok(());
        }
        let Some(car) = self.cars.get(&vehicle) else {
            return Ok(());
        };
        let Some(lap) = best_lap(&car.finished) else {
            return Ok(());
        };
        let tried = (vehicle, car.finished.len());
        if self.zones_from == Some(tried) {
            return Ok(());
        }
        self.zones_from = Some(tried);
        let session_length = scalar::<f64>(
            conn,
            "SELECT track_length FROM session WHERE id >= ? ORDER BY id DESC LIMIT 1",
            [self.epoch.session_from],
        )
        .ok()
        .flatten()
        .filter(|length| *length > 0.0);
        let length = match session_length {
            Some(length) => Some(length),
            None => scalar::<f64>(
                conn,
                "SELECT MAX(lap_distance) FROM telemetry WHERE vehicle_id = ? AND id BETWEEN ? AND ?",
                params![vehicle, lap.first_id, lap.last_id],
            )?,
        };
        let Some(length) = length.filter(|length| *length > 0.0) else {
            return Ok(());
        };
        let Some((lap, trace)) = best_seen_lap(conn, vehicle, &car.finished, length, true)? else {
            return Ok(());
        };
        // Keep the fallback stable while replaying it; replace it only with clean evidence.
        let fallback = lap.invalid || !lap.green;
        if self.layout.is_some() && fallback {
            return Ok(());
        }
        let turns = trace
            .braking_zones()
            .into_iter()
            .enumerate()
            .map(|(k, (start, apex))| Turn {
                label: format!("braking zone {}", k + 1),
                direction: None,
                scale: None,
                start,
                apex,
                end: (apex + 60.0).min(length),
            })
            .collect::<Vec<_>>();
        if turns.is_empty() {
            return Ok(());
        }
        self.layout = Some(layout(turns, length, "braking zones"));
        self.zones_from_fallback = fallback;
        self.rewind(conn)?;
        Ok(())
    }

    /// The player's setup tables, for the player's car as the standings name it (see
    /// `setup_player`) and this session as scoring names it. Skips reading `setup_history` (which
    /// joins cold `telemetry` rows) when neither `setup_set` nor the session/stints changed.
    fn write_setup(&mut self, conn: &Connection, fresh: &Fresh) -> rusqlite::Result<()> {
        use rusqlite::OptionalExtension;
        let has_setup = has_table(conn, "setup_set")? && has_table(conn, "setup")?;
        if !has_setup {
            if self.setup_cache.take().is_some() {
                conn.execute("DELETE FROM setup_now", [])?;
                conn.execute("DELETE FROM setup_changes", [])?;
            }
            return Ok(());
        }
        let max_set_id = scalar::<i64>(conn, "SELECT MAX(id) FROM setup_set", [])?;
        let (session_type, session_number): (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT session_type, session_number FROM session ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        // Before the player has telemetry, `setup_player` may resolve from standings as they arrive.
        let standings_tail = match self.player {
            Some(_) => None,
            None => scalar::<i64>(conn, "SELECT MAX(id) FROM standings", [])?,
        };
        let player_stints: Vec<(i64, i64)> = self
            .player
            .and_then(|player| fresh.stints.get(&player))
            .map_or_else(Vec::new, |stints| {
                stints.iter().map(|s| (s.id, s.number)).collect()
            });
        let key = SetupKey {
            max_set_id,
            session_start: self.session_start,
            session_type: session_type.clone(),
            session_number,
            player: self.player,
            standings_tail,
            player_stints,
        };
        if let Some(cached) = self.setup_cache.as_ref().filter(|c| c.key == key) {
            if let Some(summary) = &cached.summary {
                conn.execute(
                    "UPDATE race_state SET setup_file = ?, setup_modified = ?, setup_as_of_lap = ?",
                    rusqlite::params![summary.file_name, summary.modified, summary.as_of_lap],
                )?;
            }
            return Ok(());
        }
        conn.execute("DELETE FROM setup_now", [])?;
        conn.execute("DELETE FROM setup_changes", [])?;
        let player = setup_player(conn)?.or(self.player);
        let stints = player
            .and_then(|player| fresh.stints.get(&player))
            .map_or(&[][..], Vec::as_slice);
        let session = SessionRows {
            first: self.session_start,
            session_type,
            session_number,
        };
        let summary = write_setup(conn, player, session, stints)?;
        self.setup_cache = Some(SetupCache { key, summary });
        Ok(())
    }

    /// Refreshes the `*_now` tables only when the recording or stream state has moved since the
    /// last successful refresh.
    pub fn refresh_if_stale(
        &mut self,
        conn: &Connection,
        shared: &Shared,
    ) -> anyhow::Result<Option<String>> {
        if self.now_written
            && self.refreshed_at.is_some()
            && let Some(prev) = &self.refreshed
            && let Ok(Some(now)) = self.refresh_fingerprint(conn, shared)
            && prev.same_inputs(&now)
        {
            return Ok(prev.note.clone());
        }
        self.refresh_now(conn, shared)
    }

    fn refresh_fingerprint(
        &self,
        conn: &Connection,
        shared: &Shared,
    ) -> rusqlite::Result<Option<RefreshFingerprint>> {
        // `PRAGMA recording.data_version` advances on every commit to `recording` by any other
        // connection (inserts, in-place updates, setup/event/sector tables alike).
        let data_version: Option<i64> = conn
            .query_row("PRAGMA recording.data_version", [], |row| row.get(0))
            .ok();
        let Some(data_version) = data_version else {
            return Ok(None);
        };
        let strategy_version = shared.strategy.as_ref().map_or(0, |handle| handle.version());
        Ok(Some(RefreshFingerprint {
            data_version,
            epoch: active_epoch(conn)?.id,
            cursor: self.cursor,
            standings_cursor: self.standings_cursor,
            session_cursor: self.session_cursor,
            behind: self.behind,
            failed: self.failed,
            strategy_version,
        }))
    }

    /// Writes the tables of how things are now, and says what it couldn't: one car's trouble isn't
    /// the others', and a query is better off told than given an empty field. If it fails, they're
    /// left empty: rolled back, they'd be the last refresh's, maybe of another epoch.
    pub fn refresh_now(
        &mut self,
        conn: &Connection,
        shared: &Shared,
    ) -> anyhow::Result<Option<String>> {
        // Written once the refresh has written them, whatever else it couldn't
        self.now_written = false;
        self.refreshed = None;
        let refreshed = self.write_refresh(conn, shared);
        self.refreshed_at = Some(Instant::now());
        match refreshed {
            Ok((note, fp)) => {
                if self.now_written
                    && let Some(fp) = fp
                {
                    self.refreshed = Some(RefreshState {
                        fp,
                        note: note.clone(),
                    });
                }
                Ok(note)
            }
            Err(e) => {
                self.now_written = false;
                self.setup_cache = None;
                self.earlier_cache = None;
                for table in NOW_TABLES {
                    if let Err(e) = conn.execute(&format!("DELETE FROM {table}"), []) {
                        log::debug!("{table} wasn't emptied after a failed refresh: {e}");
                    }
                }
                Err(e)
            }
        }
    }

    fn write_refresh(
        &mut self,
        conn: &Connection,
        shared: &Shared,
    ) -> anyhow::Result<(Option<String>, Option<RefreshFingerprint>)> {
        let tx = conn.unchecked_transaction()?;
        for table in VOLATILE_NOW_TABLES {
            conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
        let mut problems = Vec::new();
        // How things are now, of the epoch the stream tables are about (the transaction reads one
        // snapshot of the recording)
        let epoch_id = active_epoch(conn)?.id;
        if epoch_id != self.epoch.id {
            for table in [
                "earlier_laps",
                "earlier_lap_wheel_stats",
                "setup_now",
                "setup_changes",
            ] {
                conn.execute(&format!("DELETE FROM {table}"), [])?;
            }
            self.setup_cache = None;
            self.earlier_cache = None;
            tx.commit()?;
            return Ok((
                Some("the recording moved on to another session since: ask again".to_owned()),
                None,
            ));
        }
        // Capture `data_version` and `strategy_version` inside this snapshot (before reading
        // `strategy`), so any commit landing after `tx` started invalidates the cached refresh.
        let data_version: Option<i64> = conn
            .query_row("PRAGMA recording.data_version", [], |row| row.get(0))
            .ok();
        let strategy_version = shared.strategy.as_ref().map_or(0, |handle| handle.version());
        let mut fresh = Fresh {
            stints: self.stints(conn, &mut problems),
            ..Fresh::default()
        };
        match self.write_now(conn, shared, &mut fresh, &mut problems) {
            Ok(()) => self.now_written = true,
            Err(e) => problems.push(format!("{e:#}")),
        }
        // Without a player's car too: they're the recording's
        self.write_stints(conn, &fresh, &mut problems);
        if let Err(e) = self.write_setup(conn, &fresh) {
            problems.push(format!("setup_now: {e}"));
        }
        if let Err(e) = self.write_drivers(conn) {
            problems.push(format!("drivers_now: {e}"));
        }
        if let Err(e) = self.write_earlier(conn) {
            problems.push(format!("earlier_laps: {e}"));
        }
        if let Err(e) = self.write_weather(conn) {
            problems.push(format!("weather_now: {e}"));
        }
        if let Some(strategy) = &shared.strategy
            && let Err(e) = feed::write_strategy_now(conn, strategy)
        {
            problems.push(format!("strategy_now: {e}"));
        }
        if let Err(e) = tx.commit() {
            self.forget_stints();
            return Err(e.into());
        }
        // Only what's worked out from all of it is kept: a car still being read could be in a stint
        // it's long finished
        if !self.behind && !self.failed {
            for (vehicle, (columns, keep)) in fresh.projections {
                if !keep {
                    continue;
                }
                if let Some(stint) = fresh.stints.get(&vehicle).and_then(|stints| stints.last()) {
                    let saved = self.projections.entry(vehicle).or_default();
                    saved.retain(|saved| !saved.is(stint));
                    saved.push(Saved {
                        start: stint.start.clone(),
                        columns,
                    });
                }
            }
        }
        let fp = data_version.map(|data_version| RefreshFingerprint {
            data_version,
            epoch: epoch_id,
            cursor: self.cursor,
            standings_cursor: self.standings_cursor,
            session_cursor: self.session_cursor,
            behind: self.behind,
            failed: self.failed,
            strategy_version,
        });
        Ok(((!problems.is_empty()).then(|| problems.join("; ")), fp))
    }

    /// Every car's stints as they stand, its rows put right if they've changed: a lap's gone on,
    /// and a stop with it. A car with no laps has them from its drivers alone.
    fn stints(&mut self, conn: &Connection, problems: &mut Vec<String>) -> CarStints {
        let Self {
            cars,
            drivers,
            stint_ids,
            ..
        } = self;
        let mut stints = CarStints::new();
        for (vehicle, car) in cars.iter_mut() {
            if let Err(e) = resegment(conn, *vehicle, car, drivers.runs(*vehicle), stint_ids) {
                problems.push(format!("car {vehicle}'s stints: {e}"));
            }
            stints.insert(*vehicle, car.stints.clone());
        }
        for (vehicle, runs) in &drivers.runs {
            stints
                .entry(*vehicle)
                .or_insert_with(|| numbered(*vehicle, segment(&[], runs), stint_ids));
        }
        stints
    }

    /// `earlier_laps` and `earlier_lap_wheel_stats`, in the order they were carried over.
    fn write_earlier(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        // As the scoring has it now: an epoch's first rows can come before its session's
        let session = row(
            conn,
            "SELECT session_type, session_number FROM session WHERE id >= ? \
             ORDER BY id DESC LIMIT 1",
            [self.epoch.session_from],
        )?;
        let key = (
            self.epoch.id,
            self.runs,
            self.earlier.len(),
            session.as_ref().and_then(|s| s.text("session_type")).map(str::to_owned),
            session.as_ref().and_then(|s| s.i("session_number")),
        );
        if self.earlier_cache.as_ref() == Some(&key) {
            return Ok(());
        }
        conn.execute("DELETE FROM earlier_laps", [])?;
        conn.execute("DELETE FROM earlier_lap_wheel_stats", [])?;
        for earlier in &self.earlier {
            let lap = &earlier.lap;
            let this_session = earlier.this_session(session.as_ref(), self.runs);
            // What a lap is called in both tables
            let identity: Columns = vec![
                (
                    "session_type",
                    text_or_null(earlier.session_type.as_deref()),
                ),
                ("session_number", integer(earlier.session_number)),
                ("this_session", flag(this_session)),
                ("car", text_or_null(earlier.car.as_deref())),
                ("lap", Value::Integer(lap.lap)),
            ];
            let mut columns = identity.clone();
            columns.extend([
                ("time_s", real(lap.time)),
                ("complete", flag(lap.complete)),
                ("green", flag(lap.green)),
                ("invalid", flag(lap.invalid)),
                ("pit", flag(lap.pit)),
                ("fuel_used_l", real(lap.fuel_used)),
                ("energy_used_pct", real(lap.energy_used_pct())),
                ("wetness_avg_pct", real(earlier.wetness_avg_pct)),
                ("track_c", real(earlier.track_c)),
                ("compound", text_or_null(earlier.compound.as_deref())),
            ]);
            insert(conn, "earlier_laps", columns)?;
            for wheel in &earlier.wheels {
                let mut columns = identity.clone();
                columns.extend(wheel.iter().cloned());
                insert(conn, "earlier_lap_wheel_stats", columns)?;
            }
        }
        self.earlier_cache = Some(key);
        Ok(())
    }

    /// `weather_now`: no row until the water is followed. Its times are session times.
    fn write_weather(&self, conn: &Connection) -> rusqlite::Result<()> {
        let Some(weather) = &self.weather else {
            return Ok(());
        };
        let Some(now) = weather.now() else {
            return Ok(());
        };
        let surprise = now.surprise.as_ref();
        let outlook = now.outlook.as_ref();
        insert(
            conn,
            "weather_now",
            vec![
                (
                    "rain_level",
                    real(Some(LEVELS[usize::from(now.state.level)])),
                ),
                ("raining", real(weather.raining())),
                ("water", real(Some(now.state.water))),
                (
                    "wetness_step_pct",
                    real(percent(Some(STEPS[usize::from(now.state.step)]))),
                ),
                ("track_c", real(Some(now.state.track_c))),
                ("dew_point_c", real(weather.dew_point_c())),
                ("forecast_score", real(surprise.map(|s| s.forecast))),
                ("plan_score", real(surprise.and_then(|s| s.plan))),
                ("label", text_or_null(surprise.map(|s| s.label.as_str()))),
                ("computed_at", real(surprise.map(|s| s.at))),
                (
                    "rain_in_10_min_pct",
                    real(outlook.map(|o| o.rain_in_10_min_pct)),
                ),
                (
                    "rain_in_30_min_pct",
                    real(outlook.map(|o| o.rain_in_30_min_pct)),
                ),
                (
                    "dry_in_30_min_pct",
                    real(outlook.map(|o| o.dry_in_30_min_pct)),
                ),
                (
                    "median_wetness_in_30_min_pct",
                    real(percent(outlook.map(|o| o.median_wetness_in_30_min))),
                ),
            ],
        )
    }

    fn write_drivers(&self, conn: &Connection) -> rusqlite::Result<()> {
        for (id, driver) in (1..).zip(&self.drivers.known) {
            if driver.gone {
                continue;
            }
            insert(
                conn,
                "drivers_now",
                vec![
                    ("driver_id", Value::Integer(id)),
                    ("vehicle_id", Value::Integer(driver.vehicle)),
                    ("name", Value::Text(driver.name.clone())),
                    ("first_seen_s", real(Some(driver.first_seen))),
                    ("last_seen_s", real(Some(driver.last_seen))),
                ],
            )?;
        }
        Ok(())
    }

    /// Every stint so far: what it's done, and what it was on course for when last worked out.
    fn write_stints(&self, conn: &Connection, fresh: &Fresh, problems: &mut Vec<String>) {
        for (vehicle, stints) in &fresh.stints {
            let laps = match (fresh.laps.get(vehicle), self.cars.get(vehicle)) {
                (Some(laps), _) => Cow::Borrowed(laps.as_slice()),
                (None, Some(car)) => match car.laps(conn, *vehicle, self.track_length) {
                    Ok(laps) => Cow::Owned(laps),
                    Err(e) => {
                        problems.push(format!("car {vehicle}'s stints: {e}"));
                        continue;
                    }
                },
                (None, None) => Cow::Owned(Vec::new()),
            };
            let places = places(&laps, stints);
            // Only the player's laps of earlier sessions are kept
            let fallback = fresh
                .fallback
                .as_ref()
                .filter(|_| Some(*vehicle) == self.player);
            for (i, segment) in stints.iter().enumerate() {
                let stint = Stint::new(&laps, &places, stints, i, fallback);
                let mut columns = stint_row(*vehicle, segment, &stint);
                let fresh = fresh
                    .projections
                    .get(vehicle)
                    .filter(|_| i + 1 == stints.len())
                    .map(|(columns, _)| columns);
                let saved = self
                    .projections
                    .get(vehicle)
                    .and_then(|saved| saved.iter().find(|saved| saved.is(segment)))
                    .map(|saved| &saved.columns);
                if let Some(projection) = fresh.or(saved) {
                    columns.extend(projection.iter().cloned());
                }
                if let Err(e) = insert(conn, "stints", columns) {
                    problems.push(format!("car {vehicle}'s stints: {e}"));
                }
            }
        }
    }

    fn write_now(
        &mut self,
        conn: &Connection,
        shared: &Shared,
        fresh: &mut Fresh,
        problems: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        let ctx = match Ctx::new(conn, shared) {
            Ok(ctx) => ctx,
            Err(e) => {
                // No player's car in the epoch yet (in the garage, say): the event, the forecast
                // and the plans from the earlier sessions are known all the same
                if let Err(e) = self.write_sessions_alone(conn, fresh, problems) {
                    problems.push(format!("sessions_now: {e:#}"));
                }
                return Err(e);
            }
        };
        let sc = self.scoring(conn, Some(ctx.vehicle))?;
        ctx.set_scoring(sc);
        let sc = ctx.scoring()?;
        fresh.fallback = fallback(
            &self.earlier,
            self.runs,
            sc.session.as_ref(),
            player_car(sc),
        );
        let frame = ctx.frame()?;
        let now = ctx.player.f("session_time");
        let (ids, place, exact) = positions(&ctx, &frame)?;

        if let Err(e) = self.write_race_state(&ctx, sc, now) {
            problems.push(format!("race_state: {e}"));
        }

        let mut vehicles = sc.cars.keys().copied().collect::<Vec<_>>();
        vehicles.extend(frame.keys().copied());
        vehicles.sort_unstable();
        vehicles.dedup();

        for vehicle in vehicles {
            let order = (ids.as_slice(), &place, exact);
            let laps = match self.cars.get(&vehicle) {
                Some(car) => match car.laps(conn, vehicle, self.track_length) {
                    Ok(laps) => laps,
                    Err(e) => {
                        problems.push(format!("car {vehicle}: {e}"));
                        continue;
                    }
                },
                None => Vec::new(),
            };
            let stints = fresh.stints.get(&vehicle).map_or(&[][..], Vec::as_slice);
            let fallback = fresh.fallback.as_ref();
            let projection = match self.write_car_now(
                &ctx, sc, &frame, vehicle, now, order, stints, &laps, fallback,
            ) {
                Ok(projection) => projection,
                Err(e) => {
                    problems.push(format!("car {vehicle}: {e}"));
                    None
                }
            };
            if let Some(projection) = projection {
                fresh.projections.insert(vehicle, projection);
            }
            fresh.laps.insert(vehicle, laps);
        }
        if let Err(e) = write_forecast(conn, sc, now) {
            problems.push(format!("forecast_now: {e}"));
        }
        // A race plan's pace and use a lap: the player's current stint's, or the earlier session's
        let fallback = fresh.fallback.as_ref();
        let player = self.player.and_then(|player| {
            let laps = fresh.laps.get(&player)?;
            let stints = fresh
                .stints
                .get(&player)
                .filter(|stints| !stints.is_empty())?;
            let places = places(laps, stints);
            Some(Stint::new(
                laps,
                &places,
                stints,
                stints.len() - 1,
                fallback,
            ))
        });
        let stint = player.or_else(|| fallback.map(Stint::earlier));
        // Without the car's tank, the one on the earlier session's laps when the plan's are those
        let tank = ctx.player.f("fuel_capacity").or_else(|| {
            let borrowed = stint.as_ref()?.baseline_source == Some("earlier session");
            fallback.filter(|_| borrowed)?.tank
        });
        let laps = self.player.and_then(|player| fresh.laps.get(&player));
        let started = started(sc.player.as_ref(), laps.map_or(&[][..], Vec::as_slice));
        if let Err(e) = write_sessions(conn, sc, now, stint.as_ref(), tank, started) {
            problems.push(format!("sessions_now: {e}"));
        }
        Ok(())
    }

    /// `forecast_now`, `sessions_now` and `rules_now` without the player's telemetry in the epoch
    /// yet: the plans from the earlier sessions' laps, on the tank the player's car had on them.
    fn write_sessions_alone(
        &mut self,
        conn: &Connection,
        fresh: &mut Fresh,
        problems: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        let sc = self.scoring(conn, None)?;
        // On the session's clock, as `quick` says the forecast before driving
        let now = sc.session.as_ref().and_then(|s| s.f("session_time"));
        if let Err(e) = write_forecast(conn, &sc, now) {
            problems.push(format!("forecast_now: {e}"));
        }
        fresh.fallback = fallback(
            &self.earlier,
            self.runs,
            sc.session.as_ref(),
            player_car(&sc),
        );
        let tank = fresh.fallback.as_ref().and_then(|fallback| fallback.tank);
        let stint = fresh.fallback.as_ref().map(Stint::earlier);
        let started = started(sc.player.as_ref(), &[]);
        // Without the player's clock, no time left
        write_sessions(conn, &sc, None, stint.as_ref(), tank, started)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_car_now(
        &mut self,
        ctx: &Ctx,
        sc: &Scoring,
        frame: &BTreeMap<i64, Row>,
        vehicle: i64,
        now: Option<f64>,
        order: (&[i64], &HashMap<i64, usize>, bool),
        stints: &[Segment],
        laps: &[Lap],
        fallback: Option<&Fallback>,
    ) -> rusqlite::Result<Option<(Columns, bool)>> {
        let conn = ctx.conn;
        // The player's own row is the newest, with its car_state values. For opponents, reuse the
        // sequentially-tracked `latest_car_state` to avoid jumping back to cold `BONOVFS1` chunks.
        let telemetry = match vehicle == ctx.vehicle {
            true => Some(ctx.player.clone()),
            false => match frame.get(&vehicle) {
                None => None,
                Some(r) => {
                    let tid = r.i("id");
                    if let (Some(tid), Some((state_tid, state))) =
                        (tid, self.latest_car_state.get(&vehicle))
                        && tid <= self.cursor
                        && *state_tid <= tid
                    {
                        Some(with_state_row(r, state))
                    } else if let Some(tid) = tid {
                        match car_state(conn, vehicle, tid)? {
                            Some(state) => {
                                let merged = with_state_row(r, &state);
                                if tid <= self.cursor && self.car_state_cursor.is_some() {
                                    let stid = state.i("telemetry_id").unwrap_or(0);
                                    self.latest_car_state
                                        .entry(vehicle)
                                        .and_modify(|e| {
                                            if stid >= e.0 {
                                                *e = (stid, state.clone());
                                            }
                                        })
                                        .or_insert((stid, state));
                                }
                                Some(merged)
                            }
                            None => Some(r.clone()),
                        }
                    } else {
                        Some(r.clone())
                    }
                }
            },
        };
        let current = stints.last();
        self.write_car(
            ctx,
            sc,
            vehicle,
            telemetry.as_ref(),
            now,
            order,
            current.map(|stint| stint.id),
        )?;
        let cached_sectors = sc
            .cars
            .get(&vehicle)
            .and_then(|st| st.i("id"))
            .and_then(|id| {
                self.latest_standing_sectors
                    .get(&vehicle)
                    .filter(|(sid, _)| *sid == id)
                    .map(|(_, rows)| rows.as_slice())
            });
        write_sectors(ctx, sc, vehicle, cached_sectors)?;
        let Some(telemetry) = &telemetry else {
            return Ok(None);
        };
        let places = places(laps, stints);
        let fallback = fallback.filter(|_| Some(vehicle) == self.player);
        let stint = current.map(|_| Stint::new(laps, &places, stints, stints.len() - 1, fallback));
        let frac = lap_fraction(
            stint.as_ref().and_then(|stint| stint.avg_time),
            telemetry,
            now,
            sc.session.as_ref().and_then(|s| s.f("track_length")),
            self.cars.get(&vehicle).and_then(|car| car.current.as_ref()),
        );
        let wheels_id = self.cars.get(&vehicle).and_then(|car| car.wheels_id);
        write_wheels(ctx, vehicle, telemetry, wheels_id, laps, frac)?;
        let in_the_pits =
            telemetry.b("in_pit_lane") || laps.last().is_some_and(|lap| lap.pit || lap.refuelled);
        let projection = stint.filter(|_| !laps.is_empty()).map(|stint| {
            // By the car's own laps: another car can have driven while the player hasn't
            let started = started(sc.cars.get(&vehicle), laps);
            let columns = projection(sc, frame, vehicle, telemetry, &stint, frac, now, started);
            (columns, !in_the_pits)
        });

        // How the lap in progress stands
        if let Some(car) = self.cars.get(&vehicle) {
            let writer = Writer {
                conn,
                layout: self.layout.as_ref(),
                track_length: self.track_length,
                official: &self.official,
                player: self.player,
                wetness: &self.wetness,
                rain: &self.rain,
                compounds: &self.compounds,
                classes: &self.classes,
            };
            let builds = car.waiting.iter().chain(&car.current);
            for (lap, build) in laps.iter().skip(car.finished.len()).zip(builds) {
                let tyres = Some(build).filter(|_| vehicle == ctx.vehicle);
                writer.write_lap(vehicle, car, lap, tyres)?;
            }
        }
        Ok(projection)
    }

    fn write_race_state(&self, ctx: &Ctx, sc: &Scoring, now: Option<f64>) -> rusqlite::Result<()> {
        // Without a session row yet, what's known without one is still known
        let empty = Row {
            columns: Arc::default(),
            values: Vec::new(),
        };
        let s = sc.session.as_ref().unwrap_or(&empty);
        let age = staleness(&ctx.shared.path);
        let (start_t, end_t) = (s.f("pit_window_start_time"), s.f("pit_window_end_time"));
        let opens = start_t
            .zip(now)
            .map(|(t, now)| t - now)
            .filter(|t| *t > 0.0);
        let closes = end_t.zip(now).map(|(t, now)| t - now).filter(|t| *t > 0.0);
        let wind = s.f("wind_x").zip(s.f("wind_z")).map(|(x, z)| x.hypot(z));
        insert(
            ctx.conn,
            "race_state",
            vec![
                ("session_type", copy(s, "session_type")),
                ("session_number", copy(s, "session_number")),
                ("phase", copy(s, "phase")),
                ("track", copy(s, "track")),
                ("track_length_m", copy(s, "track_length")),
                ("max_laps", copy(s, "max_laps")),
                ("session_time_s", real(now)),
                ("time_left_s", real(sc.time_left(now))),
                (
                    "leader_laps_completed",
                    integer(sc.order().first().and_then(|r| r.i("laps_completed"))),
                ),
                ("player_vehicle_id", Value::Integer(ctx.vehicle)),
                ("session_first_id", Value::Integer(self.session_start)),
                ("latest_telemetry_id", Value::Integer(ctx.last_id)),
                ("data_age_s", real(age)),
                ("is_stale", flag(age.is_some_and(|age| age > 10.0))),
                (
                    "corner_source",
                    text_or_null(self.layout.as_ref().map(|layout| layout.source)),
                ),
                ("derived_catching_up", flag(self.behind || self.failed)),
                ("full_course_yellow", copy(s, "full_course_yellow")),
                // Unknown where the simulator doesn't say (the player's flag is in cars_now)
                (
                    "local_yellow",
                    match sc.sector_yellows {
                        true => flag(!sc.yellow_sectors.is_empty()),
                        false => Value::Null,
                    },
                ),
                ("sector_count", copy(s, "sector_count")),
                ("start_light", copy(s, "start_light")),
                ("air_c", copy(s, "ambient_temperature")),
                ("track_c", copy(s, "track_temperature")),
                ("rain_pct", real(percent(s.f("rain")))),
                (
                    "wetness_avg_pct",
                    real(percent(s.f("track_wetness_average"))),
                ),
                ("wetness_min_pct", real(percent(s.f("track_wetness_min")))),
                ("wetness_max_pct", real(percent(s.f("track_wetness_max")))),
                ("grip_level", copy(s, "track_grip_level")),
                ("cloudiness_pct", real(percent(s.f("cloudiness")))),
                ("wind_speed_kmh", real(km_h(wind))),
                ("pit_window_status", copy(s, "pit_window_status")),
                ("pit_window_start_lap", copy(s, "pit_window_start_lap")),
                ("pit_window_end_lap", copy(s, "pit_window_end_lap")),
                ("pit_window_opens_in_s", real(opens)),
                ("pit_window_closes_in_s", real(closes)),
                ("pit_speed_limit_kmh", real(km_h(s.f("pit_speed_limit")))),
                (
                    "track_limit_steps_per_penalty",
                    copy(s, "track_limits_steps_per_penalty"),
                ),
                (
                    "track_limit_steps_per_point",
                    copy(s, "track_limits_steps_per_point"),
                ),
                ("max_incident_points", copy(s, "max_incident_points")),
            ],
        )
    }

    /// The lap a car's race distance counts from, given its standings and telemetry rows (`now`
    /// being the player's latest, on a lap `length` metres long): its lap count, except on lap 1
    /// while it runs from the grid to the line. A session can count that run under the same
    /// number as the circuit after it (RaceRoom does): a lap short of the cars that have crossed.
    /// `None` when it isn't known.
    fn race_lap(
        &self,
        vehicle: i64,
        st: &Row,
        t: &Row,
        now: Option<f64>,
        length: Option<f64>,
    ) -> Option<RaceLap> {
        let given = |lap: i64| RaceLap {
            lap,
            past_its_crossing: false,
        };
        // Still catching up, the cars followed can be another session's
        if self.behind || self.failed {
            return None;
        }
        let lap = t.i("lap")?;
        if lap != 1 {
            return Some(given(lap));
        }
        let at = t.f("session_time");
        // As of the row and its lap's timer: what the car did after it says nothing of where it
        // was then, nor do rows from before the timer started again
        let build = self
            .cars
            .get(&vehicle)
            .and_then(|car| car.current.as_ref())
            .filter(|build| build.lap == 1)
            .filter(|build| {
                let last = build.samples.last().and_then(|sample| sample.session_time);
                last.zip(at)
                    .is_none_or(|(last, at)| last <= at + MOVE_ALONG)
            })
            .filter(|build| {
                build
                    .start
                    .zip(t.f("lap_start_time"))
                    .is_none_or(|(start, row)| (start - row).abs() <= START_OBSERVED_SECONDS)
            });
        // Only when it's needed: it looks at every car
        let counting = || self.counting();
        // Past its own crossing of the line: its share of the lap is how far it is in the race.
        // Unless the lap count is a moment behind the distance, about to go to 2, or behind for
        // longer where cars have been seen going to lap 2 at the line
        if let Some((build, crossing)) = build
            .and_then(|build| Some((build, build.crossed()?)))
            .filter(|(_, crossing)| at.is_none_or(|at| at >= *crossing))
        {
            let stayed = at.is_some_and(|at| at - crossing > LINE_APPROACH_SECONDS);
            let counted = (stayed && !self.opening_lap.run_only)
                || counting() == Some(Counting::RunAndCircuit);
            // Until it's been round to the middle of the lap, or round past the line again (a fast
            // car's rows of the middle can be missing without a hole), or there's a hole in its
            // rows it could have been round in: from there its distance can wrap again before its
            // lap count goes to 2. Against the row its crossing wrapped on: the crossing's put
            // between it and the one before, however far apart
            let again = build.last_wrap.is_some_and(|wrap| {
                wrap > build.first_wrap.unwrap_or(crossing) + LINE_APPROACH_SECONDS
            });
            return counted.then_some(RaceLap {
                lap: 1,
                past_its_crossing: !build.mid_lap && !again && !build.hole,
            });
        }
        // A wrap past the line with the lap's start unseen, which `crossed` can't tell from the
        // old lap's rows: the lap count can be a moment behind it all the same
        if build
            .and_then(|build| build.first_wrap)
            .zip(at)
            .is_some_and(|(wrap, at)| (0.0..=LINE_APPROACH_SECONDS).contains(&(at - wrap)))
            && counting() != Some(Counting::RunAndCircuit)
        {
            return None;
        }
        let Some(length) = length else {
            return Some(given(1));
        };
        // Seen from the lap's start, from past the middle of the lap and never round to it since,
        // nor any hole in its rows to have been round in: still running to the line from the
        // grid, however far back
        let running = build.is_some_and(|build| {
            build.length.is_some()
                && !build.hole
                && !build.mid_lap
                && build.seen_from_start()
                && build.first_share().is_some_and(|share| share > 0.75)
        });
        let share = along_lap(t, now, length);
        if share.is_none_or(|share| share <= FIRST_DISTANCE) {
            // Its distance taken for the old lap's, the lap having just started: lap 1's can be
            // the run to the line
            if t.f("lap_distance")
                .is_some_and(|d| d > length * FIRST_DISTANCE)
            {
                return None;
            }
            // Else short of the last part of the lap, it isn't running to the line from the grid
            // unless it's been seen to: a pit-lane start, or a start with no run to the line, or
            // past a crossing not seen
            if !running {
                return Some(given(1));
            }
            match share {
                // Seen running to the line, and now just past it: its crossing isn't in the rows
                // the stream has (the row's newer, or there's a gap in them at the line). Its
                // share of the lap is how far it is in the race where the session counts the
                // circuit with the run; elsewhere its lap count is behind
                Some(share) if share <= 0.5 => {
                    return (counting() == Some(Counting::RunAndCircuit)).then_some(RaceLap {
                        lap: 1,
                        past_its_crossing: true,
                    });
                }
                // Short of where it ran from, and not past the line: not known
                Some(share) if share <= 0.75 => return None,
                None => return None,
                Some(_) => {}
            }
        }
        // In the last part of the lap: still running to the line if seen to, or else under half a
        // lap's pace into it
        let into_lap = at.zip(t.f("lap_start_time")).map(|(at, start)| at - start);
        let early = match build.filter(|build| build.length.is_some()) {
            Some(build) if build.mid_lap => Some(false),
            // Seen from the lap's start past the line: it's been round since
            Some(build)
                if build.seen_from_start()
                    && build.first_share().is_some_and(|share| share <= 0.5) =>
            {
                Some(false)
            }
            _ if running => Some(true),
            _ => into_lap
                .zip(lap_pace(st))
                .map(|(into_lap, pace)| into_lap < pace / 2.0),
        };
        match early? {
            // Near the end of a circuit after the line
            false => Some(given(1)),
            true => match counting()? {
                Counting::RunAndCircuit => Some(given(0)),
                Counting::RunOnly => Some(given(1)),
            },
        }
    }

    /// How the session counts its opening lap, from the opening laps over and those under way.
    fn counting(&self) -> Option<Counting> {
        let live = self
            .cars
            .values()
            .filter_map(|car| car.current.as_ref())
            .any(|build| build.lap == 1 && build.stayed_past_its_crossing());
        OpeningLap {
            run_and_circuit: self.opening_lap.run_and_circuit || live,
            ..self.opening_lap
        }
        .counting()
    }

    #[allow(clippy::too_many_arguments)]
    fn write_car(
        &self,
        ctx: &Ctx,
        sc: &Scoring,
        vehicle: i64,
        telemetry: Option<&Row>,
        now: Option<f64>,
        (ids, place, exact): (&[i64], &HashMap<i64, usize>, bool),
        current_stint: Option<i64>,
    ) -> rusqlite::Result<()> {
        let empty = Row {
            columns: Arc::default(),
            values: Vec::new(),
        };
        let t = telemetry.unwrap_or(&empty);
        let st = sc.cars.get(&vehicle).unwrap_or(&empty);
        let position = place.get(&vehicle).copied();
        let neighbour = |p: Option<usize>| integer(p.and_then(|p| at_place(ids, place, p)));
        let relative = telemetry
            .filter(|_| vehicle != ctx.vehicle)
            .and_then(|r| rel(&ctx.player, r));
        let elapsed = t
            .f("session_time")
            .zip(t.f("lap_start_time"))
            .map(|(t, s)| t - s);
        let impact = t.f("last_impact_time").filter(|t| *t != 0.0);
        let body = body_damage(t);
        let (selected, active) = pit_services(st);
        let session = sc.session.as_ref().unwrap_or(&empty);
        let to_player = match vehicle == ctx.vehicle {
            true => ToPlayer::me(session),
            false => {
                let me = sc.cars.get(&ctx.vehicle).unwrap_or(&empty);
                // Still catching up, the cars followed can be another session's
                let current = !(self.behind || self.failed);
                let trail = |vehicle: i64| {
                    self.cars
                        .get(&vehicle)
                        .filter(|_| current)
                        .map(|car| &car.trail)
                };
                // The track data's length when the simulator gives none, as for the laps
                let mut extra = Vec::new();
                if let (None | Some(0.0), Some(layout)) = (session.f("track_length"), &self.layout)
                {
                    extra.push(("track_length".to_owned(), Value::Real(layout.length)));
                }
                // When the leader took the lead: times behind one leader don't subtract from
                // another's
                extra.push((
                    "same_leader".to_owned(),
                    flag(current && self.leaders.same(me, st)),
                ));
                let session = session.with(extra);
                let length = session
                    .f("track_length")
                    .filter(|l| l.is_finite() && *l > 0.0);
                // The lap its race distance counts from, for the run to the line
                let counted = |vehicle: i64, st: &Row, t: &Row| {
                    RaceLap::counted(self.race_lap(vehicle, st, t, now, length), t)
                };
                ToPlayer::new(
                    &session,
                    (
                        me,
                        &counted(ctx.vehicle, me, &ctx.player),
                        trail(ctx.vehicle),
                    ),
                    (st, &counted(vehicle, st, t), trail(vehicle)),
                    now,
                )
            }
        };
        insert(
            ctx.conn,
            "cars_now",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("is_player", flag(vehicle == ctx.vehicle)),
                ("current_stint_id", integer(current_stint)),
                ("team", copy(st, "team")),
                ("car_number", copy(st, "car_number")),
                ("vehicle", copy(st, "vehicle")),
                ("vehicle_class", copy(st, "vehicle_class")),
                ("telemetry_id", copy(t, "id")),
                (
                    "sample_age_s",
                    real(now.zip(t.f("session_time")).map(|(now, t)| now - t)),
                ),
                (
                    "position",
                    integer(st.i("position").or(position.map(|p| p as i64))),
                ),
                (
                    "class_position",
                    integer(
                        st.i("class_position")
                            .or_else(|| sc.class_position(st).map(|p| p as i64)),
                    ),
                ),
                ("position_estimated", flag(!exact)),
                ("qualifying_position", copy(st, "qualifying_position")),
                (
                    "place_ahead_vehicle_id",
                    neighbour(position.and_then(|p| p.checked_sub(1))),
                ),
                (
                    "place_behind_vehicle_id",
                    neighbour(position.map(|p| p + 1)),
                ),
                ("lap", copy(t, "lap")),
                ("laps_completed", copy(st, "laps_completed")),
                ("sector", integer(t.i("sector").map(|sector| sector + 1))),
                ("lap_distance_m", copy(t, "lap_distance")),
                ("lap_elapsed_s", real(elapsed)),
                ("laps_behind_leader", copy(st, "laps_behind_leader")),
                ("laps_behind_next", copy(st, "laps_behind_next")),
                ("gap_place_ahead_s", copy(t, "gap_to_place_ahead")),
                ("gap_place_behind_s", copy(t, "gap_to_place_behind")),
                ("gap_car_ahead_s", copy(t, "gap_to_car_ahead")),
                ("gap_car_behind_s", copy(t, "gap_to_car_behind")),
                ("time_behind_leader_s", copy(st, "time_behind_leader")),
                ("time_behind_next_s", copy(st, "time_behind_next")),
                ("ahead_of_player_m", real(relative.map(|(ahead, _)| ahead))),
                ("right_of_player_m", real(relative.map(|(_, right)| right))),
                ("race_gap_to_player_s", real(to_player.race_gap)),
                ("race_laps_to_player", integer(to_player.race_laps)),
                ("track_gap_to_player_s", real(to_player.track_gap)),
                ("last_lap_s", copy(st, "last_lap_time")),
                ("best_lap_s", copy(st, "best_lap_time")),
                ("delta_best_s", copy(t, "delta_best")),
                ("lap_invalidated", copy(t, "lap_invalidated")),
                ("speed_kmh", real(km_h(t.f("speed")))),
                ("gear", copy(t, "gear")),
                ("fuel_l", copy(t, "fuel")),
                ("fuel_fraction", copy(st, "fuel_fraction")),
                (
                    "energy_left_pct",
                    real(energy_percent(t.f("virtual_energy"))),
                ),
                ("battery_pct", real(percent(t.f("battery_charge")))),
                ("front_compound", copy(st, "front_tire_compound_name")),
                ("rear_compound", copy(st, "rear_tire_compound_name")),
                ("water_c", copy(t, "engine_water_temperature")),
                ("oil_c", copy(t, "engine_oil_temperature")),
                ("engine_overheating", copy(t, "engine_overheating")),
                ("tc", copy(t, "traction_control")),
                ("tc_slip", copy(t, "traction_control_slip")),
                ("tc_cut", copy(t, "traction_control_cut")),
                ("abs", copy(t, "abs")),
                ("engine_map", copy(t, "engine_map")),
                (
                    "front_brake_bias_pct",
                    real(t.f("rear_brake_bias").map(|b| (1.0 - b) * 100.0)),
                ),
                ("brake_migration", copy(t, "brake_migration")),
                ("front_arb", copy(t, "front_anti_roll_bar")),
                ("rear_arb", copy(t, "rear_anti_roll_bar")),
                ("limiter_on", copy(t, "speed_limiter_on")),
                ("engine_damage", copy(t, "engine_damage")),
                ("transmission_damage", copy(t, "transmission_damage")),
                ("aero_damage", copy(t, "aerodynamics_damage")),
                ("suspension_damage", copy(t, "suspension_damage")),
                ("parts_detached", copy(t, "parts_detached")),
                ("body_damage", text_or_null(body.as_deref())),
                (
                    "last_impact_ago_s",
                    real(now.zip(impact).map(|(now, impact)| now - impact)),
                ),
                ("last_impact_magnitude", copy(t, "last_impact_magnitude")),
                ("in_pit_lane", copy(t, "in_pit_lane")),
                ("in_pits", copy(st, "in_pits")),
                ("in_garage", copy(st, "in_garage")),
                ("pit_state", copy(st, "pit_state")),
                ("pit_stops", copy(st, "pit_stops")),
                ("scheduled_pit_stops", copy(t, "scheduled_pit_stops")),
                ("pit_services_selected", text_or_null(selected.as_deref())),
                ("pit_services_active", text_or_null(active.as_deref())),
                ("pit_min_duration_left_s", copy(st, "pit_min_duration_left")),
                ("flag", copy(st, "flag")),
                ("under_yellow", copy(st, "under_yellow")),
                ("finish_status", copy(st, "finish_status")),
                ("penalties", copy(st, "penalties")),
                ("penalty_type", copy(st, "penalty_type")),
                ("penalty_reason", copy(st, "penalty_reason")),
                ("track_limit_steps", copy(t, "track_limits_steps")),
                (
                    "track_limit_points_left",
                    integer(
                        sc.track_limits(t.i("track_limits_steps"))
                            .map(|(_, _, left)| left),
                    ),
                ),
                ("incident_points", copy(t, "incident_points")),
            ],
        )
    }
}

/// A last lap this much slower than the best (a stop, a yellow, a spin) isn't the car's pace
const SLOW_LAST_LAP: f64 = 1.1;
/// Metres apart two cars are level
const LEVEL: f64 = 0.01;
/// Seconds two cars' standings rows can be apart and still have their times behind the leader
/// subtracted: those times drift, by the leader's pace against theirs
const STANDINGS_SKEW: f64 = 5.0;
/// Seconds a rival's row can be from the player's and still be moved along to it: the frame's rows
/// are within a second of the player's
const MOVE_ALONG: f64 = 1.0;

/// The lap a car's race distance counts from (see `Stream::race_lap`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct RaceLap {
    lap: i64,
    /// On lap 1, past its own crossing of the line as seen: however little of the lap it's done
    /// on a lap that began long ago, its distance hasn't gone round before its lap count
    past_its_crossing: bool,
}

impl RaceLap {
    /// The telemetry row `t` with the lap its race distance counts from (`None`: not known).
    fn counted(lap: Option<Self>, t: &Row) -> Row {
        t.with(vec![
            ("lap".to_owned(), integer(lap.map(|lap| lap.lap))),
            (
                PAST_ITS_CROSSING.to_owned(),
                flag(lap.is_some_and(|lap| lap.past_its_crossing)),
            ),
        ])
    }
}

/// The column `RaceLap::counted` says a car is past its own opening crossing in
const PAST_ITS_CROSSING: &str = "past_its_opening_crossing";

/// What's known of a car for its gap to the player: its standings row, its telemetry row and
/// where it's been lately.
type Seen<'a> = (&'a Row, &'a Row, Option<&'a Trail>);

/// How far a car is from the player, each positive when the car is ahead and negative when it's
/// behind: in the race order (seconds, from the standings or else measured, and whole laps of race
/// distance) and on track. `None` when it isn't known.
#[derive(Debug, Default, PartialEq)]
struct ToPlayer {
    race_gap: Option<f64>,
    race_laps: Option<i64>,
    track_gap: Option<f64>,
}

impl ToPlayer {
    /// The player's own row.
    fn me(session: &Row) -> Self {
        let race = is_race(session);
        Self {
            race_gap: race.then_some(0.0),
            race_laps: race.then_some(0),
            track_gap: Some(0.0),
        }
    }

    /// Another car, from its standings and telemetry rows and trail and the player's (`now` being
    /// the player's latest).
    fn new(session: &Row, me: Seen<'_>, car: Seen<'_>, now: Option<f64>) -> Self {
        let race = is_race(session);
        let length = session
            .f("track_length")
            .filter(|l| l.is_finite() && *l > 0.0);
        let along = |t: &Row| length.and_then(|length| along_lap(t, now, length));
        // Race distance, in laps
        let progress = |(st, t, _): Seen<'_>| {
            let share = along(t)?;
            // Just past the line on a lap that began over half a lap ago: the distance has gone
            // round before the lap count, or it's been stopped since; either way, not known. Nor
            // is it without the lap's start or a lap time to tell
            let into_lap = t
                .f("session_time")
                .zip(t.f("lap_start_time"))
                .map(|(at, start)| at - start);
            if share < 1.0 - FIRST_DISTANCE
                && !t.b(PAST_ITS_CROSSING)
                && into_lap
                    .zip(lap_pace(st))
                    .is_none_or(|(into_lap, pace)| into_lap > pace / 2.0)
            {
                return None;
            }
            Some(t.f("lap")? + share)
        };
        // A car in its garage isn't anywhere on track
        let on_track = !(me.0.b("in_garage") || car.0.b("in_garage"));
        // Out of the race, or finished (driving on after the flag), a car has no place in the
        // race order to measure from
        let racing = |st: &Row| st.text("finish_status").is_none_or(|s| s == "none");
        let race = race && on_track && racing(me.0) && racing(car.0);
        // Laps of race distance the car is ahead
        let race_distance = || Some(progress(car)? - progress(me)?);
        // How long ago the leading car (and where it is now, as a share of the lap) was at the
        // spot: measured, so it holds whatever either car's pace and class
        // Level (by the share of the lap `apart`): there now, whatever its rows say of before
        let level = |apart: f64| length.is_some_and(|length| apart.abs() * length < LEVEL);
        let passed = |(leading, at): (Seen<'_>, f64), spot: f64| {
            let length = length?;
            if !leading.1.f("speed").is_some_and(|v| v >= MOVING) {
                return None;
            }
            leading
                .2?
                .since_at(now?, at * length, spot * length, length)
        };
        let track_gap = || {
            if !on_track {
                return None;
            }
            let (mine, theirs) = (along(me.1)?, along(car.1)?);
            // The nearest way round
            let ahead = (theirs - mine).rem_euclid(1.0);
            let ahead = if ahead > 0.5 { ahead - 1.0 } else { ahead };
            if level(ahead) {
                return Some(0.0);
            }
            let (leading, following, sign) = match ahead >= 0.0 {
                true => ((car, theirs), (me, mine), 1.0),
                false => ((me, mine), (car, theirs), -1.0),
            };
            // Else at the follower's own pace, so one class's laps never measure another's gap
            let estimated = || Some(ahead.abs() * follower_pace(following.0.0, leading.0.0)?);
            Some(sign * passed(leading, following.1).or_else(estimated)?)
        };
        // When the standings have no time: under a lap apart in race distance, how long ago the
        // one ahead in the race was where the other is now. Never estimated: no time is better
        // than a wrong one
        let measured_race_gap = || {
            let d = race_distance()?;
            if d.abs() >= 1.0 {
                return None;
            }
            if level(d) {
                return Some(0.0);
            }
            let (mine, theirs) = (along(me.1)?, along(car.1)?);
            match d >= 0.0 {
                true => passed((car, theirs), mine),
                false => Some(-passed((me, mine), theirs)?),
            }
        };
        Self {
            // Measured first: each car's standings row is a snapshot from whenever something
            // else about it last changed, and times behind a leader drift while it's stopped,
            // or of another class
            race_gap: race
                .then(|| {
                    measured_race_gap().or_else(|| race_gap(me.0, car.0, session.b("same_leader")))
                })
                .flatten(),
            race_laps: race.then(race_distance).flatten().map(|d| d.trunc() as i64),
            track_gap: track_gap(),
        }
    }
}

fn is_race(session: &Row) -> bool {
    session.s("session_type") == Some("race")
}

/// The player's car, as the standings name it.
fn player_car(sc: &Scoring) -> Option<&str> {
    sc.player.as_ref().and_then(|player| player.text("vehicle"))
}

/// Whether a car has completed a lap of this session: by its standings row `car`, else by `laps`
/// (its own, as read). A race with one has started for it, whatever phase it gives again (after a
/// red flag, say).
fn started(car: Option<&Row>, laps: &[Lap]) -> bool {
    match car.and_then(|car| car.i("laps_completed")) {
        Some(done) => done > 0,
        None => laps.iter().any(|lap| lap.complete),
    }
}

/// A race that may not have started yet: on the grid, or before it, or paused (LMU pauses a race
/// before its start too). Callers check the car hasn't `started`: a pause after it is mid-race.
fn before_the_start(session: &Row) -> bool {
    is_race(session)
        && matches!(
            session.text("phase"),
            Some(
                "before_start"
                    | "reconnaissance"
                    | "grid_walk"
                    | "formation_lap"
                    | "countdown"
                    | "paused"
            )
        )
}

/// Seconds a car is ahead of the player in the race order, from each one's last standings row.
///
/// The simulators count a lapped car's time behind the leader differently: iRacing's is race time,
/// laps and all, while others give a time beside the laps down. Subtracting the two is right either
/// way only when both are the same number of laps down, so otherwise there's no time from them.
/// Nor is there when the rows are from moments apart (each is only written when something else
/// about its car changes), or not known to be `same_leader` (see `Leaders`).
fn race_gap(me: &Row, car: &Row, same_leader: bool) -> Option<f64> {
    let (mine, theirs) = (me.f("session_time")?, car.f("session_time")?);
    if !same_leader || (mine - theirs).abs() > STANDINGS_SKEW {
        return None;
    }
    let behind = |r: &Row| {
        let laps = r.i("laps_behind_leader")?;
        let time = r
            .f("time_behind_leader")
            .filter(|t| t.is_finite() && *t >= 0.0)?;
        // Only the leader is no time behind it: anyone else's zero is a time not given yet
        (time > 0.0 || r.i("position") == Some(1)).then_some((laps, time))
    };
    let ((my_laps, my_time), (laps, time)) = (behind(me)?, behind(car)?);
    (my_laps == laps).then_some(my_time - time)
}

/// How far along its lap a car is at `now`, as a share of the lap: its row's distance, moved along
/// by its speed to the player's time.
fn along_lap(t: &Row, now: Option<f64>, length: f64) -> Option<f64> {
    let mut d = t.f("lap_distance").filter(|d| d.is_finite())?;
    let at = t.f("session_time");
    // The first rows of a lap can still carry the old lap's distance
    let into_lap = at.zip(t.f("lap_start_time")).map(|(at, start)| at - start);
    if into_lap.is_some_and(|s| (0.0..=LINE_APPROACH_SECONDS).contains(&s))
        && d > length * FIRST_DISTANCE
    {
        d = 0.0;
    }
    let dt = now
        .zip(at)
        .map(|(now, at)| now - at)
        .filter(|dt| dt.abs() <= MOVE_ALONG)
        .unwrap_or(0.0);
    d += t
        .f("speed")
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .max(0.0)
        * dt;
    Some(d / length)
}

/// The lap time a car's gap is measured at: its last lap, unless that was much slower than its
/// best, then its best, then the simulator's estimate.
fn lap_pace(st: &Row) -> Option<f64> {
    let ok = |t: &f64| t.is_finite() && *t > 0.0;
    let last = st.f("last_lap_time").filter(ok);
    let best = st.f("best_lap_time").filter(ok);
    match (last, best) {
        (Some(last), Some(best)) if last > best * SLOW_LAST_LAP => Some(best),
        (Some(last), _) => Some(last),
        (None, best) => best,
    }
    .or_else(|| st.f("estimated_lap_time").filter(ok))
}

/// The follower's pace, or the other car's when the follower has none and they're the same class.
fn follower_pace(follower: &Row, other: &Row) -> Option<f64> {
    lap_pace(follower).or_else(|| {
        let class = follower.text("vehicle_class")?;
        (other.text("vehicle_class") == Some(class))
            .then(|| lap_pace(other))
            .flatten()
    })
}

const TRACK_DATA: &str = "track data";

const PIT_SERVICES: [(&str, &str); 9] = [
    ("penalty", "penalty"),
    ("driver_change", "driver change"),
    ("refuel", "refuel"),
    ("front_tires", "front tires"),
    ("rear_tires", "rear tires"),
    ("body_repair", "body repair"),
    ("front_wing", "front wing"),
    ("rear_wing", "rear wing"),
    ("suspension", "suspension"),
];

/// The pit services selected and those underway, as lists: "none" when the simulator says so, and
/// nothing when it doesn't say.
fn pit_services(st: &Row) -> (Option<String>, Option<String>) {
    let list = |suffix: &str| {
        let column = |service: &str| format!("pit_service_{service}_{suffix}");
        let services = PIT_SERVICES
            .iter()
            .filter(|(service, _)| st.b(&column(service)))
            .map(|(_, name)| *name)
            .collect::<Vec<_>>();
        match services.is_empty() {
            false => Some(services.join(", ")),
            true => PIT_SERVICES
                .iter()
                .any(|(service, _)| st.i(&column(service)).is_some())
                .then(|| "none".to_owned()),
        }
    };
    (list("selected"), list("active"))
}

/// One stint's laps, and the green ones its averages come from.
struct Stint<'a> {
    /// The laps wholly in it
    own: Vec<&'a Lap>,
    baseline: Vec<&'a Lap>,
    /// Whose laps the baseline is
    baseline_source: Option<&'static str>,
    /// The earlier session the baseline is from, when it's borrowed: "practice 1"
    baseline_session: Option<String>,
    avg_time: Option<f64>,
}

impl<'a> Stint<'a> {
    /// Stint `index` of `stints`. With too few green laps of its own, it borrows its driver's from
    /// before, or else anyone's in the car before it; a lap across a change of stint is no one's.
    /// With still too few, the earlier session's in `fallback`. `places`: where each lap belongs.
    fn new(
        laps: &'a [Lap],
        places: &[Place],
        stints: &[Segment],
        index: usize,
        fallback: Option<&'a Fallback>,
    ) -> Self {
        let placed = laps
            .iter()
            .zip(places)
            .filter_map(|(lap, place)| match place {
                Place::Stint(i) if *i <= index => Some((lap, *i)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let driver = stints[index].driver;
        let same_driver = |i: usize| driver.is_some() && stints[i].driver == driver;
        let last_green = |of: &dyn Fn(usize) -> bool| {
            let green = placed
                .iter()
                .copied()
                .filter(|(lap, i)| lap.green && of(*i))
                .collect::<Vec<_>>();
            green[green.len().saturating_sub(5)..].to_vec()
        };
        let mut baseline = last_green(&|i| i == index);
        if baseline.len() < 2 && driver.is_some() {
            baseline = last_green(&same_driver);
        }
        if baseline.len() < 2 {
            baseline = last_green(&|_| true);
        }
        let own = placed
            .iter()
            .filter(|(_, i)| *i == index)
            .map(|(lap, _)| *lap)
            .collect();
        // An earlier session's one lap only when this one has none
        if baseline.len() < 2
            && let Some(fallback) = fallback.filter(|f| f.laps.len() > baseline.len())
        {
            return Self {
                own,
                ..Self::earlier(fallback)
            };
        }
        let baseline_source = (!baseline.is_empty()).then(|| {
            if baseline.iter().all(|(_, i)| *i == index) {
                "this stint"
            } else if baseline.iter().all(|(_, i)| same_driver(*i)) {
                "this driver"
            } else {
                "any driver"
            }
        });
        let baseline = baseline.into_iter().map(|(lap, _)| lap).collect::<Vec<_>>();
        Self {
            own,
            avg_time: average_time(&baseline),
            baseline,
            baseline_source,
            baseline_session: None,
        }
    }

    /// A stint of no laps of its own, its baseline the earlier session's.
    fn earlier(fallback: &'a Fallback) -> Self {
        let baseline = fallback.laps.iter().collect::<Vec<_>>();
        Self {
            own: Vec::new(),
            avg_time: average_time(&baseline),
            baseline,
            baseline_source: Some("earlier session"),
            // Without its ", n green laps"
            baseline_session: fallback
                .label
                .rsplit_once(", ")
                .map(|(session, _)| session.to_owned()),
        }
    }

    fn average_use(&self, used: impl Fn(&Lap) -> Option<f64>) -> Option<f64> {
        let values = self
            .baseline
            .iter()
            .filter_map(|lap| used(lap))
            .filter(|v| *v > 0.0)
            .collect::<Vec<_>>();
        (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
    }

    fn energy_is_fraction(&self) -> bool {
        self.baseline
            .iter()
            .any(|lap| lap.energy_start.is_some_and(|energy| energy <= 1.0))
    }
}

/// The laps' average time, of those with one.
fn average_time(laps: &[&Lap]) -> Option<f64> {
    let times = laps.iter().filter_map(|lap| lap.time).collect::<Vec<_>>();
    (!times.is_empty()).then(|| times.iter().sum::<f64>() / times.len() as f64)
}

/// How far into its lap the car is at `now`, as a share of the lap (`length` metres long): by its
/// distance, or else by its stint's average lap. `build` is the lap as the stream follows it.
fn lap_fraction(
    avg_time: Option<f64>,
    telemetry: &Row,
    now: Option<f64>,
    length: Option<f64>,
    build: Option<&LapBuild>,
) -> f64 {
    let at = telemetry.f("session_time");
    let lap = telemetry.i("lap");
    // Lap 1's distance can be the run to the line from the grid, with the lap still to come
    let share = length
        .filter(|length| *length > 0.0 && length.is_finite() && lap.is_some_and(|lap| lap > 1))
        .and_then(|length| along_lap(telemetry, now, length));
    if let Some(share) = share {
        // The distance can go round before the lap count: till then, it's at this lap's end
        let round_early = build
            .filter(|build| Some(build.lap) == lap && build.mid_lap)
            .and_then(|build| build.last_wrap)
            .zip(at)
            .is_some_and(|(wrap, at)| (0.0..=LINE_APPROACH_SECONDS).contains(&(at - wrap)));
        return match round_early {
            true => 1.0,
            false => share.clamp(0.0, 1.0),
        };
    }
    let elapsed = at.zip(telemetry.f("lap_start_time")).map(|(t, s)| t - s);
    match (avg_time, elapsed) {
        (Some(avg), Some(elapsed)) if avg != 0.0 => (elapsed / avg).clamp(0.0, 0.99),
        _ => 0.0,
    }
}

/// Steps after `first`, `step` apart, until reaching `target`: the smallest `k >= 0` with
/// `first + k * step >= target`. Closed form, so a huge `target` can't spin forever.
fn steps_to(first: f64, step: f64, target: f64) -> f64 {
    if first >= target {
        0.0
    } else {
        ((target - first) / step).ceil()
    }
}

/// Laps a car still has to drive (including the rest of this one), and where that came from.
/// `started`: whether the car has started this session (see `started`).
fn race_need(
    sc: &Scoring,
    frame: &BTreeMap<i64, Row>,
    vehicle: i64,
    now: Option<f64>,
    frac: f64,
    avg_time: Option<f64>,
    started: bool,
) -> (Option<f64>, String) {
    let s = sc.session.as_ref();
    let Some(s) = s else {
        return (None, "unknown (no session data)".into());
    };
    let note = s
        .text("session_type")
        .filter(|kind| *kind != "race")
        .map(|kind| format!("this is {kind}, not a race"));
    let said = |source: String| match &note {
        Some(note) => format!("{source}; {note}"),
        None => source,
    };

    let me = sc.cars.get(&vehicle);
    // Driving on after the flag
    if me.is_some_and(|me| me.text("finish_status") == Some("finished")) {
        return (Some(0.0), said("finished".into()));
    }

    let mut needs = Vec::<(f64, String)>::new();
    if let (Some(max_laps), Some(me)) = (s.i("max_laps").filter(|n| *n != 0), me)
        // iRacing's -1 before the line is first crossed: the race's laps are still all to do
        && let Some(counted) = me.i("laps_completed").map(|laps| laps.max(0))
    {
        // At the line, telemetry and the standings can be on different laps. It's on the later:
        // just into it, if it's not the one `frac` is of
        let driven = frame
            .get(&vehicle)
            .and_then(|t| t.i("lap"))
            .map_or(counted, |lap| lap - 1);
        let done = match driven < counted {
            true => counted as f64,
            false => driven as f64 + frac,
        };
        // A lapped car finishes when it crosses the line after the leader has done max_laps
        let n = (max_laps - me.i("laps_behind_leader").unwrap_or(0)) as f64 - done;
        needs.push((n.max(0.0), format!("{max_laps} lap race")));
    }

    let time_left = sc
        .time_left(now)
        .filter(|t| t.is_finite() && *t <= MAX_RACE_TIME_LEFT);
    let lap_ok = |t: &f64| t.is_finite() && *t > 0.0;
    if let (Some(time_left), Some(avg), Some(now)) = (time_left, avg_time.filter(lap_ok), now) {
        // The flag falls when the leader crosses the line after the clock runs out, or a lap later
        // in a race with an extra lap; you then finish your lap
        let extra_lap = s.b("extra_lap");
        let clock_end = session_end(s).unwrap_or(now + time_left);
        let lap_start = |car: Option<i64>| {
            let start = frame.get(&car?)?.f("lap_start_time")?;
            start.is_finite().then_some(start)
        };
        // Over the line by the lap's time on an ordinary lap, as cars don't go round at an even speed;
        // by the distance left on one that isn't (a stop, a safety car)
        let next_line = match lap_start(Some(vehicle)) {
            Some(start) if ((now - start) / avg - frac).abs() < 0.1 => (start + avg).max(now),
            _ => now + (1.0 - frac) * avg,
        };
        let mut t_flag = now + time_left;
        match sc.order().first().copied() {
            Some(leader) if leader.i("vehicle_id") != Some(vehicle) => {
                // Their last lap, unless it's much slower than their best, as far off it as this
                // car's own laps are off its best (rain): then that
                let best_of = |car: &Row| car.f("best_lap_time").filter(lap_ok);
                let off = me.and_then(best_of).map_or(1.0, |best| (avg / best).max(1.0));
                let best = best_of(leader).map(|best| best * off);
                let leader_lap = leader
                    .f("last_lap_time")
                    .filter(lap_ok)
                    .filter(|last| best.is_none_or(|best| *last <= best * SLOW_LAST_LAP))
                    .or(best)
                    .or_else(|| leader.f("estimated_lap_time").filter(lap_ok))
                    .unwrap_or(avg);
                let finished = leader.text("finish_status") == Some("finished");
                let extra = match extra_lap && !finished {
                    true => leader_lap,
                    false => 0.0,
                };
                t_flag += extra;
                let id = leader.i("vehicle_id");
                if let Some(start) = lap_start(id) {
                    t_flag = match finished || led_past_clock(frame, id, clock_end) {
                        // Led onto this lap with the clock run out: that was the flag, or this is
                        // the extra lap
                        true => start + extra,
                        false => {
                            // Overdue, they still can't cross the line before now
                            let first = (start + leader_lap).max(now);
                            let steps = steps_to(first, leader_lap, now + time_left);
                            first + steps * leader_lap + extra
                        }
                    };
                }
            }
            _ => {
                t_flag = next_line + steps_to(next_line, avg, now + time_left) * avg;
                // Unless this is the extra lap already
                if extra_lap && !led_past_clock(frame, Some(vehicle), clock_end) {
                    t_flag += avg;
                }
            }
        }

        let n = 1.0 - frac + steps_to(next_line, avg, t_flag - 0.5);
        needs.push((
            n,
            format!(
                "{} on the clock, plus the lap to the flag{}",
                clock(time_left),
                match extra_lap {
                    true => " (at the end of an extra lap)",
                    false => "",
                }
            ),
        ));
    }

    // A race on the grid that doesn't give its clock or laps yet: its length from the event. The
    // formation lap still to drive isn't counted, nor is a start phase given again once the car
    // has started (after a red flag, say)
    if needs.is_empty()
        && before_the_start(s)
        && !started
        && let Some(event) = sc.current_event()
        && let Some(n) = expected_laps(
            event.text("finish").unwrap_or("unknown"),
            event.f("length_time"),
            event.i("length_laps"),
            avg_time,
            s.b("extra_lap"),
        )
    {
        needs.push((n, "race length from the event schedule".into()));
    }

    let Some((need, source)) = needs
        .into_iter()
        .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal))
    else {
        return (None, note.unwrap_or_else(|| "unknown".into()));
    };
    (Some(need), said(source))
}

/// Laps a session of this length and finish rule lasts at this pace (seconds a lap), from its start.
/// On time, the flag falls as the line is crossed after the clock runs out, or a lap later with an
/// extra lap. None if the finish is unknown, or an input it needs is missing.
pub(super) fn expected_laps(
    finish: &str,
    length_time: Option<f64>,
    length_laps: Option<i64>,
    pace: Option<f64>,
    extra_lap: bool,
) -> Option<f64> {
    let on_time = || {
        let pace = pace.filter(|p| p.is_finite() && *p > 0.0)?;
        Some((length_time? / pace).ceil()).filter(|laps| laps.is_finite())
    };
    let laps = length_laps.map(|laps| laps as f64);
    match finish {
        "time" => Some(on_time()? + if extra_lap { 1.0 } else { 0.0 }),
        "laps" => laps,
        "time_then_laps" => Some(on_time()? + laps?),
        "first_of_time_and_laps" => Some(laps?.min(on_time()?)),
        _ => None,
    }
}

/// Laps a level lasts, and on which lap (lap + fraction of it) it runs out.
fn range(
    level: Option<f64>,
    per_lap: Option<f64>,
    lap: Option<i64>,
    frac: f64,
) -> (Option<f64>, Option<f64>) {
    match (level, per_lap.filter(|v| *v != 0.0)) {
        (Some(level), Some(per_lap)) => {
            let left = level / per_lap;
            (Some(left), Some(lap.unwrap_or(1) as f64 + frac + left))
        }
        _ => (None, None),
    }
}

/// What a stint is and has done, from its laps.
fn stint_row(vehicle: i64, segment: &Segment, stint: &Stint) -> Columns {
    let times = stint
        .baseline
        .iter()
        .filter_map(|l| l.time)
        .collect::<Vec<_>>();
    let trend = match (times.first(), times.last()) {
        (Some(first), Some(last)) if times.len() > 1 => {
            Some((last - first) / (times.len() - 1) as f64)
        }
        _ => None,
    };
    let energy_use = stint.average_use(|lap| lap.energy_used);
    let start = &segment.start;
    vec![
        ("stint_id", Value::Integer(segment.id)),
        ("vehicle_id", Value::Integer(vehicle)),
        ("stint_number", Value::Integer(segment.number)),
        ("driver_id", integer(segment.driver)),
        ("start_reason", Value::Text(start.reason.into())),
        ("start_from_s", real(start.from)),
        ("start_to_s", real(start.to)),
        ("start_standing_id", integer(start.standing_id)),
        ("start_lap", integer(stint.own.first().map(|lap| lap.lap))),
        ("end_lap", integer(stint.own.last().map(|lap| lap.lap))),
        (
            "laps_complete",
            Value::Integer(stint.own.iter().filter(|lap| lap.complete).count() as i64),
        ),
        ("baseline_laps", Value::Integer(stint.baseline.len() as i64)),
        ("baseline_source", text_or_null(stint.baseline_source)),
        (
            "baseline_session",
            text_or_null(stint.baseline_session.as_deref()),
        ),
        ("avg_lap_s", real(stint.avg_time)),
        ("pace_trend_s_per_lap", real(trend)),
        (
            "fuel_per_lap_l",
            real(stint.average_use(|lap| lap.fuel_used)),
        ),
        (
            "energy_per_lap_pct",
            real(
                energy_use
                    .filter(|_| stint.energy_is_fraction())
                    .map(|e| e * 100.0),
            ),
        ),
    ]
}

/// Stops to reach the flag: none with laps to spare (`margin`), else one for each full stint
/// (`full_stint_laps`, laps) the laps short take.
fn stops_for(margin: Option<f64>, full_stint_laps: Option<f64>) -> Option<i64> {
    margin.and_then(|m| {
        if !m.is_finite() {
            None
        } else if m >= 0.0 {
            Some(0)
        } else {
            full_stint_laps
                .filter(|f| *f > 0.0 && f.is_finite())
                .map(|f| (-m / f - 1e-6).ceil())
                .filter(|s| s.is_finite())
                .map(|s| s as i64)
        }
    })
}

/// What the car's current stint is on course for, as of `now`: kept with the stint once it's over.
/// `started`: as `race_need` takes it.
#[allow(clippy::too_many_arguments)]
fn projection(
    sc: &Scoring,
    frame: &BTreeMap<i64, Row>,
    vehicle: i64,
    p: &Row,
    stint: &Stint,
    frac: f64,
    now: Option<f64>,
    started: bool,
) -> Columns {
    let lap_now = p.i("lap");
    let fuel = p.f("fuel");
    let energy = p.f("virtual_energy");
    let fuel_use = stint.average_use(|lap| lap.fuel_used);
    let energy_use = stint.average_use(|lap| lap.energy_used);
    let (fuel_laps, fuel_out) = range(fuel, fuel_use, lap_now, frac);
    // Without any use seen, a level of zero only means the simulator has no such thing
    let (energy_laps, energy_out) = range(energy, energy_use, lap_now, frac);
    let limit = match (energy_laps, fuel_laps) {
        (Some(energy), Some(fuel)) if energy <= fuel => Some(("energy", energy)),
        (Some(energy), None) => Some(("energy", energy)),
        (_, Some(fuel)) => Some(("fuel", fuel)),
        (None, None) => None,
    };
    let limited_by = limit.map(|(which, _)| which);
    let (need, source) = race_need(sc, frame, vehicle, now, frac, stint.avg_time, started);
    // Exactly enough isn't short by a rounding error
    let margin = limit
        .zip(need)
        .map(|((_, left), need)| left - need)
        .map(|margin| if margin.abs() < 1e-6 { 0.0 } else { margin });
    let save = margin
        .zip(need)
        .filter(|(margin, _)| *margin < 0.0)
        .map(|(margin, need)| -margin / need.max(0.1) * 100.0);
    let tank_cap = p.f("fuel_capacity").filter(|c| c.is_finite() && *c > 0.0);
    let energy_pct_use = energy_use
        .filter(|_| energy.is_some() && stint.energy_is_fraction())
        .map(|e| e * 100.0);
    let energy_left = energy_percent(energy);
    // Outside races, a need is only for running the session's clock out
    let race_need = need.filter(|_| sc.session.as_ref().is_some_and(is_race));
    let fuel_to_finish = race_need
        .zip(fuel_use)
        .map(|(n, u)| n * u)
        .filter(|v| v.is_finite());
    let fuel_deficit = fuel_to_finish
        .zip(fuel.filter(|v| v.is_finite()))
        .map(|(req, have)| (req - have).max(0.0));
    let energy_to_finish = race_need
        .zip(energy_pct_use)
        .map(|(n, u)| n * u)
        .filter(|v| v.is_finite());
    let energy_deficit = energy_to_finish
        .zip(energy_left.filter(|v| v.is_finite()))
        .map(|(req, have)| (req - have).max(0.0));
    let full_stint_laps = full_stint_laps(limited_by, tank_cap, fuel_use, energy_pct_use);
    let stops_needed = stops_for(margin.filter(|_| race_need.is_some()), full_stint_laps);
    vec![
        ("calculated_at_s", real(now)),
        (
            "lap_fraction",
            real(p.f("lap_start_time").map(|_| frac)),
        ),
        ("fuel_l", real(fuel)),
        ("fuel_laps_left", real(fuel_laps)),
        ("fuel_runs_out_lap", real(fuel_out)),
        ("tank_capacity_l", copy(p, "fuel_capacity")),
        ("energy_left_pct", real(energy_left)),
        ("energy_laps_left", real(energy_laps)),
        ("energy_runs_out_lap", real(energy_out)),
        ("game_fuel_per_lap_l", copy(p, "fuel_per_lap")),
        (
            "game_energy_per_lap_pct",
            real(percent(p.f("virtual_energy_per_lap"))),
        ),
        ("limited_by", text_or_null(limited_by)),
        ("laps_left", real(limit.map(|(_, left)| left))),
        (
            "last_full_lap",
            // Lap N runs from N - 1 to N laps done, so reaching position N completes lap N - 1.
            integer(
                limit.map(|(_, left)| {
                    (lap_now.unwrap_or(1) as f64 + frac + left).floor() as i64 - 1
                }),
            ),
        ),
        ("laps_needed", real(need)),
        ("laps_needed_source", Value::Text(source)),
        ("margin_laps", real(margin)),
        ("save_pct_needed", real(save)),
        ("stops_needed", integer(stops_needed)),
        ("fuel_to_finish_l", real(fuel_to_finish)),
        ("fuel_deficit_l", real(fuel_deficit)),
        ("energy_to_finish_pct", real(energy_to_finish)),
        ("energy_deficit_pct", real(energy_deficit)),
    ]
}

/// Laps a full refill covers at the current use rates; `None` if the limiting resource's capacity
/// isn't known.
fn full_stint_laps(
    limited_by: Option<&str>,
    tank_cap: Option<f64>,
    fuel_use: Option<f64>,
    energy_pct_use: Option<f64>,
) -> Option<f64> {
    let fuel_full = tank_cap
        .filter(|c| c.is_finite() && *c > 0.0)
        .zip(fuel_use.filter(|u| u.is_finite() && *u > 0.0))
        .map(|(cap, u)| cap / u)
        .filter(|f| f.is_finite() && *f > 0.0);
    let energy_full = energy_pct_use
        .filter(|u| u.is_finite() && *u > 0.0)
        .map(|u| 100.0 / u)
        .filter(|f| f.is_finite() && *f > 0.0);
    match (limited_by, fuel_full, energy_full) {
        (Some("fuel"), None, _) | (Some("energy"), _, None) => None,
        (_, Some(f), Some(e)) => Some(f.min(e)),
        (_, Some(f), None) => Some(f),
        (_, None, Some(e)) => Some(e),
        (_, None, None) => None,
    }
}

/// What the player's current stint is on course for, as `quick` shows it: use per lap and how long
/// it lasts, the tank, and in a race what reaching the flag takes. `None` before any use is known.
fn strategy_line(conn: &Connection, race: bool) -> rusqlite::Result<Option<(i64, String)>> {
    let Some(s) = row(
        conn,
        "SELECT s.*, c.lap FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id \
         WHERE c.is_player = 1",
        [],
    )?
    else {
        return Ok(None);
    };
    let Some(vehicle) = s.i("vehicle_id") else {
        return Ok(None);
    };
    let mut parts = Vec::new();
    for (name, unit, per_lap, left, out) in [
        (
            "fuel",
            " L",
            "fuel_per_lap_l",
            "fuel_laps_left",
            "fuel_runs_out_lap",
        ),
        (
            "VE",
            "%",
            "energy_per_lap_pct",
            "energy_laps_left",
            "energy_runs_out_lap",
        ),
    ] {
        if let (Some(per_lap), Some(left), Some(out)) = (s.f(per_lap), s.f(left), s.f(out)) {
            parts.push(format!(
                "{name} {per_lap:.2}{unit}/lap, {left:.1} laps left, out during lap {}",
                out.floor()
            ));
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    if s.s("baseline_source") == Some("any driver") && s.i("driver_id").is_some() {
        parts.push("use partly another driver's".into());
    }
    if s.s("baseline_source") == Some("earlier session") {
        let session = s.s("baseline_session").unwrap_or("an earlier session");
        parts.push(format!("use from {session}"));
    }
    if let Some(tank) = s.f("tank_capacity_l").filter(|tank| *tank > 0.0) {
        parts.push(format!("tank {tank:.1} L"));
    }
    // How long the stint after a stop runs on what's fitted then: wet laps are slower but use less
    // a minute, so that stint lasts longer
    let full_laps = full_stint_laps(
        s.s("limited_by"),
        s.f("tank_capacity_l"),
        s.f("fuel_per_lap_l"),
        s.f("energy_per_lap_pct"),
    );
    if let Some(minutes) = full_laps
        .zip(s.f("avg_lap_s").filter(|lap| lap.is_finite() && *lap > 0.0))
        .map(|(laps, lap)| laps * lap / 60.0)
        .filter(|m| m.is_finite() && *m > 0.0)
    {
        parts.push(format!(
            "a full refill lasts {minutes:.0} min at today's use (longer with slower laps)"
        ));
    }
    if let (Some(lap), Some(done)) = (s.i("lap"), s.f("lap_fraction")) {
        parts.push(format!("lap {lap} {:.0}% done", done * 100.0));
    }
    if let (true, Some(need), Some(margin)) = (race, s.f("laps_needed"), s.f("margin_laps")) {
        let mut finish = format!("to the flag {need:.1} laps");
        if let Some(fuel) = s.f("fuel_to_finish_l") {
            finish.push_str(&format!(", {fuel:.1} L"));
        }
        if let Some(energy) = s.f("energy_to_finish_pct") {
            finish.push_str(&format!(", {energy:.1}% VE"));
        }
        if margin < 0.0 {
            let limit = s.s("limited_by").unwrap_or("-");
            finish.push_str(&format!(": {:.1} laps short on {limit}", -margin));
            if let Some(fuel) = s.f("fuel_deficit_l").filter(|fuel| *fuel > 0.0) {
                finish.push_str(&format!(", {fuel:.1} L to add in total"));
            }
            if let Some(energy) = s.f("energy_deficit_pct").filter(|energy| *energy > 0.0) {
                finish.push_str(&format!(", {energy:.1}% VE to add in total"));
            }
            if let Some(stops) = s.i("stops_needed") {
                let plural = if stops == 1 { "" } else { "s" };
                finish.push_str(&format!(
                    ", {stops} stop{plural} needed at today's pace and use"
                ));
            }
            // With one stop left, the level to leave the box with when stopping at the end of
            // this lap (`leave_to_finish`)
            if let (Some(1), Some(done)) = (s.i("stops_needed"), s.f("lap_fraction")) {
                let mut exit = Vec::new();
                if let (Some(need), Some(per_lap)) = (s.f("fuel_to_finish_l"), s.f("fuel_per_lap_l"))
                {
                    let tank = s.f("tank_capacity_l").filter(|tank| *tank > 0.0);
                    let leave = leave_to_finish(need, per_lap, done, tank.unwrap_or(f64::INFINITY));
                    exit.push(format!("{leave:.1} L"));
                }
                if let (Some(need), Some(per_lap)) =
                    (s.f("energy_to_finish_pct"), s.f("energy_per_lap_pct"))
                {
                    let leave = leave_to_finish(need, per_lap, done, 100.0);
                    exit.push(format!("{leave:.1}% VE"));
                }
                if !exit.is_empty() {
                    finish.push_str(&format!(
                        ", boxing at the end of this lap leave with {}",
                        exit.join(", ")
                    ));
                }
            }
            // More than this isn't driven
            if let Some(save) = s.f("save_pct_needed").filter(|save| *save < 10.0) {
                finish.push_str(&format!(", or {save:.1}% less use a lap"));
            }
        } else {
            finish.push_str(&format!(": enough, {margin:.1} laps spare"));
        }
        parts.push(finish);
    }
    Ok(Some((vehicle, parts.join(" | "))))
}

/// How far back `CONDITIONS` compares the wetness with, in seconds
const TREND_S: f64 = 300.0;
/// Points of wetness change that count as the track changing, rising or falling
const WETNESS_CHANGE_PCT: f64 = 5.0;
/// How recently rain or wetness must have been above zero for the class on more than one compound
/// to show `CONDITIONS`, in seconds: a dry race can run several dry compounds
const RECENT_WET_S: f64 = 600.0;
/// Laps finished this recently were driven in today's conditions, in seconds
const PACE_WINDOW_S: f64 = 300.0;
/// How close, in points, an earlier session's lap wetness must be to today's to compare with it
const SIMILAR_WETNESS_PCT: f64 = 10.0;

/// The evidence for dry or wet tyres, as `quick` shows it while conditions change (live rain, the
/// wetness moving, or the player's class on more than one compound with the track wet lately):
/// the wetness trend, the class's cars on each compound now, its recent clean laps by compound
/// with ours and their wetness, and our earlier laps on another compound at similar wetness. Only
/// the session's rows from `session_from` on count.
/// `None` while nothing changes.
fn conditions_line(
    conn: &Connection,
    session_from: i64,
) -> rusqlite::Result<Option<(i64, String)>> {
    let (Some(now), Some(player)) = (
        scalar::<f64>(conn, "SELECT session_time_s FROM race_state", [])?,
        row(
            conn,
            "SELECT vehicle_id, vehicle, vehicle_class, front_compound, rear_compound \
             FROM cars_now WHERE is_player = 1",
            [],
        )?,
    ) else {
        return Ok(None);
    };
    let Some(vehicle) = player.i("vehicle_id") else {
        return Ok(None);
    };
    // Newest first, back to the row in force `RECENT_WET_S` ago: (time, wetness %, rain %). A row
    // is written only as something changes
    let mut weather: Vec<(f64, Option<f64>, Option<f64>)> = Vec::new();
    {
        let mut stmt = conn.prepare_cached(
            "SELECT session_time, track_wetness_average, rain FROM recording.session \
             WHERE id >= ? AND session_time IS NOT NULL ORDER BY id DESC",
        )?;
        let mut session = stmt.query([session_from])?;
        while let Some(r) = session.next()? {
            let t = r.get::<_, f64>(0)?;
            // The clock further on, reading back: an earlier session's, in a recording without
            // epochs
            if weather.last().is_some_and(|(later, ..)| t > later + 1.0) {
                break;
            }
            weather.push((t, percent(r.get(1)?), percent(r.get(2)?)));
            if t <= now - RECENT_WET_S {
                break;
            }
        }
    }
    let wetness_at = |at: f64| weather.iter().find(|(t, ..)| *t <= at).and_then(|w| w.1);
    let wetness_now = weather.first().and_then(|w| w.1);
    let wetness_then = wetness_at(now - TREND_S);
    let change = wetness_now.zip(wetness_then).map(|(now, then)| now - then);
    let raining = weather
        .first()
        .and_then(|w| w.2)
        .is_some_and(|rain| rain > 0.0);
    let wet_lately = weather
        .iter()
        .any(|(_, wet, rain)| wet.is_some_and(|w| w > 0.0) || rain.is_some_and(|r| r > 0.0));
    let compound_sql = |prefix: &str| {
        format!(
            "CASE WHEN NULLIF({prefix}front_compound, '') IS NOT NULL \
             AND NULLIF({prefix}rear_compound, '') IS NOT NULL \
             AND {prefix}front_compound <> {prefix}rear_compound \
             THEN {prefix}front_compound || '/' || {prefix}rear_compound \
             ELSE COALESCE(NULLIF({prefix}front_compound, ''), NULLIF({prefix}rear_compound, '')) \
             END"
        )
    };
    let compound_expr = compound_sql("");
    let class = copy(&player, "vehicle_class");
    // The class's active cars on each compound now, most first; garaged, retired and unnamed left out
    let class_now = rows(
        conn,
        &format!(
            "SELECT {compound_expr} AS compound, COUNT(*) AS cars FROM cars_now \
             WHERE vehicle_class IS ? \
             AND COALESCE(in_garage, 0) = 0 \
             AND COALESCE(NULLIF(finish_status, ''), 'none') = 'none' \
             AND ({compound_expr}) IS NOT NULL \
             GROUP BY 1 ORDER BY 2 DESC, 1"
        ),
        [&class],
    )?;
    if !(raining
        || change.is_some_and(|change| change.abs() >= WETNESS_CHANGE_PCT)
        || class_now.len() > 1 && wet_lately)
    {
        return Ok(None);
    }
    let count = |n: Option<i64>, thing: &str| {
        let n = n.unwrap_or(0);
        format!("{n} {thing}{}", if n == 1 { "" } else { "s" })
    };
    // The laps' own wetness: a group's laps can be of drier or wetter minutes than another's
    let wet = |r: &Row| {
        r.f("wetness")
            .map(|wetness| format!(", {wetness:.0}% wet"))
            .unwrap_or_default()
    };

    let mut parts = Vec::new();
    if let Some(wetness) = wetness_now {
        parts.push(match (wetness_then, change) {
            (Some(then), Some(change)) => format!(
                "wetness {wetness:.0}%, from {then:.0}% {:.0} min ago, {}",
                TREND_S / 60.0,
                match change {
                    c if c >= WETNESS_CHANGE_PCT => "rising",
                    c if c <= -WETNESS_CHANGE_PCT => "falling",
                    _ => "steady",
                }
            ),
            _ => format!("wetness {wetness:.0}%"),
        });
    }

    if !class_now.is_empty() {
        let cars = class_now
            .iter()
            .map(|r| {
                let compound = r.text("compound").unwrap_or_default();
                format!("{compound} {}", r.i("cars").unwrap_or(0))
            })
            .collect::<Vec<_>>();
        parts.push(format!("class now: {}", cars.join(", ")));
    }

    // The class's clean laps finished within the window, by the compound they were driven on
    let since = now - PACE_WINDOW_S;
    let l_compound_expr = compound_sql("l.");
    let groups = rows(
        conn,
        &format!(
            "SELECT {l_compound_expr} AS compound, AVG(l.time_s) AS time_s, \
             COUNT(DISTINCT l.vehicle_id) AS cars, COUNT(*) AS laps, \
             AVG(l.wetness_avg_pct) AS wetness \
             FROM lap_stats l JOIN cars_now c USING (vehicle_id) \
             WHERE c.vehicle_class IS ?1 AND l.green = 1 AND l.complete = 1 AND l.time_s > 0 \
             AND l.start_s + l.time_s >= ?2 AND ({l_compound_expr}) IS NOT NULL \
             GROUP BY 1 ORDER BY 2, 1"
        ),
        params![class, since],
    )?;
    let mut pace = groups
        .iter()
        .map(|r| {
            format!(
                "{} {:.1} s ({}, {}{})",
                r.text("compound").unwrap_or_default(),
                r.f("time_s").unwrap_or_default(),
                count(r.i("cars"), "car"),
                count(r.i("laps"), "lap"),
                wet(r)
            )
        })
        .collect::<Vec<_>>();
    // Ours on what we're on now
    let compound = compound_label(
        player.text("front_compound"),
        player.text("rear_compound"),
    );
    if let Some(compound) = compound.as_deref()
        && let Some(ours) = row(
            conn,
            &format!(
                "SELECT AVG(time_s) AS time_s, COUNT(*) AS laps, AVG(wetness_avg_pct) AS wetness \
                 FROM lap_stats WHERE vehicle_id = ?1 AND ({compound_expr}) = ?2 \
                 AND green = 1 AND complete = 1 AND time_s > 0 AND start_s + time_s >= ?3"
            ),
            params![vehicle, compound, since],
        )?
        && let Some(time) = ours.f("time_s")
    {
        pace.push(format!(
            "us {compound} {time:.1} s ({}{})",
            count(ours.i("laps"), "lap"),
            wet(&ours)
        ));
    }
    if !groups.is_empty() {
        parts.push(format!(
            "clean laps last {:.0} min: {}",
            PACE_WINDOW_S / 60.0,
            pace.join(", ")
        ));
    }

    // Before a restart in this session too, so not "earlier sessions"
    if let Some(wetness) = wetness_now {
        let earlier = rows(
            conn,
            "SELECT NULLIF(compound, '') AS compound, AVG(time_s) AS time_s, \
             COUNT(*) AS laps, AVG(wetness_avg_pct) AS wetness FROM earlier_laps \
             WHERE car = ?1 AND NULLIF(compound, '') IS NOT NULL AND compound IS NOT ?2 \
             AND green = 1 AND complete = 1 AND time_s > 0 \
             AND ABS(wetness_avg_pct - ?3) <= ?4 \
             GROUP BY 1 HAVING COUNT(*) >= 2 ORDER BY 2, 1",
            params![
                player.text("vehicle"),
                compound.as_deref(),
                wetness,
                SIMILAR_WETNESS_PCT
            ],
        )?;
        if !earlier.is_empty() {
            let laps = earlier
                .iter()
                .map(|r| {
                    format!(
                        "us on {} {:.1} s ({}{})",
                        r.text("compound").unwrap_or_default(),
                        r.f("time_s").unwrap_or_default(),
                        count(r.i("laps"), "lap"),
                        wet(r)
                    )
                })
                .collect::<Vec<_>>();
            parts.push(format!("earlier laps: {}", laps.join(", ")));
        }
    }

    Ok((!parts.is_empty()).then(|| (vehicle, parts.join(" | "))))
}

/// The car's sector times as of its newest standing.
fn write_sectors(
    ctx: &Ctx,
    sc: &Scoring,
    vehicle: i64,
    cached: Option<&[Row]>,
) -> rusqlite::Result<()> {
    let fetched;
    let sectors = match cached {
        Some(rows) => rows,
        None => {
            let Some(id) = sc.cars.get(&vehicle).and_then(|st| st.i("id")) else {
                return Ok(());
            };
            fetched = rows(
                ctx.conn,
                "SELECT * FROM standing_sector WHERE standing_id = ? ORDER BY sector",
                [id],
            )?;
            fetched.as_slice()
        }
    };
    for s in sectors {
        let Some(sector) = s.i("sector") else {
            continue;
        };
        let time = |name| real(s.f(name).filter(|time| *time > 0.0));
        insert(
            ctx.conn,
            "sectors_now",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("sector", Value::Integer(sector + 1)),
                ("last_lap_s", time("last_lap")),
                ("best_lap_s", time("best_lap")),
                ("best_s", time("best")),
                ("current_lap_s", time("current_lap")),
            ],
        )?;
    }
    Ok(())
}

/// The car's wheels on its `telemetry` row or, opponents' being throttled, on `wheels_id`, the latest
/// row that has them.
fn write_wheels(
    ctx: &Ctx,
    vehicle: i64,
    telemetry: &Row,
    wheels_id: Option<i64>,
    laps: &[Lap],
    frac: f64,
) -> rusqlite::Result<()> {
    let Some(id) = telemetry.i("id") else {
        return Ok(());
    };
    let remaining = wear_remaining(laps);
    // The tyres' laps: since the last refuel or pit
    let start = laps
        .iter()
        .rposition(|lap| lap.refuelled || lap.pit)
        .map_or(0, |i| i + 1);
    let stint_laps = &laps[start..];
    let done = stint_laps
        .iter()
        .filter(|lap| lap.complete && Lap::has_wear(&lap.wear_end))
        .count();
    let n = done as f64 + frac;
    // Allow falling back into the previous lap when a throttled rival just crossed the line
    let from = laps
        .iter()
        .rev()
        .nth(1)
        .or(laps.last())
        .map_or(ctx.epoch.telemetry_from, |lap| lap.first_id);
    let mut wheels = wheels_at(ctx.conn, id)?;
    if let Some(latest) = wheels_id.filter(|latest| wheels.is_empty() && *latest >= from) {
        wheels = wheels_at(ctx.conn, latest)?;
    }
    for (wheel, r) in wheels {
        let Some(name) = WHEELS.get(wheel) else {
            continue;
        };
        let strips = inner_middle_outer(
            wheel,
            [
                r.f("tire_surface_temperature_left"),
                r.f("tire_surface_temperature_center"),
                r.f("tire_surface_temperature_right"),
            ],
        );
        let optimal = celsius(r.f("tire_optimal_temperature"));
        let surface = match strips {
            [Some(a), Some(b), Some(c)] => Some((a + b + c) / 3.0),
            _ => None,
        };
        let first = stint_laps.first().and_then(|lap| lap.wear_start[wheel]);
        let last = laps.last().and_then(|lap| lap.wear_end[wheel]);
        let rate = (done > 0 && n > 0.0)
            .then(|| {
                first
                    .zip(last)
                    .map(|(first, last)| (first - last).abs() / n * 100.0)
            })
            .flatten();
        let life = r.f("tire_wear").map(|wear| match remaining {
            true => wear * 100.0,
            false => (1.0 - wear) * 100.0,
        });
        // How old the life left and the core and carcass temperatures are, where they're a
        // reading rather than live
        let reading_age = r
            .f("tire_reading_time")
            .zip(telemetry.f("session_time"))
            .map(|(reading, now)| (now - reading).max(0.0));
        insert(
            ctx.conn,
            "wheels_now",
            vec![
                ("vehicle_id", Value::Integer(vehicle)),
                ("wheel", Value::Integer(wheel as i64)),
                ("wheel_name", Value::Text((*name).into())),
                ("life_left_pct", real(life)),
                ("stint_wear_pct_per_lap", real(rate)),
                ("compound", copy(&r, "tire_compound")),
                ("flat", copy(&r, "tire_flat")),
                ("detached", copy(&r, "wheel_detached")),
                ("surface_inner_c", real(strips[0])),
                ("surface_middle_c", real(strips[1])),
                ("surface_outer_c", real(strips[2])),
                ("core_c", copy(&r, "tire_inner_temperature_center")),
                ("carcass_c", copy(&r, "tire_carcass_temperature")),
                ("reading_age_s", real(reading_age)),
                ("optimal_c", real(optimal)),
                (
                    "surface_vs_optimal_c",
                    real(
                        surface
                            .zip(optimal)
                            .map(|(surface, optimal)| surface - optimal),
                    ),
                ),
                ("pressure_kpa", copy(&r, "tire_pressure")),
                ("cold_pressure_kpa", copy(&r, "tire_cold_pressure")),
                ("brake_c", copy(&r, "brake_temperature")),
                ("brake_optimal_c", copy(&r, "brake_optimal_temperature")),
                ("surface_type", copy(&r, "surface_type")),
                ("sliding_fraction", copy(&r, "sliding_fraction")),
            ],
        )?;
    }
    Ok(())
}

/// The forecast for this session, and the race's if this isn't it.
fn write_forecast(conn: &Connection, sc: &Scoring, now: Option<f64>) -> rusqlite::Result<()> {
    let Some(s) = &sc.session else {
        return Ok(());
    };
    let Some(kind) = s.text("session_type") else {
        return Ok(());
    };
    let end = session_end(s).filter(|end| *end > 0.0);
    let mut kinds = vec![kind];
    if kind != "race" {
        kinds.push("race");
    }
    for forecast_kind in kinds {
        let current = forecast_kind == kind;
        for r in Scoring::forecast(conn, forecast_kind)? {
            let fraction = r.f("session_fraction").unwrap_or(0.0);
            let sky = r
                .i("sky")
                .and_then(|sky| usize::try_from(sky).ok())
                .and_then(|sky| SKY.get(sky).copied());
            let minutes = end
                .zip(now)
                .filter(|_| current)
                .map(|(end, now)| (fraction * end - now) / 60.0);
            insert(
                conn,
                "forecast_now",
                vec![
                    ("session_type", Value::Text(forecast_kind.to_owned())),
                    ("is_current_session", flag(current)),
                    ("session_fraction", real(Some(fraction))),
                    ("minutes_from_now", real(minutes)),
                    ("part_of_session", Value::Text(part_of(fraction).to_owned())),
                    ("sky", text_or_null(sky)),
                    ("sky_text", copy(&r, "sky_text")),
                    ("rain_chance_pct", real(percent(r.f("rain_chance")))),
                    ("air_c", copy(&r, "temperature")),
                    ("humidity_pct", real(percent(r.f("humidity")))),
                    ("wind_speed_kmh", real(km_h(r.f("wind_speed")))),
                    ("wind_direction", copy(&r, "wind_direction")),
                ],
            )?;
        }
    }
    Ok(())
}

/// The races still to start, as `quick` shows them, from `sessions_now` and `rules_now`: for each,
/// how far ahead it is, its length, the fuel and tyre multipliers when they aren't ×1, and its
/// plan in short. `None` without such a race.
fn sessions_line(conn: &Connection) -> rusqlite::Result<Option<String>> {
    // In the event's order
    let sessions = rows(conn, "SELECT * FROM sessions_now ORDER BY rowid", [])?;
    let rules = rows(conn, "SELECT * FROM rules_now", [])?;
    let current = sessions
        .iter()
        .position(|r| r.s("status") == Some("current"));
    let mut clauses = Vec::new();
    for (index, r) in sessions.iter().enumerate() {
        // `write_sessions` gives a plan, or says why there's none, only to the races still to start
        let Some(plan_source) = r.text("plan_source") else {
            continue;
        };
        let kind = r.text("session_type").unwrap_or("race");
        let name = match r.i("session_number") {
            Some(number) => format!("{kind} {number}"),
            None => kind.to_owned(),
        };
        let when = match (r.s("status"), current.and_then(|c| index.checked_sub(c))) {
            (Some("current"), _) => " (not started)".to_owned(),
            (_, Some(1)) => " next".to_owned(),
            (_, Some(k)) => format!(" in {k} sessions"),
            (_, None) => String::new(),
        };
        let length = match (r.s("finish"), r.f("length_min"), r.i("length_laps")) {
            (Some("time"), Some(m), _) => format!("{m:.0} min (time)"),
            (Some("laps"), _, Some(n)) => lap_count(n as f64),
            (Some("time_then_laps"), Some(m), Some(n)) => {
                format!("{m:.0} min + {}", lap_count(n as f64))
            }
            (Some("first_of_time_and_laps"), Some(m), Some(n)) => {
                format!("{m:.0} min or {}", lap_count(n as f64))
            }
            _ => "length unknown".to_owned(),
        };
        let mut multipliers = String::new();
        for (rule, label) in [
            ("fuel_use_multiplier", "fuel"),
            ("tire_wear_multiplier", "tyres"),
        ] {
            // The race's own value before the event's
            let value = rules
                .iter()
                .filter(|v| {
                    v.s("name") == Some(rule)
                        && v.s("session_type")
                            .is_none_or(|t| Some(t) == r.s("session_type"))
                })
                .min_by_key(|v| v.s("session_type").is_none())
                .and_then(|v| v.text("value"));
            if let Some(value) = value.filter(|value| *value != "×1") {
                multipliers.push_str(&format!(", {label} {value}"));
            }
        }
        let plan = match r.f("expected_laps") {
            Some(expected) => {
                let mut parts = vec![format!("plan ~{}", lap_count(expected))];
                if let Some(fuel) = r.f("fuel_to_finish_l") {
                    parts.push(format!("{fuel:.0} L"));
                }
                if let Some(energy) = r.f("energy_to_finish_pct") {
                    parts.push(format!("VE {energy:.0}%"));
                }
                if let Some(stops) = r.i("stops_needed") {
                    parts.push(format!("{stops} stop{}", if stops == 1 { "" } else { "s" }));
                }
                format!("{} (from {plan_source})", parts.join(", "))
            }
            None => plan_source.to_owned(),
        };
        clauses.push(format!("{name}{when}: {length}{multipliers}; {plan}"));
    }
    Ok((!clauses.is_empty()).then(|| clauses.join(" | ")))
}

/// "1 lap", "39 laps": `n` rounded.
fn lap_count(n: f64) -> String {
    let n = format!("{n:.0}");
    let s = if n == "1" { "" } else { "s" };
    format!("{n} lap{s}")
}

/// The event's sessions, each done, current or upcoming, and its rules. The current session's laps
/// and time left are its own, live. Each race still to start has a plan, from `stint`'s pace and
/// use a lap (the player's current stint) and the player's `tank`: the current race only before
/// its start, and before the player has `started` it (completed a lap).
fn write_sessions(
    conn: &Connection,
    sc: &Scoring,
    now: Option<f64>,
    stint: Option<&Stint>,
    tank: Option<f64>,
    started: bool,
) -> rusqlite::Result<()> {
    let current = sc.current_event();
    let current_order = current.and_then(|r| r.i("event_order"));
    // A session the event doesn't list, though it lists others of its type (numbered otherwise,
    // say), or no session known yet: which of its sessions are done or still to come isn't known.
    // One that lists none of them (only races, during practice) has every session still to come
    let kind = sc.session.as_ref().and_then(|s| s.text("session_type"));
    let unknown = current.is_none()
        && kind.is_none_or(|kind| sc.event.iter().any(|r| r.text("session_type") == Some(kind)));
    for r in &sc.event {
        let is_current = current.is_some_and(|current| std::ptr::eq(current, r));
        let status = match (is_current, current_order, r.i("event_order")) {
            _ if unknown => "unknown",
            (true, _, _) => "current",
            (false, Some(current), Some(order)) if order < current => "done",
            _ => "upcoming",
        };
        let (length_laps, time_left) = match is_current {
            true => (
                sc.session
                    .as_ref()
                    .and_then(|s| s.i("max_laps"))
                    .filter(|n| *n != 0)
                    .or(r.i("length_laps")),
                sc.time_left(now).map(|t| t / 60.0),
            ),
            false => (r.i("length_laps"), None),
        };
        let start = r
            .f("start_time_of_day")
            .filter(|t| t.is_finite() && *t >= 0.0)
            .map(|t| {
                let minutes = (t / 60.0).round() as i64;
                format!("{:02}:{:02}", minutes / 60 % 24, minutes % 60)
            });
        let mut columns = vec![
            ("session_type", copy(r, "session_type")),
            ("session_number", copy(r, "session_number")),
            ("name", copy(r, "name")),
            ("status", Value::Text(status.to_owned())),
            ("length_min", real(r.f("length_time").map(|t| t / 60.0))),
            ("length_laps", integer(length_laps)),
            ("finish", copy(r, "finish")),
            ("time_left_min", real(time_left)),
            ("skipped", copy(r, "skipped")),
            ("start_time_of_day", text_or_null(start.as_deref())),
            ("track_rubber", copy(r, "track_rubber")),
            (
                "compound_change_required",
                copy(r, "compound_change_required"),
            ),
        ];
        // A plan for each race still to start
        let session = sc.session.as_ref();
        let planned = match status {
            "upcoming" => r.text("session_type") == Some("race"),
            "current" => session.is_some_and(before_the_start) && !started,
            _ => false,
        };
        if planned {
            // The session says whether the race under it has an extra lap, not the others
            let extra_lap = is_current && session.is_some_and(|s| s.b("extra_lap"));
            columns.extend(race_plan(r, length_laps, extra_lap, stint, tank));
        }
        insert(conn, "sessions_now", columns)?;
    }
    for r in &sc.rules {
        insert(
            conn,
            "rules_now",
            vec![
                ("name", copy(r, "name")),
                ("session_type", copy(r, "session_type")),
                ("value", copy(r, "value")),
            ],
        )?;
    }
    Ok(())
}

/// The plan for `race` (its `event_session` row, of `length_laps`) from its start, at `stint`'s
/// pace and use a lap when it has a baseline (a rough one of a single lap): its laps, the fuel and energy they
/// take, and the stops, starting with `tank` full. Only `plan_source` without a pace or a length.
fn race_plan(
    race: &Row,
    length_laps: Option<i64>,
    extra_lap: bool,
    stint: Option<&Stint>,
    tank: Option<f64>,
) -> Columns {
    let Some(stint) = stint.filter(|stint| !stint.baseline.is_empty()) else {
        return vec![("plan_source", Value::Text("no green laps yet".into()))];
    };
    let finish = race.text("finish").unwrap_or("unknown");
    let length_time = race.f("length_time");
    let Some(laps) = expected_laps(finish, length_time, length_laps, stint.avg_time, extra_lap)
    else {
        return vec![("plan_source", Value::Text("race length unknown".into()))];
    };
    let fuel = stint.average_use(|lap| lap.fuel_used);
    let energy = stint
        .average_use(|lap| lap.energy_used)
        .filter(|_| stint.energy_is_fraction())
        .map(|e| e * 100.0);
    let tank = tank.filter(|tank| tank.is_finite() && *tank > 0.0);
    // Laps on a full tank and full energy, whichever runs out first
    let full = [
        tank.zip(fuel).map(|(tank, fuel)| tank / fuel),
        energy.map(|e| 100.0 / e),
    ]
    .into_iter()
    .flatten()
    .reduce(f64::min);
    vec![
        ("expected_laps", real(Some(laps))),
        ("pace_s", real(stint.avg_time)),
        ("fuel_per_lap_l", real(fuel)),
        ("energy_per_lap_pct", real(energy)),
        ("fuel_to_finish_l", real(fuel.map(|fuel| laps * fuel))),
        ("energy_to_finish_pct", real(energy.map(|e| laps * e))),
        ("tank_capacity_l", real(tank)),
        (
            "stops_needed",
            integer(stops_for(full.map(|full| full - laps), full)),
        ),
        (
            "plan_source",
            Value::Text(format!(
                "{}, {}",
                stint.baseline_session.as_deref().unwrap_or("this session"),
                green_laps(stint.baseline.len())
            )),
        ),
    ]
}

// --------------------------------------------------------------------------- the car setup

/// One setting of the player's setup, as a `setup` row of the recording gives it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SetupValue {
    pub value: Option<String>,
    pub step: Option<i64>,
    pub min_step: Option<i64>,
    pub max_step: Option<i64>,
    pub saved_value: Option<String>,
}

/// A setting's value changing after the first setup.
#[derive(Debug, PartialEq)]
pub(super) struct SetupChange {
    pub name: String,
    pub at: SetAt,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub source: Option<String>,
}

/// When a set was written: the row it's dated by (the latest of any car's), the session time and
/// session as the last scoring update gave them, and the player's latest row then, with its lap.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct SetAt {
    pub telemetry_id: Option<i64>,
    pub session_time: Option<f64>,
    pub session_type: Option<String>,
    pub session_number: Option<i64>,
    pub player_row: Option<i64>,
    pub lap: Option<i64>,
    pub player_time: Option<f64>,
}

/// This session: where its rows start, and its type and number.
#[derive(Debug, Default, Clone)]
pub(super) struct SessionRows {
    pub first: i64,
    pub session_type: Option<String>,
    pub session_number: Option<i64>,
}

impl SetAt {
    /// The player's lap, if it's one of this session's: before the player drives in a session,
    /// their rows are still the last one's.
    fn lap_in(&self, session: &SessionRows) -> Option<i64> {
        // Until they drive in it, their latest row is ahead of its clock (which started again):
        // the last session's
        let not_ahead = self
            .player_time
            .zip(self.session_time)
            .is_none_or(|(player, set)| player <= set + 1.0);
        self.lap.filter(|_| {
            self.in_session(session)
                && not_ahead
                && self.player_row.is_some_and(|row| row >= session.first)
        })
    }

    /// Whether it was written in this session: the one scoring named then, which also holds for
    /// one loaded in its garage before the player drove (on iRacing the player writes no rows
    /// there). Without one named, by its row.
    fn in_session(&self, session: &SessionRows) -> bool {
        match self.session_type.is_some() || self.session_number.is_some() {
            true => {
                self.session_type == session.session_type
                    && self.session_number == session.session_number
            }
            false => self.telemetry_id.is_some_and(|id| id >= session.first),
        }
    }
}

/// The player's car: the standings', so it's known before the player drives (iRacing writes no
/// rows for it in the garage), or else the one their latest row is for.
pub(super) fn setup_player(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    let standing = scalar::<i64>(
        conn,
        "SELECT vehicle_id FROM standings WHERE is_player = 1 ORDER BY id DESC LIMIT 1",
        [],
    )?;
    match standing {
        Some(vehicle) => Ok(Some(vehicle)),
        None => scalar::<i64>(
            conn,
            "SELECT vehicle_id FROM telemetry WHERE is_player = 1 ORDER BY id DESC LIMIT 1",
            [],
        ),
    }
}

/// The player's setup, as the recording's sets have built it up.
#[derive(Debug, Default)]
pub(super) struct SetupHistory {
    /// Each setting now, with when it last changed
    pub now: BTreeMap<String, (SetupValue, SetAt)>,
    pub changes: Vec<SetupChange>,
    /// The latest set's
    pub file_name: Option<String>,
    pub modified: Option<bool>,
    pub as_of: SetAt,
}

/// The player's setup from the recording's `setup_set` and `setup` tables. None without one: the
/// game doesn't report it, or the recording is from before setups were recorded.
///
/// The recorder writes a car's first set whole and after it only what changed, so the sets are
/// walked in order. A set for another car than the set before it is whole again, so it starts
/// the setup over. Only values are compared: a set repeating them (after a restart) is no change.
pub(super) fn setup_history(
    conn: &Connection,
    player: Option<i64>,
) -> rusqlite::Result<Option<SetupHistory>> {
    if !conn.table_exists(None::<&str>, "setup_set")?
        || !conn.table_exists(None::<&str>, "setup")?
    {
        return Ok(None);
    }
    // The player's row a set was written with, and its lap, by the set's id: a set's settings are
    // many rows
    let player_rows = conn
        .prepare_cached(
            "SELECT s.id, s.player_telemetry_id, t.lap, t.session_time
             FROM setup_set s LEFT JOIN telemetry t ON t.id = s.player_telemetry_id",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                (
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<f64>>(3)?,
                ),
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let mut stmt = conn.prepare_cached(
        "SELECT s.id, s.vehicle_id, s.telemetry_id, s.session_time, s.file_name, s.modified,
                s.source, r.name, r.value, r.step, r.min_step, r.max_step, r.saved_value,
                s.session_type, s.session_number
         FROM setup_set s LEFT JOIN setup r ON r.setup_set_id = s.id
         ORDER BY s.id, r.name",
    )?;
    let mut rows = stmt.query([])?;
    let mut history = None::<SetupHistory>;
    // The set being read, the car of the one before it, and whether it's the player's whole one
    let (mut set, mut car, mut players, mut whole) =
        (None::<i64>, None::<Option<i64>>, false, false);
    let (mut at, mut source) = (SetAt::default(), None);
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        if set != Some(id) {
            set = Some(id);
            let vehicle: Option<i64> = row.get(1)?;
            whole = car != Some(vehicle);
            car = Some(vehicle);
            players = vehicle.is_none() || vehicle == player;
            if !players {
                continue;
            }
            if whole {
                history = Some(SetupHistory::default());
            }
            let (player_row, lap, player_time) = player_rows.get(&id).copied().unwrap_or_default();
            at = SetAt {
                telemetry_id: row.get(2)?,
                session_time: row.get(3)?,
                session_type: row.get(13)?,
                session_number: row.get(14)?,
                player_row,
                lap,
                player_time,
            };
            source = row.get(6)?;
            let h = history.get_or_insert_default();
            let (file_name, modified) = (row.get(4)?, row.get(5)?);
            // As of the set only if it says something new: one written again whole (after a
            // recorder restart) isn't news of the setup
            if whole || file_name != h.file_name || modified != h.modified {
                h.as_of = at.clone();
            }
            h.file_name = file_name;
            h.modified = modified;
        }
        if !players {
            continue;
        }
        let Some(h) = &mut history else {
            continue;
        };
        // A set with no settings of its own (its file name or modified flag changed)
        let Some(name) = row.get::<_, Option<String>>(7)? else {
            continue;
        };
        let new = SetupValue {
            value: row.get(8)?,
            step: row.get(9)?,
            min_step: row.get(10)?,
            max_step: row.get(11)?,
            saved_value: row.get(12)?,
        };
        let old = h.now.remove(&name);
        let old_value = old.as_ref().and_then(|(old, _)| old.value.clone());
        let changed = old_value != new.value;
        if changed {
            h.as_of = at.clone();
        }
        if changed && !whole {
            h.changes.push(SetupChange {
                name: name.clone(),
                at: at.clone(),
                old_value,
                new_value: new.value.clone(),
                source: source.clone(),
            });
        }
        // A NULL value: the setting is gone
        if new.value.is_some() {
            let changed_at = match old {
                Some((_, kept)) if !changed => kept,
                _ => at.clone(),
            };
            h.now.insert(name, (new, changed_at));
        }
    }
    Ok(history)
}

#[derive(Clone, PartialEq, Eq)]
struct SetupKey {
    max_set_id: Option<i64>,
    session_start: i64,
    session_type: Option<String>,
    session_number: Option<i64>,
    player: Option<i64>,
    standings_tail: Option<i64>,
    player_stints: Vec<(i64, i64)>,
}

struct SetupSummary {
    file_name: Option<String>,
    modified: Option<bool>,
    as_of_lap: Option<i64>,
}

struct SetupCache {
    key: SetupKey,
    summary: Option<SetupSummary>,
}

/// Binary-searches `car_state.id` for the last row strictly before `from_telemetry_id`, so
/// sequential streaming starts at the current session without scanning earlier epochs.
fn car_state_start_cursor(conn: &Connection, from_telemetry_id: i64) -> rusqlite::Result<i64> {
    use rusqlite::OptionalExtension;
    let hi = scalar::<i64>(conn, "SELECT MAX(id) FROM car_state", [])?.unwrap_or(0);
    if hi <= 1000 || from_telemetry_id <= 1 {
        return Ok(0);
    }
    let mut lo = 1i64;
    let mut hi_bound = hi + 1;
    let mut stmt = conn.prepare_cached(
        "SELECT id, telemetry_id FROM car_state WHERE id >= ?1 ORDER BY id LIMIT 1",
    )?;
    while lo < hi_bound {
        let mid = lo + (hi_bound - lo) / 2;
        match stmt
            .query_row([mid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .optional()?
        {
            Some((_, tid)) if tid >= from_telemetry_id => hi_bound = mid,
            Some((found_id, _)) => lo = found_id + 1,
            None => hi_bound = mid,
        }
    }
    Ok(lo - 1)
}

/// Whether any attached schema (`main` or `recording`) has a table named `name`.
fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM pragma_table_list WHERE name = ?1 AND type = 'table'")?
        .exists([name])
}

#[derive(Clone, PartialEq, Eq)]
struct RefreshFingerprint {
    data_version: i64,
    epoch: Option<i64>,
    cursor: i64,
    standings_cursor: i64,
    session_cursor: i64,
    behind: bool,
    failed: bool,
    strategy_version: u64,
}

struct RefreshState {
    fp: RefreshFingerprint,
    note: Option<String>,
}

impl RefreshState {
    fn same_inputs(&self, other: &RefreshFingerprint) -> bool {
        self.fp == *other
    }
}

/// `setup_now`, `setup_changes` and `race_state`'s setup columns. They cover the whole recording,
/// not only this session: the setup carries over from one to the next. Their laps are this
/// session's only: a lap number from an earlier session would read as one of this session's.
fn write_setup(
    conn: &Connection,
    player: Option<i64>,
    session: SessionRows,
    stints: &[Segment],
) -> rusqlite::Result<Option<SetupSummary>> {
    let Some(history) = setup_history(conn, player)? else {
        return Ok(None);
    };
    for (name, (setting, changed_at)) in &history.now {
        insert(
            conn,
            "setup_now",
            vec![
                ("name", Value::Text(name.clone())),
                ("value", text_or_null(setting.value.as_deref())),
                ("step", integer(setting.step)),
                ("min_step", integer(setting.min_step)),
                ("max_step", integer(setting.max_step)),
                ("saved_value", text_or_null(setting.saved_value.as_deref())),
                ("changed_lap", integer(changed_at.lap_in(&session))),
            ],
        )?;
    }
    for change in &history.changes {
        let at = &change.at;
        // `stints` are this session's: a change in an earlier one has none
        let stint = setup_stint(stints, at.lap_in(&session), at.session_time);
        insert(
            conn,
            "setup_changes",
            vec![
                ("name", Value::Text(change.name.clone())),
                ("lap", integer(at.lap_in(&session))),
                ("this_session", flag(at.in_session(&session))),
                ("stint_id", integer(stint)),
                ("old_value", text_or_null(change.old_value.as_deref())),
                ("new_value", text_or_null(change.new_value.as_deref())),
                ("source", text_or_null(change.source.as_deref())),
                ("session_time_s", real(at.session_time)),
            ],
        )?;
    }
    let as_of_lap = history.as_of.lap_in(&session);
    conn.execute(
        "UPDATE race_state SET setup_file = ?, setup_modified = ?, setup_as_of_lap = ?",
        rusqlite::params![history.file_name, history.modified, as_of_lap],
    )?;
    Ok(Some(SetupSummary {
        file_name: history.file_name,
        modified: history.modified,
        as_of_lap,
    }))
}

/// The stint a setup change came in, by its lap and when: none while drivers hand over, or when
/// that isn't known.
fn setup_stint(stints: &[Segment], lap: Option<i64>, time: Option<f64>) -> Option<i64> {
    match place(stints, lap?, time, time) {
        Place::Stint(i) => Some(stints[i].id),
        Place::Across | Place::Unknown => None,
    }
}

/// The weather of a session starting, if the tool follows it: with the last numbers learned, or
/// the shipped ones
fn live_weather(shared: &Shared) -> Option<LiveWeather> {
    if !shared.follows_weather {
        return None;
    }
    let model = match &shared.learning {
        Some(learning) => history::load_fitted(learning.dir()),
        None => history::shipped_fitted(),
    };
    Some(LiveWeather::new(model))
}

/// Where the newest session starts: the epoch's first row or, in a recording without epochs, where
/// the player's clock last went back, on a scan of all its rows, only done once. (Should it go back
/// within an epoch, `apply_telemetry` starts the session there as it reads the rows.)
fn session_start(conn: &Connection, epoch: Epoch) -> rusqlite::Result<i64> {
    let from = epoch.telemetry_from;
    if epoch.id.is_some() {
        return Ok(from);
    }
    let top = scalar::<i64>(conn, "SELECT MAX(id) FROM telemetry", [])?.unwrap_or(0);
    let (mut start, mut player_t, mut lo) = (from, None::<f64>, from);
    while lo <= top {
        let hi = top.min(lo + 200_000 - 1);
        for r in rows(
            conn,
            "SELECT id, session_time FROM telemetry WHERE is_player = 1 AND id BETWEEN ? AND ? ORDER BY id",
            params![lo, hi],
        )? {
            let (Some(id), Some(t)) = (r.i("id"), r.f("session_time")) else {
                continue;
            };
            if player_t.is_some_and(|before| t < before - 1.0) {
                start = frame_start(conn, id, t)?;
            }
            player_t = Some(t);
        }
        lo = hi + 1;
    }
    Ok(start)
}

/// The first row of the frame the player's first row of a session belongs to: after the last row
/// around it whose clock is the old session's. Never before the player's last row of that session,
/// or the clock would be seen going back again from there.
fn frame_start(conn: &Connection, id: i64, t: f64) -> rusqlite::Result<i64> {
    let old = scalar::<i64>(
        conn,
        "SELECT MAX(id) FROM telemetry WHERE id BETWEEN ? AND ? AND session_time > ?",
        params![id - FRAME_WINDOW, id - 1, t + 0.5],
    )?;
    let from = old.map_or(id - FRAME_WINDOW, |old| old + 1);
    Ok(scalar::<i64>(
        conn,
        "SELECT MIN(id) FROM telemetry WHERE id BETWEEN ? AND ?",
        params![from, id],
    )?
    .unwrap_or(id))
}

/// What the laps take of a telemetry row's wheel.
#[derive(Clone, Copy, Default)]
pub(super) struct WheelRow {
    /// The tyre's surface strips (left, centre and right of the car), and their mean
    pub strips: [Option<f64>; 3],
    pub surface: Option<f64>,
    /// Only where it's live (see the header's tire_reading_time)
    pub carcass: Option<f64>,
    pub optimal: Option<f64>,
    pub pressure: Option<f64>,
    pub brake: Option<f64>,
    /// The size of the tyre's combined lateral and longitudinal force (N)
    pub grip_force: Option<f64>,
    /// `None` where it's only a last reading (see the header's tire_reading_time), which isn't the
    /// lap's wear
    pub wear: Option<f64>,
}

/// The wheels of the telemetry rows from `from` to `to`, whichever car's, by row and wheel.
fn wheel_rows(
    conn: &Connection,
    from: i64,
    to: i64,
) -> rusqlite::Result<HashMap<i64, [WheelRow; 4]>> {
    const FULL_SQL: &str = "SELECT telemetry_id, wheel, tire_surface_temperature_left, \
                tire_surface_temperature_center, tire_surface_temperature_right, \
                brake_temperature, CASE WHEN tire_reading_time IS NULL THEN tire_wear END, \
                CASE WHEN tire_reading_time IS NULL THEN tire_carcass_temperature END, \
                tire_optimal_temperature, tire_pressure, lateral_force, longitudinal_force \
         FROM telemetry_wheel WHERE telemetry_id BETWEEN ? AND ?";
    let mut stmt = match conn.prepare_cached(FULL_SQL) {
        Ok(stmt) => stmt,
        Err(rusqlite::Error::SqlInputError { .. }) => {
            let Some(compat) = wheel_rows_compat_sql(conn)? else {
                return Ok(HashMap::new());
            };
            conn.prepare_cached(&compat)?
        }
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::Unknown => {
            let Some(compat) = wheel_rows_compat_sql(conn)? else {
                return Ok(HashMap::new());
            };
            conn.prepare_cached(&compat)?
        }
        Err(e) => return Err(e),
    };
    let mut wheels = HashMap::<i64, [WheelRow; 4]>::new();
    let mut rows = stmt.query([from, to])?;
    while let Some(r) = rows.next()? {
        let Some(wheel) = usize::try_from(r.get::<_, i64>(1)?).ok().filter(|w| *w < 4) else {
            continue;
        };
        let strips: [Option<f64>; 3] = [r.get(2)?, r.get(3)?, r.get(4)?];
        let surface = match strips {
            [Some(l), Some(c), Some(r)] => Some((l + c + r) / 3.0),
            _ => None,
        };
        let force = (r.get::<_, Option<f64>>(10)?).zip(r.get::<_, Option<f64>>(11)?);
        wheels.entry(r.get(0)?).or_default()[wheel] = WheelRow {
            strips,
            surface,
            carcass: (r.get::<_, Option<f64>>(7)?).filter(|c| *c > NO_TEMPERATURE_C && *c != 0.0),
            optimal: r.get(8)?,
            pressure: r.get(9)?,
            grip_force: force.map(|(lat, lon)| lat.hypot(lon)).filter(|f| f.is_finite()),
            brake: r.get(5)?,
            wear: r.get(6)?,
        };
    }
    Ok(wheels)
}

/// Builds a schema-compatible `wheel_rows` query for older recordings or minimal test fixtures
/// missing newer `telemetry_wheel` columns (returning `None` if the table itself is absent).
fn wheel_rows_compat_sql(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let mut stmt = conn.prepare_cached("SELECT name FROM pragma_table_info('telemetry_wheel')")?;
    let cols = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    if !cols.contains("telemetry_id") || !cols.contains("wheel") {
        return Ok(None);
    }
    let col = |name: &'static str| if cols.contains(name) { name } else { "NULL" };
    let has_rt = cols.contains("tire_reading_time");
    let wear = match (has_rt, cols.contains("tire_wear")) {
        (true, true) => "CASE WHEN tire_reading_time IS NULL THEN tire_wear END",
        (false, true) => "tire_wear",
        (_, false) => "NULL",
    };
    let carcass = match (has_rt, cols.contains("tire_carcass_temperature")) {
        (true, true) => "CASE WHEN tire_reading_time IS NULL THEN tire_carcass_temperature END",
        (false, true) => "tire_carcass_temperature",
        (_, false) => "NULL",
    };
    Ok(Some(format!(
        "SELECT telemetry_id, wheel, {}, {}, {}, {}, {wear}, {carcass}, {}, {}, {}, {} \
         FROM telemetry_wheel WHERE telemetry_id BETWEEN ? AND ?",
        col("tire_surface_temperature_left"),
        col("tire_surface_temperature_center"),
        col("tire_surface_temperature_right"),
        col("brake_temperature"),
        col("tire_optimal_temperature"),
        col("tire_pressure"),
        col("lateral_force"),
        col("longitudinal_force"),
    )))
}

/// Adds a player's sample's temperature rises to the section of the lap it's in. Only rises: heat
/// that builds in one place shows there even if it's shed again on the next straight. What it rose
/// from is the car's last reading before this sample, whichever corner that was in.
fn add_rises(
    build: &mut LapBuild,
    layout: &Layout,
    wheels: &[WheelRow; 4],
    sample: &Sample,
) {
    // Ignore the approach to the line, just as the distance trace does.
    if build.top == 0.0
        && sample
            .lap_distance
            .is_some_and(|d| d > layout.length * FIRST_DISTANCE)
    {
        return;
    }
    let Some(section) = layout
        .corners
        .iter()
        .rposition(|corner| corner.boundary <= build.top)
    else {
        return;
    };
    let phase = match (sample.brake, sample.throttle) {
        (Some(b), _) if b >= BRAKE_ON => Some(0),
        (_, Some(t)) if t >= THROTTLE_ON => Some(2),
        (None, None) => None,
        _ => Some(1),
    };
    let last_reading = |build: &LapBuild, wheel: usize, kind: usize| {
        build.rises[..=section]
            .iter()
            .rev()
            .find_map(|rises| rises[wheel].last[kind])
    };
    for (wheel, row) in wheels.iter().enumerate() {
        for (kind, now) in [row.surface, row.brake].iter().enumerate() {
            let Some(now) = *now else {
                continue;
            };
            let before = last_reading(build, wheel, kind);
            let rises = &mut build.rises[section][wheel];
            if let Some(before) = before
                && now > before
            {
                match phase {
                    Some(phase) => rises.by_phase[kind][phase] += now - before,
                    None => rises.other[kind] += now - before,
                }
            }
            rises.last[kind] = Some(now);
        }
    }
}

// --------------------------------------------------------------------------- the track description

/// A key for the description, to tell whether a calibration is for it: its track and its turns,
/// as another description of the track (another layout, or one put right) has them elsewhere.
pub(super) fn track_key(track: &Json) -> String {
    let name = track
        .get("source_track")
        .or_else(|| track.get("name"))
        .and_then(Json::as_str)
        .unwrap_or_default();
    format!("{name} {}", track.get("turn").unwrap_or(&Json::Null))
}

/// The shift the description has been moved by, if it has.
fn applied_shift(shared: &Shared, track: &Json) -> Option<f64> {
    lock(&shared.calibration)
        .as_ref()
        .filter(|applied| applied.track == track_key(track))
        .map(|applied| applied.calibration.shift)
}

/// The description's turns, in metres. A turn may run across the line.
pub(super) fn track_turns(track: &Json, length: f64) -> Vec<Turn> {
    json_list(track, "turn")
        .into_iter()
        .enumerate()
        .filter_map(|(k, t)| {
            let (start, end) = (
                num(t, "start")?.rem_euclid(1.0),
                num(t, "end")?.rem_euclid(1.0),
            );
            let apex = num(t, "marker")
                .unwrap_or_else(|| start + (end - start).rem_euclid(1.0) / 2.0)
                .rem_euclid(1.0);
            Some(Turn {
                label: turn_label(k, t),
                direction: match t.get("direction").and_then(Json::as_i64) {
                    Some(0) => Some("left"),
                    Some(1) => Some("right"),
                    _ => None,
                },
                scale: t.get("scale").and_then(Json::as_i64),
                start: start * length,
                apex: apex * length,
                end: end * length,
            })
        })
        .collect()
}

/// Normalizes a lap fraction to `[0.0, 1.0]`, keeping `1.0` as the end of the lap (not `0.0`).
fn track_fraction(frac: f64) -> f64 {
    let frac = if (0.0..=1.0).contains(&frac) {
        frac
    } else {
        frac.rem_euclid(1.0)
    };
    if frac == 0.0 { 0.0 } else { frac }
}

/// Formats one track position in rounded metres, or as a 3-decimal lap fraction without a length.
fn track_dist(frac: f64, length: Option<f64>) -> String {
    let frac = track_fraction(frac);
    match length {
        Some(l) => format!("{} m", (frac * l).round() as i64),
        None => format!("{frac:.3}"),
    }
}

/// Formats a track `start`-`end` span (which may wrap across the start/finish line).
fn track_range(start: f64, end: f64, length: Option<f64>) -> String {
    let (start, end) = (track_fraction(start), track_fraction(end));
    match length {
        Some(l) => format!(
            "{}-{} m",
            (start * l).round() as i64,
            (end * l).round() as i64
        ),
        None => format!("{start:.3}-{end:.3}"),
    }
}

/// The longest class, loss or turn name shown unquoted: the track data has none longer.
const TRACK_TOKEN_CHARS: usize = 16;

/// Emits a short plain ASCII label unquoted; escapes anything else via `telemetry_text`.
fn safe_track_token(text: &str) -> Cow<'_, str> {
    if !text.is_empty()
        && text.len() <= TRACK_TOKEN_CHARS
        && (text.chars()).all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
    {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(telemetry_text(text))
    }
}

/// Formats an optional `time[0]` pit/penalty time-loss object into `PIT LOSS ...`.
fn format_pit_losses(track: &Json) -> Option<String> {
    let time_obj = track
        .get("time")
        .and_then(|t| t.as_array().and_then(|a| a.first()).or(Some(t)))
        .and_then(Json::as_object)?;
    let finite_secs = |v: &Json| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            .filter(|x| x.is_finite())
    };

    let mut groups = Vec::new();
    let mut flat = Vec::new();
    let mut keys: Vec<&String> = time_obj.keys().collect();
    keys.sort();
    for class in keys {
        if class.is_empty() {
            continue;
        }
        let val = &time_obj[class];
        if let Some(items) = val.as_array() {
            let entries: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    let name = item
                        .get("name")
                        .and_then(Json::as_str)
                        .filter(|s| !s.is_empty())?;
                    let secs = finite_secs(item.get("time")?)?;
                    Some(format!(
                        "{} {}s",
                        safe_track_token(name),
                        real_text(secs)
                    ))
                })
                .collect();
            if !entries.is_empty() {
                groups.push(format!(
                    "{}: {}",
                    safe_track_token(class),
                    entries.join(", ")
                ));
            }
        } else if let Some(map) = val.as_object() {
            let mut sub_keys: Vec<&String> = map.keys().collect();
            sub_keys.sort();
            let entries: Vec<String> = sub_keys
                .into_iter()
                .filter_map(|k| {
                    if k.is_empty() {
                        return None;
                    }
                    let secs = finite_secs(&map[k])?;
                    Some(format!("{} {}s", safe_track_token(k), real_text(secs)))
                })
                .collect();
            if !entries.is_empty() {
                groups.push(format!(
                    "{}: {}",
                    safe_track_token(class),
                    entries.join(", ")
                ));
            }
        } else if let Some(secs) = finite_secs(val) {
            flat.push(format!(
                "{} {}s",
                safe_track_token(class),
                real_text(secs)
            ));
        }
    }
    if !flat.is_empty() {
        groups.push(flat.join(", "));
    }
    (!groups.is_empty()).then(|| format!("PIT LOSS {}", groups.join(" | ")))
}

/// Formats one turn object as `T1 "Name" right scale 2 700-900 m (apex 800 m)`.
fn format_turn_line(turn: &Json, length: Option<f64>) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(n) = turn.get("number") {
        let number = if let Some(i) = n.as_i64() {
            Some(format!("T{i}"))
        } else if let Some(u) = n.as_u64() {
            Some(format!("T{u}"))
        } else if let Some(f) = n.as_f64().filter(|x| x.is_finite()) {
            Some(format!("T{}", real_text(f)))
        } else {
            n.as_str()
                .filter(|s| !s.is_empty())
                .map(|s| format!("T{}", safe_track_token(s)))
        };
        if let Some(number) = number {
            parts.push(number);
        }
    }
    if let Some(name) = turn
        .get("name")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(telemetry_text(name));
    }
    match turn.get("direction").and_then(Json::as_i64) {
        Some(0) => parts.push("left".into()),
        Some(1) => parts.push("right".into()),
        _ => {}
    }
    if let Some(scale) = turn
        .get("scale")
        .and_then(Json::as_i64)
        .filter(|s| (1..=6).contains(s))
    {
        parts.push(format!("scale {scale}"));
    }
    match (
        num(turn, "start").filter(|x| x.is_finite()),
        num(turn, "end").filter(|x| x.is_finite()),
    ) {
        (Some(start), Some(end)) => parts.push(track_range(start, end, length)),
        (Some(start), None) => parts.push(format!("from {}", track_dist(start, length))),
        (None, Some(end)) => parts.push(format!("to {}", track_dist(end, length))),
        (None, None) => {}
    }
    if let Some(apex) = num(turn, "marker").filter(|x| x.is_finite()) {
        parts.push(format!("(apex {})", track_dist(apex, length)));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Formats a track description into a compact plain-text summary with distances in rounded metres
/// (or lap fractions when the track length is unknown).
fn format_track_summary(
    track: &Json,
    length: Option<f64>,
    calibration: Option<Calibration>,
    sector_source: &str,
) -> String {
    let length = length.filter(|l| l.is_finite() && *l > 0.0);
    let name = track
        .get("name")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            track
                .get("source_track")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("unknown");
    let len_text = match length {
        Some(l) => format!("{} m", l.round() as i64),
        None => "unknown".into(),
    };
    let cal_text = match calibration.filter(|c| c.shift.is_finite()) {
        Some(c) => format!("calibrated (shift {} m)", c.shift.round() as i64),
        None => "uncalibrated".into(),
    };
    let borrowed = match track.get("borrowed") {
        Some(Json::Object(b)) => {
            let sim = b.get("sim").and_then(Json::as_str).filter(|s| !s.is_empty());
            let layout = b
                .get("layout")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty());
            match (sim, layout) {
                (Some(sim), Some(layout)) => format!(
                    " | borrowed from {} {}",
                    telemetry_text(sim),
                    telemetry_text(layout)
                ),
                (Some(sim), None) => format!(" | borrowed from {}", telemetry_text(sim)),
                (None, Some(layout)) => format!(" | borrowed from {}", telemetry_text(layout)),
                (None, None) => " | borrowed".into(),
            }
        }
        Some(Json::Bool(true)) => " | borrowed".into(),
        _ => String::new(),
    };

    let mut lines = vec![format!(
        "TRACK {} | length {len_text} | sectors {sector_source} | calibration {cal_text}{borrowed}",
        telemetry_text(name),
    )];

    if let Some(pit_loss) = format_pit_losses(track) {
        lines.push(pit_loss);
    }

    let mut pit_lane = Vec::new();
    if let Some(entry) = num(track, "pitentry").filter(|x| x.is_finite()) {
        pit_lane.push(format!("entry {}", track_dist(entry, length)));
    }
    if let Some(exit) = num(track, "pitexit").filter(|x| x.is_finite()) {
        pit_lane.push(format!("exit {}", track_dist(exit, length)));
    }
    if !pit_lane.is_empty() {
        lines.push(format!("PIT LANE {}", pit_lane.join(", ")));
    }

    let sectors: Vec<String> = json_list(track, "sector")
        .into_iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let marker = num(s, "marker").filter(|x| x.is_finite())?;
            Some(format!("S{} ends {}", i + 1, track_dist(marker, length)))
        })
        .collect();
    if !sectors.is_empty() {
        lines.push(format!("SECTORS {}", sectors.join(", ")));
    }

    let turns: Vec<String> = json_list(track, "turn")
        .into_iter()
        .filter_map(|t| format_turn_line(t, length))
        .collect();
    if !turns.is_empty() {
        lines.push("TURNS".into());
        lines.extend(turns);
    }

    let straights: Vec<String> = json_list(track, "straight")
        .into_iter()
        .filter_map(|s| {
            let mut parts = Vec::new();
            if let Some(name) = s
                .get("name")
                .and_then(Json::as_str)
                .filter(|n| !n.is_empty())
            {
                parts.push(telemetry_text(name));
            }
            match (
                num(s, "start").filter(|x| x.is_finite()),
                num(s, "end").filter(|x| x.is_finite()),
            ) {
                (Some(start), Some(end)) => parts.push(track_range(start, end, length)),
                (Some(start), None) => parts.push(format!("from {}", track_dist(start, length))),
                (None, Some(end)) => parts.push(format!("to {}", track_dist(end, length))),
                (None, None) => {}
            }
            (!parts.is_empty()).then(|| parts.join(" "))
        })
        .collect();
    if !straights.is_empty() {
        lines.push(format!("STRAIGHTS {}", straights.join("; ")));
    }

    let source = track
        .get("source")
        .and_then(Json::as_str)
        .filter(|s| !s.is_empty());
    match source {
        Some(s)
            if !s.chars().any(super::is_unsafe_telemetry_char)
                && s.chars().count() <= super::TELEMETRY_TEXT_CHARS =>
        {
            lines.push(format!("SOURCE {s}"))
        }
        Some(s) => lines.push(format!("SOURCE {}", telemetry_text(s))),
        None => lines.push(format!("SOURCE {TRACK_SOURCE}")),
    }
    lines.join("\n")
}

/// `track`: a compact plain-text circuit summary, its positions lined up with the laps and in
/// metres.
fn track_json(conn: &Connection, shared: &Shared, stream: &Stream) -> anyhow::Result<String> {
    // One snapshot of the recording, of the epoch the stream follows
    let _snapshot = conn.unchecked_transaction()?;
    if active_epoch(conn)?.id != stream.epoch.id {
        bail!("the recording moved on to another session: just retry");
    }
    let session = row(
        conn,
        "SELECT * FROM session WHERE id >= ? ORDER BY id DESC LIMIT 1",
        [stream.epoch.session_from],
    )?;
    let name = session.as_ref().and_then(|s| s.text("track"));
    let session_length = session.as_ref().and_then(|s| s.f("track_length"));
    let Some(mut track) = read_track(&shared.path, name) else {
        return Ok(format!(
            "TRACK no description for {} (no track map is loaded for this circuit; corner_passes uses telemetry braking zones, not official turn numbers — never call a braking zone \"Turn N\")",
            telemetry_text(name.unwrap_or("this track"))
        ));
    };
    let length = track_length(&track, session_length).filter(|l| l.is_finite() && *l > 0.0);
    let applied = lock(&shared.calibration)
        .as_ref()
        .filter(|applied| applied.track == track_key(&track))
        .map(|applied| applied.calibration);
    let applied = match (length, applied) {
        (Some(length), Some(calibration)) => {
            shift_track(&mut track, calibration.shift / length);
            Some(calibration)
        }
        _ => None,
    };
    // The simulator's own timing lines are already where its laps are: after the shift
    let count = session
        .as_ref()
        .and_then(|s| s.i("sector_count"))
        .filter(|n| *n > 0);
    let timing = match (count, length) {
        (Some(count), Some(length)) => timing_sector_ends(&stream.sector_lines, count, length),
        _ => None,
    };
    let described = track.get("sector").and_then(Json::as_array).map(Vec::len);
    let source = match (timing, count) {
        (Some(ends), _) => {
            track["sector"] = ends
                .iter()
                .enumerate()
                .map(|(i, end)| serde_json::json!({"name": (i + 1).to_string(), "marker": end}))
                .collect();
            "timing"
        }
        // Another simulator's, or another split of the lap: not the sectors the times are for
        (None, Some(count)) if described.is_some_and(|n| n as i64 != count) => {
            if let Some(object) = track.as_object_mut() {
                object.remove("sector");
            }
            "none"
        }
        _ if described.is_some() => "track data",
        _ => "none",
    };
    Ok(format_track_summary(&track, length, applied, source))
}

/// Where each of the simulator's `count` timing sectors ends, as fractions of the lap: the median
/// of where the player's laps crossed into the next (`lines`, see `Stream::sector_lines`), the last
/// at the line. `None` until every one of those lines has been crossed, or if they don't come one
/// after another round the lap; and with a single sector, which has no line to see.
fn timing_sector_ends(
    lines: &HashMap<i64, Vec<f64>>,
    count: i64,
    length: f64,
) -> Option<Vec<f64>> {
    let mut ends = Vec::new();
    for sector in 0..count - 1 {
        let mut seen = lines.get(&sector)?.clone();
        seen.retain(|d| (0.0..=length).contains(d));
        if seen.is_empty() {
            return None;
        }
        seen.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        ends.push(seen[seen.len() / 2] / length);
    }
    ends.push(1.0);
    // Stray crossings (a rewind, say) can outnumber the real ones over a lap or two
    let in_order = ends.first().is_some_and(|first| *first > 0.0)
        && ends.windows(2).all(|pair| pair[0] < pair[1]);
    (count > 1 && in_order).then_some(ends)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::*, *};
    use crate::engineer::weather::learning::Learning;
    use bono_sim::recorder::DATABASE;

    async fn query(engineer: &Engineer, query: &str) -> Vec<Vec<String>> {
        let out = run(
            engineer,
            serde_json::json!({"command": "sql", "query": query, "limit": 200}),
        )
        .await;
        out.lines()
            .skip(2)
            .filter(|line| !line.starts_with("..."))
            .map(|line| line.split(" | ").map(str::to_owned).collect())
            .collect()
    }

    async fn number(engineer: &Engineer, sql: &str) -> f64 {
        let rows = query(engineer, sql).await;
        rows.first()
            .and_then(|row| row.first())
            .unwrap_or_else(|| panic!("no rows: {sql}"))
            .parse()
            .unwrap_or_else(|_| panic!("not a number: {rows:?} {sql}"))
    }

    #[test]
    fn a_query_can_start_with_comments() {
        assert_eq!(without_leading_comments("SELECT 1"), "SELECT 1");
        assert_eq!(
            without_leading_comments("-- a\n  /* b */\n--c\nWITH x AS (SELECT 1)"),
            "WITH x AS (SELECT 1)"
        );
        assert_eq!(without_leading_comments("-- only"), "");
    }

    #[test]
    fn the_lap_fraction_is_by_distance() {
        let conn = Connection::open_in_memory().unwrap();
        let fraction = |telemetry: &str, length: Option<f64>| {
            let telemetry = columns(&conn, &format!("500.0 AS session_time, {telemetry}"));
            lap_fraction(Some(100.0), &telemetry, Some(500.0), length, None)
        };
        let length = Some(1000.0);
        for (distance, start, length, expected) in [
            // Stopped for a minute in a box just past the line, and behind a safety car
            ("10.0", 438.0, length, 0.01),
            ("650.0", 370.0, length, 0.65),
            // The old lap's at the lap's start, and further than the lap's length
            ("995.0", 499.9, length, 0.0),
            ("1003.0", 400.0, length, 1.0),
            // Without a distance or a length, by its time
            ("NULL", 438.0, length, 0.62),
            ("10.0", 438.0, None, 0.62),
            ("10.0", 438.0, Some(0.0), 0.62),
        ] {
            let telemetry =
                format!("5 AS lap, {distance} AS lap_distance, {start:?} AS lap_start_time");
            let fraction = fraction(&telemetry, length);
            assert!(
                (fraction - expected).abs() < 1e-9,
                "{telemetry} of {length:?}: {fraction}"
            );
        }
        // On the run to the line from the grid, lap 1 is all still to do
        assert_eq!(fraction("1 AS lap, 980.0 AS lap_distance", length), 0.0);
        // A rival's row from a little before the player's is moved along to it
        let older = "499.5 AS session_time, 5 AS lap, 600.0 AS lap_distance, 50.0 AS speed";
        let older = lap_fraction(None, &columns(&conn, older), Some(500.0), length, None);
        assert!((older - 0.625).abs() < 1e-9);
    }

    #[test]
    fn a_distance_round_before_the_lap_count_is_still_the_laps_end() {
        let conn = Connection::open_in_memory().unwrap();
        // Round a 2000 m lap at 60 m/s, past the line for a moment with the count still on it
        let mut build = LapBuild::new(&partial(0.0)[0], 5, None);
        for mut sample in partial(2100.0) {
            sample.lap_distance = sample.lap_distance.map(|d| d % 2000.0);
            build.add(&sample, Some(2000.0));
        }
        let fraction = |lap: i64, distance: f64| {
            let row = format!(
                "{:?} AS session_time, {lap} AS lap, {:?} AS lap_distance, 0.0 AS lap_start_time",
                distance / 60.0,
                distance % 2000.0
            );
            let row = columns(&conn, &row);
            lap_fraction(Some(33.0), &row, None, Some(2000.0), Some(&build))
        };
        assert!((fraction(5, 1990.0) - 0.995).abs() < 1e-9);
        assert_eq!(fraction(5, 2010.0), 1.0);
        // Counted, or not going to be
        assert!((fraction(6, 2010.0) - 0.005).abs() < 1e-9);
        assert!((fraction(5, 2200.0) - 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_lap_race_counts_from_the_later_of_telemetrys_and_the_standings_lap() {
        let conn = Connection::open_in_memory().unwrap();
        let need = |standing: &str, lap: Option<i64>, frac: f64| {
            let me = columns(&conn, &format!("1 AS vehicle_id, {standing}"));
            let session = "'race' AS session_type, 30 AS max_laps";
            let sc = Scoring {
                session: Some(columns(&conn, session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                event: Vec::new(),
                rules: Vec::new(),
                cars: BTreeMap::from([(1, me.clone())]),
                player: Some(me),
            };
            let frame = lap
                .map(|lap| (1, columns(&conn, &format!("{lap} AS lap"))))
                .into_iter()
                .collect();
            let (need, _) = race_need(&sc, &frame, 1, Some(500.0), frac, Some(100.0), true);
            need.unwrap()
        };
        for (standing, lap, frac, expected) in [
            ("3 AS laps_completed", Some(4), 0.1, 26.9),
            // Past the line by telemetry and not by the standings yet, and the other way round
            ("2 AS laps_completed", Some(4), 0.1, 26.9),
            ("3 AS laps_completed", Some(3), 0.99, 27.0),
            // Without telemetry's lap, the standings'
            ("3 AS laps_completed", None, 0.1, 26.9),
            // iRacing, before the line is first crossed
            ("-1 AS laps_completed", Some(1), 0.0, 30.0),
            // A lap down, just over the line
            (
                "2 AS laps_completed, 1 AS laps_behind_leader",
                Some(4),
                0.1,
                25.9,
            ),
            // Just over the line for the last time, before the standings have it finished
            (
                "29 AS laps_completed, 'none' AS finish_status",
                Some(31),
                0.0,
                0.0,
            ),
        ] {
            let need = need(standing, lap, frac);
            assert!(
                (need - expected).abs() < 1e-9,
                "{standing}, {lap:?}: {need}"
            );
        }
    }

    #[test]
    fn a_finished_car_needs_no_more_laps() {
        let conn = Connection::open_in_memory().unwrap();
        let me = columns(
            &conn,
            "1 AS vehicle_id, 1 AS position, 30 AS laps_completed, 'finished' AS finish_status",
        );
        for session in [
            "'race' AS session_type, 31 AS max_laps",
            "'race' AS session_type, 1800.0 AS session_end_time",
        ] {
            let sc = Scoring {
                session: Some(columns(&conn, session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                event: Vec::new(),
                rules: Vec::new(),
                cars: BTreeMap::from([(1, me.clone())]),
                player: Some(me.clone()),
            };
            let (need, source) =
                race_need(&sc, &BTreeMap::new(), 1, Some(1850.0), 0.1, Some(100.0), true);
            assert_eq!((need, source.as_str()), (Some(0.0), "finished"));
        }
    }

    #[test]
    fn the_flag_having_fallen_leaves_only_the_lap_under_way() {
        let conn = Connection::open_in_memory().unwrap();
        let session = row(
            &conn,
            "SELECT 1000.0 AS session_end_time, 'race' AS session_type, 1007.0 AS session_time",
            [],
        )
        .unwrap()
        .unwrap();
        let leader = row(
            &conn,
            "SELECT 2 AS vehicle_id, 1 AS position, 100.0 AS last_lap_time",
            [],
        )
        .unwrap()
        .unwrap();
        let me = row(&conn, "SELECT 1 AS vehicle_id, 2 AS position", [])
            .unwrap()
            .unwrap();
        let sc = Scoring {
            session: Some(session),
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::from([(1, me.clone()), (2, leader)]),
            player: Some(me),
            event: Vec::new(),
            rules: Vec::new(),
        };
        let at = |start: f64| {
            let sql = format!("SELECT {start} AS lap_start_time");
            BTreeMap::from([(2, row(&conn, &sql, []).unwrap().unwrap())])
        };
        // The leader crossed the line at 1005, after the clock ran out at 1000
        let (need, _) = race_need(&sc, &at(1005.0), 1, Some(1007.0), 0.92, Some(100.0), true);
        assert!((need.unwrap() - 0.08).abs() < 1e-9, "{need:?}");
        // Before the clock's end, that lap's end is the flag: one more for us after this one
        let (need, _) = race_need(&sc, &at(960.0), 1, Some(1007.0), 0.92, Some(100.0), true);
        assert!((need.unwrap() - 1.08).abs() < 1e-9, "{need:?}");
    }

    #[test]
    fn before_the_green_the_race_is_all_to_come() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO forecast (generation, session_time, session_type, session_fraction) \
             VALUES (1, 0.0, 'race', 0.5)",
        )
        .unwrap();
        let me = columns(&conn, "1 AS vehicle_id, 1 AS position");
        // Laps of 100 s needed, and the minutes to the forecast halfway through, at 100 s
        let at = |phase: &str, end: &str| {
            let session = format!(
                "'race' AS session_type, '{phase}' AS phase, 60.0 AS session_time, \
                 6000.0 AS time_remaining, {end} AS session_end_time, 1 AS extra_lap"
            );
            let sc = Scoring {
                session: Some(columns(&conn, &session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                event: Vec::new(),
                rules: Vec::new(),
                cars: BTreeMap::from([(1, me.clone())]),
                player: Some(me.clone()),
            };
            let frame = BTreeMap::from([(1, columns(&conn, "100.0 AS lap_start_time"))]);
            let (need, _) = race_need(&sc, &frame, 1, Some(100.0), 0.0, Some(100.0), true);
            conn.execute_batch("DELETE FROM forecast_now").unwrap();
            write_forecast(&conn, &sc, Some(100.0)).unwrap();
            let point = row(&conn, "SELECT * FROM forecast_now", [])
                .unwrap()
                .unwrap();
            (need, point.f("minutes_from_now"))
        };
        // LMU's end time is the formation lap's, before this lap's start. The extra lap follows
        // the clock's 60
        assert_eq!(at("formation_lap", "93.0"), (Some(61.0), None));
        assert_eq!(at("formation_lap", "NULL"), (Some(61.0), None));
        // The race's once it's under way
        assert_eq!(at("green", "6100.0"), (Some(61.0), Some(2950.0 / 60.0)));
    }

    #[test]
    fn an_overdue_leader_still_brings_the_flag_at_the_end_of_their_lap() {
        let conn = Connection::open_in_memory().unwrap();
        // Laps needed, 0.91 into a 100 s lap, with the leader on one since `start` after a 100 s one
        let need = |session: &str, start: f64, now: f64| {
            let me = columns(&conn, "1 AS vehicle_id, 2 AS position");
            let leader = columns(
                &conn,
                "2 AS vehicle_id, 1 AS position, 100.0 AS last_lap_time",
            );
            let sc = Scoring {
                session: Some(columns(&conn, session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                cars: BTreeMap::from([(1, me.clone()), (2, leader)]),
                player: Some(me),
                event: Vec::new(),
                rules: Vec::new(),
            };
            let frame =
                BTreeMap::from([(2, columns(&conn, &format!("{start:?} AS lap_start_time")))]);
            let (need, _) = race_need(&sc, &frame, 1, Some(now), 0.91, Some(100.0), true);
            need.unwrap()
        };
        let ends_at_1800 = "'race' AS session_type, 1800.0 AS session_end_time";
        let run_out = "'race' AS session_type, 0.0 AS time_remaining, 1806.0 AS session_time";
        for (session, start, now, expected) in [
            // The clock ran out during their lap: due at 1805, a second ago
            (ends_at_1800, 1705.0, 1806.0, 0.09),
            // Due before the clock ran out, but they didn't make it
            (ends_at_1800, 1605.0, 1806.0, 0.09),
            // Not known when the clock ran out
            (run_out, 1705.0, 1806.0, 0.09),
            // Not due yet
            (ends_at_1800, 1720.0, 1806.0, 1.09),
            // Overdue with the clock still running, another lap may well follow
            (ends_at_1800, 1660.0, 1790.0, 1.09),
        ] {
            let need = need(session, start, now);
            assert!(
                (need - expected).abs() < 1e-9,
                "{session}, {start} to {now}: {need}"
            );
        }
    }

    #[test]
    fn a_slow_last_lap_isnt_the_leaders_pace() {
        let conn = Connection::open_in_memory().unwrap();
        // Laps needed `frac` into one at 1765, with the clock ending at 1800 and the leader on a lap
        // since `start`
        let need = |leader: &str, best: f64, avg: f64, start: f64, frac: f64| {
            let me = columns(
                &conn,
                &format!("1 AS vehicle_id, 2 AS position, {best:?} AS best_lap_time"),
            );
            let leader = columns(&conn, &format!("2 AS vehicle_id, 1 AS position, {leader}"));
            let session = "'race' AS session_type, 1800.0 AS session_end_time";
            let sc = Scoring {
                session: Some(columns(&conn, session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                event: Vec::new(),
                rules: Vec::new(),
                cars: BTreeMap::from([(1, me.clone()), (2, leader)]),
                player: Some(me),
            };
            let frame = BTreeMap::from([(
                2,
                columns(&conn, &format!("{start:?} AS lap_start_time")),
            )]);
            let (need, _) = race_need(&sc, &frame, 1, Some(1765.0), frac, Some(avg), true);
            need.unwrap()
        };
        let stopped = "160.0 AS last_lap_time, 100.0 AS best_lap_time";
        let rain = "125.0 AS last_lap_time, 100.0 AS best_lap_time";
        for (leader, best, avg, start, frac, expected) in [
            // The flag's due at 1805 all the same
            (stopped, 100.0, 100.0, 1705.0, 0.5, 0.5),
            // Nor with a spin among this car's laps: due at 1818
            (stopped, 100.0, 113.0, 1705.0, 0.5, 0.5),
            // Everyone's that slow: due at 1830, not at 1805
            (rain, 100.0, 125.0, 1705.0, 0.5, 1.5),
            // A stop in the rain: due at 1830, not at 1890
            (
                "185.0 AS last_lap_time, 100.0 AS best_lap_time",
                100.0,
                125.0,
                1705.0,
                0.4,
                0.6,
            ),
            // The first laps of rain: due at 1800, not at 1890
            (rain, 100.0, 110.0, 1690.0, 0.52, 0.48),
            // Without a best lap of the leader's, the last is all there is: due at 1865
            ("160.0 AS last_lap_time", 100.0, 101.0, 1705.0, 0.5, 1.5),
            // Nor any lap: at this car's pace
            ("NULL AS last_lap_time", 100.0, 101.0, 1705.0, 0.5, 0.5),
        ] {
            let need = need(leader, best, avg, start, frac);
            assert!(
                (need - expected).abs() < 1e-9,
                "{leader}, {best}, {avg}, {start}, {frac}: {need}"
            );
        }
    }

    #[test]
    fn the_next_crossing_is_by_the_laps_time_unless_its_not_an_ordinary_lap() {
        let conn = Connection::open_in_memory().unwrap();
        // Leading, on a lap since 1000, with laps of 100 s before the clock ends
        let need = |clock_end: f64, now: f64, frac: f64| {
            let me = columns(&conn, "1 AS vehicle_id, 1 AS position");
            let session =
                format!("'race' AS session_type, {clock_end:?} AS session_end_time, 0 AS extra_lap");
            let sc = Scoring {
                session: Some(columns(&conn, &session)),
                yellow_sectors: Vec::new(),
                sector_yellows: false,
                event: Vec::new(),
                rules: Vec::new(),
                cars: BTreeMap::from([(1, me.clone())]),
                player: Some(me),
            };
            let frame = BTreeMap::from([(1, columns(&conn, "5 AS lap, 1000.0 AS lap_start_time"))]);
            let (need, _) = race_need(&sc, &frame, 1, Some(now), frac, Some(100.0), true);
            need.unwrap()
        };
        for (clock_end, now, frac, expected) in [
            // Over the line 1 s before the clock runs out, or after, with 2% less or more of the
            // distance done than of the time
            (1101.0, 1070.0, 0.68, 1.32),
            (1099.0, 1030.0, 0.32, 0.68),
            // Behind a safety car, 35 s from the line
            (1150.0, 1130.0, 0.65, 0.35),
        ] {
            let need = need(clock_end, now, frac);
            assert!((need - expected).abs() < 1e-9, "{clock_end}, {now}: {need}");
        }
    }

    #[test]
    fn an_extra_lap_puts_the_flag_a_lap_later() {
        let conn = Connection::open_in_memory().unwrap();
        // Laps needed half into a 100 s lap, with and without an extra lap after the clock runs
        // out at 1800
        let need = |cars: &[&str], starts: &[(i64, f64)], now: f64| {
            let cars = cars
                .iter()
                .map(|car| columns(&conn, &format!("{car}, 100.0 AS last_lap_time")))
                .map(|car| (car.i("vehicle_id").unwrap(), car))
                .collect::<BTreeMap<_, _>>();
            let frame = starts
                .iter()
                .map(|(id, start)| (*id, columns(&conn, &format!("{start:?} AS lap_start_time"))))
                .collect();
            [1, 0].map(|extra_lap| {
                let session = format!(
                    "'race' AS session_type, 1800.0 AS session_end_time, {extra_lap} AS extra_lap"
                );
                let sc = Scoring {
                    session: Some(columns(&conn, &session)),
                    yellow_sectors: Vec::new(),
                    sector_yellows: false,
                    player: cars.get(&1).cloned(),
                    cars: cars.clone(),
                    event: Vec::new(),
                    rules: Vec::new(),
                };
                let (need, source) = race_need(&sc, &frame, 1, Some(now), 0.5, Some(100.0), true);
                assert_eq!(source.contains("extra lap"), extra_lap == 1, "{source}");
                need.unwrap()
            })
        };
        let leading = ["1 AS vehicle_id, 1 AS position"];
        let behind = [
            "1 AS vehicle_id, 2 AS position",
            "2 AS vehicle_id, 1 AS position, 'none' AS finish_status",
        ];
        let finished = [
            "1 AS vehicle_id, 2 AS position",
            "2 AS vehicle_id, 1 AS position, 'finished' AS finish_status",
        ];
        for (cars, starts, now, expected) in [
            // Leading: before the clock's last lap, as it's run out on this one, on the extra lap
            (&leading[..], &[(1, 1520.0)][..], 1570.0, [3.5, 2.5]),
            (&leading, &[(1, 1760.0)], 1810.0, [1.5, 0.5]),
            (&leading, &[(1, 1860.0)], 1910.0, [0.5, 0.5]),
            // Without the lap's start, it may not be the extra lap yet
            (&leading, &[], 1910.0, [1.5, 0.5]),
            // The same behind the leader
            (&behind, &[(1, 1520.0), (2, 1510.0)], 1570.0, [3.5, 2.5]),
            (&behind, &[(1, 1760.0), (2, 1750.0)], 1810.0, [1.5, 0.5]),
            (&behind, &[(1, 1860.0), (2, 1850.0)], 1910.0, [0.5, 0.5]),
            (&behind, &[], 1810.0, [1.5, 0.5]),
            // The leader's extra lap began during this one, and ends during the next
            (&behind, &[(1, 1760.0), (2, 1805.0)], 1810.0, [1.5, 0.5]),
            // The leader's overdue on the extra lap
            (&behind, &[(1, 1925.0), (2, 1805.0)], 1975.0, [0.5, 0.5]),
            // The flag has fallen
            (&finished, &[(1, 1910.0), (2, 1950.0)], 1960.0, [0.5, 0.5]),
        ] {
            let need = need(cars, starts, now);
            assert!(
                need.iter().zip(expected).all(|(n, e)| (n - e).abs() < 1e-9),
                "{cars:?}, {starts:?} at {now}: {need:?}, not {expected:?}"
            );
        }
    }

    #[test]
    fn a_lead_change_after_the_clock_ran_out_hasnt_brought_the_flag() {
        let conn = Connection::open_in_memory().unwrap();
        // Laps needed half into a 100 s lap at 1850, with and without an extra lap after the clock
        // ran out at 1800. Each car's vehicle, position, laps completed and lap start by the
        // standings, and by telemetry
        type Car = (i64, i64, (i64, f64), Option<(i64, f64)>);
        let need = |cars: &[Car]| {
            let standings = cars
                .iter()
                .map(|(id, position, (laps, start), _)| {
                    let car = format!(
                        "{id} AS vehicle_id, {position} AS position, 100.0 AS last_lap_time, \
                         {laps} AS laps_completed, {start:?} AS lap_start_time"
                    );
                    (*id, columns(&conn, &car))
                })
                .collect::<BTreeMap<_, _>>();
            let frame = cars
                .iter()
                .filter_map(|(id, .., telemetry)| {
                    let (lap, start) = (*telemetry)?;
                    let car = format!("{lap} AS lap, {start:?} AS lap_start_time");
                    Some((*id, columns(&conn, &car)))
                })
                .collect::<BTreeMap<_, _>>();
            [1, 0].map(|extra_lap| {
                let session = format!(
                    "'race' AS session_type, 1800.0 AS session_end_time, {extra_lap} AS extra_lap"
                );
                let sc = Scoring {
                    session: Some(columns(&conn, &session)),
                    yellow_sectors: Vec::new(),
                    sector_yellows: false,
                    event: Vec::new(),
                    rules: Vec::new(),
                    player: standings.get(&1).cloned(),
                    cars: standings.clone(),
                };
                let (need, _) = race_need(&sc, &frame, 1, Some(1850.0), 0.5, Some(100.0), true);
                need.unwrap()
            })
        };
        // Leading, past the car that led over the line before the clock ran out
        let leading = (1, 1, (18, 1800.4), Some((19, 1800.4)));
        // A lap down, due at the line before the leader
        let lapped = (1, 3, (17, 1750.0), Some((18, 1750.0)));
        let leader = (2, 1, (18, 1802.0), Some((19, 1802.0)));
        let led = (3, 2, (18, 1799.8), Some((19, 1799.8)));
        for (cars, expected) in [
            ([leading, led].as_slice(), [1.5, 0.5]),
            (&[lapped, leader, led], [2.5, 1.5]),
            // A car that left before the leader led over the line keeps its last standings
            (&[lapped, leader, (3, 2, (18, 1785.0), None)], [1.5, 0.5]),
            (&[leading, (3, 2, (18, 1785.0), None)], [0.5, 0.5]),
            // The standings don't have the two over the line yet
            (
                &[
                    lapped,
                    (2, 1, (17, 1701.0), Some((19, 1802.0))),
                    (3, 2, (17, 1700.0), Some((19, 1799.8))),
                ],
                [2.5, 1.5],
            ),
            // Every car on the leader's lap started it with the clock run out
            (
                &[leading, (3, 2, (18, 1800.2), Some((19, 1800.2)))],
                [0.5, 0.5],
            ),
            (
                &[lapped, leader, (3, 2, (18, 1800.2), Some((19, 1800.2)))],
                [1.5, 0.5],
            ),
            (&[lapped, leader], [1.5, 0.5]),
        ] {
            let need = need(cars);
            assert!(
                need.iter().zip(expected).all(|(n, e)| (n - e).abs() < 1e-9),
                "{cars:?}: {need:?}, not {expected:?}"
            );
        }
    }

    /// One row of the given columns, as `SELECT ... AS ...` reads them.
    fn columns(conn: &Connection, columns: &str) -> Row {
        row(conn, &format!("SELECT {columns}"), [])
            .unwrap()
            .unwrap()
    }

    fn session(conn: &Connection, kind: &str) -> Row {
        columns(
            conn,
            &format!("'{kind}' AS session_type, 1000.0 AS track_length, 1 AS same_leader"),
        )
    }

    /// Standings: class, position, laps and time behind the leader, last and best laps.
    fn standing(
        conn: &Connection,
        class: &str,
        position: i64,
        behind: (Option<i64>, Option<f64>),
        last: Option<f64>,
        best: Option<f64>,
    ) -> Row {
        let sql = |v: Option<String>| v.unwrap_or_else(|| "NULL".into());
        columns(
            conn,
            &format!(
                "500.0 AS session_time, '{class}' AS vehicle_class, {position} AS position, {} AS laps_behind_leader, \
                 {} AS time_behind_leader, {} AS last_lap_time, {} AS best_lap_time, 0 AS in_garage",
                sql(behind.0.map(|v| v.to_string())),
                sql(behind.1.map(|v| format!("{v:?}"))),
                sql(last.map(|v| format!("{v:?}"))),
                sql(best.map(|v| format!("{v:?}"))),
            ),
        )
    }

    /// Telemetry at session time 500, `distance` metres into lap `lap` of a 100 s lap, at 50 m/s.
    fn on_lap(conn: &Connection, lap: i64, distance: f64) -> Row {
        let start = 500.0 - distance / 10.0;
        columns(
            conn,
            &format!(
                "500.0 AS session_time, {lap} AS lap, {distance:?} AS lap_distance, \
                 {start:?} AS lap_start_time, 50.0 AS speed"
            ),
        )
    }

    fn close(a: Option<f64>, b: f64) -> bool {
        a.is_some_and(|a| (a - b).abs() < 1e-9)
    }

    #[test]
    fn gaps_to_the_player_are_signed_from_the_players_side() {
        let conn = Connection::open_in_memory().unwrap();
        let race = session(&conn, "race");
        let now = Some(500.0);
        // The player, a GT3 two laps down on the overall leader, 900 m into lap 11
        let me = standing(
            &conn,
            "GT3",
            9,
            (Some(2), Some(40.0)),
            Some(100.0),
            Some(99.0),
        );
        let my_lap = on_lap(&conn, 11, 900.0);

        // The class car ahead, three places ahead overall and 175 m up the road over the line.
        // Its own gap to its place ahead says nothing of the player's
        let ahead = standing(&conn, "GT3", 6, (Some(2), Some(22.5)), Some(100.5), None);
        let ahead_lap = on_lap(&conn, 12, 75.0);
        let to = estimated(&race, (&me, &my_lap), (&ahead, &ahead_lap), now);
        assert!(close(to.race_gap, 17.5), "{to:?}");
        assert_eq!(to.race_laps, Some(0));
        // 0.175 laps at the player's (the follower's) 100 s
        assert!(close(to.track_gap, 17.5), "{to:?}");

        // A Hypercar behind on track, 200 m back, though it's laps ahead in the race: on track the
        // gap is at its own 80 s pace, never the GT3's
        let fast = standing(
            &conn,
            "Hypercar",
            2,
            (Some(0), Some(5.0)),
            Some(80.0),
            Some(79.5),
        );
        let fast_lap = on_lap(&conn, 13, 700.0);
        let to = estimated(&race, (&me, &my_lap), (&fast, &fast_lap), now);
        // A different number of laps down: no time, rather than a wrong one
        assert_eq!(to.race_gap, None);
        // 13.7 - 11.9 laps of race distance: a whole lap ahead
        assert_eq!(to.race_laps, Some(1));
        assert!(close(to.track_gap, -0.2 * 80.0), "{to:?}");

        // A car the player has lapped, just behind on track
        let lapped = standing(
            &conn,
            "GT3",
            20,
            (Some(4), Some(30.0)),
            Some(110.0),
            Some(108.0),
        );
        let lapped_lap = on_lap(&conn, 9, 850.0);
        let to = estimated(&race, (&me, &my_lap), (&lapped, &lapped_lap), now);
        assert_eq!(to.race_gap, None);
        assert_eq!(to.race_laps, Some(-2));
        assert!(close(to.track_gap, -0.05 * 110.0), "{to:?}");

        // Behind in the race, the same laps down
        let behind = standing(&conn, "GT3", 10, (Some(2), Some(51.0)), Some(101.0), None);
        let behind_lap = on_lap(&conn, 11, 790.0);
        let to = estimated(&race, (&me, &my_lap), (&behind, &behind_lap), now);
        assert!(close(to.race_gap, -11.0), "{to:?}");
        assert_eq!(to.race_laps, Some(0));
        assert!(close(to.track_gap, -0.11 * 101.0), "{to:?}");

        // The player's own row
        assert_eq!(
            ToPlayer::me(&race),
            ToPlayer {
                race_gap: Some(0.0),
                race_laps: Some(0),
                track_gap: Some(0.0)
            }
        );
    }

    #[test]
    fn outside_a_race_there_is_only_the_gap_on_track() {
        let conn = Connection::open_in_memory().unwrap();
        let practice = session(&conn, "practice");
        let me = standing(&conn, "GT3", 3, (Some(0), Some(2.0)), Some(100.0), None);
        let car = standing(&conn, "GT3", 1, (Some(0), Some(0.0)), Some(98.0), None);
        let to = estimated(
            &practice,
            (&me, &on_lap(&conn, 5, 100.0)),
            (&car, &on_lap(&conn, 10, 400.0)),
            Some(500.0),
        );
        assert_eq!(to.race_gap, None);
        assert_eq!(to.race_laps, None);
        assert!(close(to.track_gap, 30.0), "{to:?}");
        assert_eq!(
            ToPlayer::me(&practice),
            ToPlayer {
                race_gap: None,
                race_laps: None,
                track_gap: Some(0.0)
            }
        );
    }

    #[test]
    fn gaps_to_the_player_are_null_when_not_known() {
        let conn = Connection::open_in_memory().unwrap();
        let race = session(&conn, "race");
        let now = Some(500.0);
        let me = standing(&conn, "GT3", 5, (Some(0), Some(20.0)), Some(100.0), None);
        let my_lap = on_lap(&conn, 4, 500.0);
        let unknown = ToPlayer {
            race_gap: None,
            race_laps: None,
            track_gap: None,
        };

        // No standings, no telemetry
        let empty = columns(&conn, "NULL AS unknown");
        assert_eq!(
            estimated(&race, (&me, &my_lap), (&empty, &empty), now),
            unknown
        );
        // No time behind the leader, or no laps behind it
        let lap = on_lap(&conn, 4, 600.0);
        for behind in [(Some(0), None), (None, Some(10.0))] {
            let car = standing(&conn, "GT3", 4, behind, Some(100.0), None);
            let to = estimated(&race, (&me, &my_lap), (&car, &lap), now);
            assert_eq!(to.race_gap, None, "{behind:?}");
            assert!(to.track_gap.is_some());
        }
        // A zero that isn't the leader's is a time not given yet
        let car = standing(&conn, "GT3", 4, (Some(0), Some(0.0)), Some(100.0), None);
        assert_eq!(
            estimated(&race, (&me, &my_lap), (&car, &lap), now).race_gap,
            None
        );
        // The leader's zero is real
        let leader = standing(&conn, "GT3", 1, (Some(0), Some(0.0)), Some(100.0), None);
        let to = estimated(&race, (&me, &my_lap), (&leader, &lap), now);
        assert!(close(to.race_gap, 20.0), "{to:?}");

        // No lap times for either, or only another class's
        let car = standing(&conn, "GT3", 4, (Some(0), Some(10.0)), None, None);
        let slow = standing(&conn, "GT3", 5, (Some(0), Some(20.0)), None, None);
        assert_eq!(
            estimated(&race, (&slow, &my_lap), (&car, &lap), now).track_gap,
            None
        );
        let other = standing(
            &conn,
            "Hypercar",
            4,
            (Some(0), Some(10.0)),
            Some(80.0),
            None,
        );
        assert_eq!(
            estimated(&race, (&slow, &my_lap), (&other, &lap), now).track_gap,
            None
        );
        // The same class's will do
        assert!(close(
            estimated(
                &race,
                (&slow, &my_lap),
                (
                    &standing(&conn, "GT3", 4, (Some(0), Some(10.0)), Some(90.0), None),
                    &lap
                ),
                now
            )
            .track_gap,
            9.0
        ));

        // No track length
        let lengthless = columns(&conn, "'race' AS session_type, 1 AS same_leader");
        let car = standing(&conn, "GT3", 4, (Some(0), Some(10.0)), Some(100.0), None);
        let to = estimated(&lengthless, (&me, &my_lap), (&car, &lap), now);
        assert!(close(to.race_gap, 10.0));
        assert_eq!((to.race_laps, to.track_gap), (None, None));

        // In its garage
        let garaged = columns(
            &conn,
            "'GT3' AS vehicle_class, 4 AS position, 100.0 AS last_lap_time, 1 AS in_garage",
        );
        assert_eq!(
            estimated(&race, (&me, &my_lap), (&garaged, &lap), now).track_gap,
            None
        );
    }

    #[test]
    fn a_rivals_row_is_moved_to_the_players_time() {
        let conn = Connection::open_in_memory().unwrap();
        let race = session(&conn, "race");
        let me = standing(&conn, "GT3", 2, (Some(0), Some(1.0)), Some(100.0), None);
        let my_lap = on_lap(&conn, 4, 500.0);
        let car = standing(&conn, "GT3", 1, (Some(0), Some(0.0)), Some(100.0), None);
        // Half a second old at 50 m/s: 25 m further on by now
        let old = columns(
            &conn,
            "499.5 AS session_time, 4 AS lap, 575.0 AS lap_distance, 400.0 AS lap_start_time, \
             50.0 AS speed",
        );
        let to = estimated(&race, (&me, &my_lap), (&car, &old), Some(500.0));
        assert!(close(to.track_gap, 10.0), "{to:?}");
        // Just over the line, still with the old lap's distance: at the line, not a lap further on
        let crossed = columns(
            &conn,
            "500.0 AS session_time, 5 AS lap, 995.0 AS lap_distance, 499.7 AS lap_start_time, \
             0.0 AS speed",
        );
        let to = estimated(&race, (&me, &my_lap), (&car, &crossed), Some(500.0));
        assert_eq!(to.race_laps, Some(0));
        assert!(close(to.track_gap, 50.0), "{to:?}");
    }

    #[test]
    fn standings_rows_are_known_by_the_leader_they_were_written_under() {
        let conn = Connection::open_in_memory().unwrap();
        let standing = |id: i64, vehicle: i64, position: i64| {
            columns(
                &conn,
                &format!("{id} AS id, {vehicle} AS vehicle_id, {position} AS position"),
            )
        };
        let mut leaders = Leaders::default();
        let (lead, me, them) = (standing(1, 9, 1), standing(2, 1, 5), standing(3, 2, 4));
        for r in [&lead, &me, &them] {
            leaders.read(r);
        }
        assert!(leaders.same(&me, &them));
        // The lead changes, their next row comes, and the lead goes back: the player's row and
        // theirs are under different leaders, though the first leader leads again
        let (taken, theirs_later, back) = (standing(4, 7, 1), standing(5, 2, 4), standing(6, 9, 1));
        for r in [&taken, &theirs_later, &back] {
            leaders.read(r);
        }
        assert!(!leaders.same(&me, &theirs_later));
        // A row the stream hasn't read as a car's last, or a car it hasn't read, isn't known
        assert!(!leaders.same(&me, &them));
        assert!(!leaders.same(&me, &standing(99, 3, 6)));
        // The player's next row is under the leader since, not theirs
        let mine_later = standing(7, 1, 5);
        leaders.read(&mine_later);
        assert!(!leaders.same(&mine_later, &theirs_later));
        assert!(leaders.same(&mine_later, &back));

        // A new leader's row after others of its update: those are against it too
        let at = |id: i64, vehicle: i64, position: i64, t: f64| {
            columns(
                &conn,
                &format!(
                    "{id} AS id, {vehicle} AS vehicle_id, {position} AS position, \
                     {t:?} AS session_time"
                ),
            )
        };
        let mut leaders = Leaders::default();
        let (me, them) = (at(2, 1, 5, 100.0), at(3, 3, 4, 100.0));
        for r in [&at(1, 9, 1, 100.0), &me, &them] {
            leaders.read(r);
        }
        assert!(leaders.same(&me, &them));
        let (theirs_later, new_leader) = (at(4, 3, 4, 102.0), at(5, 8, 1, 102.0));
        for r in [&theirs_later, &new_leader] {
            leaders.read(r);
        }
        assert!(!leaders.same(&me, &theirs_later));
        assert!(leaders.same(&theirs_later, &new_leader));

        // Before any leader's been seen, no two rows are known to be under the same one
        let mut leaders = Leaders::default();
        let (me, them) = (at(1, 1, 5, 100.0), at(2, 3, 4, 100.0));
        for r in [&me, &them] {
            leaders.read(r);
        }
        assert!(!leaders.same(&me, &them));
    }

    #[test]
    fn a_slow_last_lap_isnt_the_pace() {
        let conn = Connection::open_in_memory().unwrap();
        let pace = |last: Option<f64>, best: Option<f64>| {
            lap_pace(&standing(&conn, "GT3", 1, (None, None), last, best))
        };
        assert_eq!(pace(Some(102.0), Some(100.0)), Some(102.0));
        // A stop
        assert_eq!(pace(Some(130.0), Some(100.0)), Some(100.0));
        assert_eq!(pace(None, Some(100.0)), Some(100.0));
        assert_eq!(pace(Some(-1.0), None), None);
        let estimate = columns(&conn, "95.0 AS estimated_lap_time");
        assert_eq!(lap_pace(&estimate), Some(95.0));
    }

    /// The gaps with no trail for either car: estimated on track.
    fn estimated(session: &Row, me: (&Row, &Row), car: (&Row, &Row), now: Option<f64>) -> ToPlayer {
        ToPlayer::new(session, (me.0, me.1, None), (car.0, car.1, None), now)
    }

    /// A trail of `rows` without their speeds.
    fn unclocked(rows: std::collections::VecDeque<(f64, f64)>) -> Trail {
        Trail(
            rows.into_iter()
                .map(|(t, d)| TrailPoint {
                    t,
                    d,
                    in_pit: false,
                })
                .collect(),
            true,
        )
    }

    /// A car's trail, driving at `speed` m/s round a 1000 m lap from session time `from` to `to`,
    /// a row every half second, `0` m at `from`.
    fn trail_at(speed: f64, from: f64, to: f64) -> Trail {
        let steps = ((to - from) / 0.5).round() as usize;
        unclocked(
            (0..=steps)
                .map(|i| {
                    let t = from + i as f64 * 0.5;
                    (t, ((t - from) * speed).rem_euclid(1000.0))
                })
                .collect(),
        )
    }

    #[test]
    fn a_trail_says_when_the_car_was_at_a_spot() {
        // 10 m/s from 400 s: 900 m at 490 s
        let trail = trail_at(10.0, 400.0, 490.0);
        assert!(close(trail.since_at(490.0, 900.0, 850.0, 1000.0), 5.0));
        // Between two rows
        assert!(close(trail.since_at(490.0, 900.0, 852.5, 1000.0), 4.75));
        // Where it is now, moved along past its last row
        assert!(close(trail.since_at(490.4, 904.0, 902.0, 1000.0), 0.2));
        // Across the line: 100 m into its next lap at 510 s, at 950 m on its last at 495 s
        let trail = trail_at(10.0, 400.0, 510.0);
        assert!(close(trail.since_at(510.0, 100.0, 950.0, 1000.0), 15.0));
        // A spot it hasn't been at since its trail began
        let short = trail_at(10.0, 400.0, 420.0);
        assert_eq!(short.since_at(420.0, 200.0, 500.0, 1000.0), None);
        // A hole in its rows where it passed: not a lap earlier instead
        let mut holed = trail_at(10.0, 300.0, 510.0);
        holed.0.retain(|p| !(490.0..=500.0).contains(&p.t));
        assert_eq!(holed.since_at(510.0, 100.0, 950.0, 1000.0), None);
        // Its distance jittering back passes nothing, not the rest of the lap
        let jitter = unclocked([(100.0, 500.0), (100.5, 499.0), (101.0, 505.0)].into());
        assert_eq!(jitter.since_at(101.0, 505.0, 200.0, 1000.0), None);
        assert!(close(jitter.since_at(101.0, 505.0, 502.0, 1000.0), 0.25));
        // Rows newer than the player's say nothing of before now: never a pass still to come
        let newer = unclocked([(499.5, 495.0), (500.0, 500.0), (500.5, 510.0)].into());
        assert!(close(newer.since_at(500.0, 505.0, 504.0, 1000.0), 0.05));
        // A trail running on far past now is another session's: none of it counts
        let other_session = trail_at(10.0, 0.0, 3600.0);
        assert_eq!(other_session.since_at(30.0, 300.0, 250.0, 1000.0), None);
        // Towed 300 m on in a second: it never drove through 900 m
        let towed = unclocked([(499.0, 800.0), (500.0, 100.0), (501.0, 110.0)].into());
        assert_eq!(towed.since_at(501.0, 110.0, 900.0, 1000.0), None);
        // Stopped on the way (its speed not reported): how long ago it was there before says how
        // long it stopped, not how far ahead it is
        let paused = unclocked(
            [(495.0, 200.0), (497.5, 250.0), (500.0, 300.0)]
                .into_iter()
                .chain((1..=350).map(|i| (500.0 + f64::from(i) / 10.0, 300.0)))
                .chain([(537.5, 350.0), (540.0, 400.0)])
                .collect(),
        );
        assert_eq!(paused.since_at(540.0, 400.0, 250.0, 1000.0), None);
        assert!(close(paused.since_at(540.0, 400.0, 375.0, 1000.0), 1.25));
        // Nor does its distance jittering back and forth while stopped hide the stop
        let jittering = unclocked(
            [(497.5, 250.0), (500.0, 300.0)]
                .into_iter()
                .chain((1..=280).map(|i| (500.0 + f64::from(i) / 8.0, 300.0 + f64::from(i % 2))))
                .chain([(537.5, 350.0), (540.0, 400.0)])
                .collect(),
        );
        assert_eq!(jittering.since_at(540.0, 400.0, 250.0, 1000.0), None);
        // Nor does a short stop hide between seconds counted from now: a row every 0.125 s at
        // 20 m/s, stopped from 1.5 to 2.75 s
        let short_stop = unclocked(
            (0..=24)
                .map(|i| {
                    let t = f64::from(i) * 0.125;
                    (t, 20.0 * (t.min(1.5) + (t - 2.75).max(0.0)))
                })
                .collect(),
        );
        assert_eq!(short_stop.since_at(3.125, 37.5, 10.0, 1000.0), None);
        assert!(close(short_stop.since_at(3.125, 37.5, 35.0, 1000.0), 0.125));
        // Steps each short enough for a correction but faster than any car together: 320 m/s
        let racing_off = unclocked(
            (0..=8)
                .map(|i| (f64::from(i) * 0.125, f64::from(i) * 40.0))
                .collect(),
        );
        assert_eq!(racing_off.since_at(1.0, 320.0, 0.0, 1000.0), None);
        // Nor slower for longer, each second within a correction of what a car drives: 190 m/s
        let towed_along = unclocked(
            (0..=16)
                .map(|i| (f64::from(i) * 0.125, f64::from(i) * 0.125 * 190.0))
                .collect(),
        );
        assert_eq!(towed_along.since_at(2.0, 380.0, 0.0, 1000.0), None);
        // An estimated distance put back and then on again, at 20 m/s: with its speed on every
        // row it wasn't stopped. Without, it's slower than a moving car for a second, and no
        // time's known rather than a wrong one
        let rows = (0..=64)
            .map(|i| {
                let t = f64::from(i) * 0.125;
                (t, if i == 52 { 490.0 } else { 400.0 + 20.0 * t })
            })
            .collect::<std::collections::VecDeque<_>>();
        let clocked = Trail(
            rows.iter()
                .map(|&(t, d)| TrailPoint {
                    t,
                    d,
                    in_pit: false,
                })
                .collect(),
            false,
        );
        assert!(close(clocked.since_at(8.125, 562.5, 450.0, 1000.0), 5.625));
        assert_eq!(unclocked(rows).since_at(8.125, 562.5, 450.0, 1000.0), None);
        // A speed isn't a direction: past 100 m at 20 m/s, then backwards at 8 m/s for 10 s, it's
        // 20 m up the road, not 15 s
        let reversed = Trail(
            (0..=200)
                .map(|i| {
                    let t = f64::from(i) * 0.1;
                    TrailPoint {
                        t,
                        d: 20.0 * t.min(10.0) - 8.0 * (t - 10.0).max(0.0),
                        in_pit: false,
                    }
                })
                .collect(),
            false,
        );
        assert_eq!(reversed.since_at(20.0, 120.0, 100.0, 1000.0), None);
        // Nor that it's going anywhere: its distance stalled from 5 to 35 s at 40 m/s either side
        let stalled = Trail(
            (0..=80)
                .map(|i| {
                    let t = f64::from(i) * 0.5;
                    TrailPoint {
                        t,
                        d: 40.0 * (t.min(5.0) + (t - 35.0).max(0.0)),
                        in_pit: false,
                    }
                })
                .collect(),
            false,
        );
        assert_eq!(stalled.since_at(40.0, 400.0, 150.0, 1000.0), None);
        assert!(close(stalled.since_at(40.0, 400.0, 350.0, 1000.0), 1.25));
        // One row's short step, as an estimated distance put right, isn't a stop
        let corrected = unclocked(
            [
                (100.0, 500.0),
                (100.1, 505.0),
                (100.2, 505.2),
                (100.3, 510.0),
            ]
            .into(),
        );
        assert!(close(corrected.since_at(100.3, 510.0, 501.0, 1000.0), 0.28));
        // Nor is the long step after it, at 90 m/s, a tow
        let flat_out = unclocked(
            [
                (100.0, 500.0),
                (100.1, 509.0),
                (100.2, 509.2),
                (100.3, 527.0),
            ]
            .into(),
        );
        assert!(close(
            flat_out.since_at(100.3, 527.0, 505.0, 1000.0),
            0.3 - 0.1 * 5.0 / 9.0
        ));
        // Reset 100 m back: where it was before isn't where it drove to here
        let reset = unclocked(
            [
                (498.0, 640.0),
                (499.0, 800.0),
                (500.0, 700.0),
                (501.0, 710.0),
            ]
            .into(),
        );
        assert_eq!(reset.since_at(501.0, 710.0, 650.0, 1000.0), None);
    }

    #[test]
    fn pit_entry_is_where_the_player_drove_into_the_pit_lane() {
        let row = |d: f64, speed: f64, in_pit: bool| Sample {
            vehicle: 1,
            is_player: true,
            lap: Some(3),
            lap_distance: Some(d),
            in_pit,
            speed: Some(speed),
            ..Sample::default()
        };
        let mut stream = Stream {
            track_memory: Some(TrackMemory::default()),
            epoch_track: Some(EpochTrack {
                length: Some(4200.0),
                pit_entry_m: None,
            }),
            ..Stream::default()
        };
        let entry = |stream: &Stream| stream.track_memory.as_ref().unwrap().observed_pit_entry_m;
        for teleport in [
            // Back to the garage from out on track (escape): not where the pit lane starts
            [row(2500.0, 60.0, false), row(40.0, 0.0, true)],
            // LMU ending the session: the car is in the garage where it was on track, from speed...
            [row(31.6, 66.0, false), row(31.6, 0.0, true)],
            [row(4000.0, 66.0, false), row(4000.0, 0.0, true)],
            // ...or already stopped there, settling on its wheels
            [row(372.735, 0.009, false), row(372.736, 0.003, true)],
            // Its speed not zeroed yet
            [row(4000.0, 66.0, false), row(4000.0, 66.0, true)],
            // Moving, but the lap has only begun
            [row(31.0, 66.0, false), row(31.6, 66.0, true)],
        ] {
            stream.follow_player(&teleport);
            assert_eq!(entry(&stream), None, "{teleport:?}");
        }
        // Driven into it
        stream.follow_player(&[
            row(4000.0, 25.0, false),
            row(4008.0, 22.0, false),
            row(4016.0, 20.0, true),
        ]);
        assert_eq!(entry(&stream), Some(4016.0));
    }

    #[test]
    fn a_trail_keeps_a_row_every_step_for_its_span() {
        let sample = |t: f64, d: f64| Sample {
            vehicle: 1,
            session_time: Some(t),
            lap: Some(1),
            lap_distance: Some(d),
            ..Sample::default()
        };
        let mut trail = Trail::default();
        // A row every 1/16 s: every other one kept
        for i in 0..=16 {
            trail.push(&sample(f64::from(i) / 16.0, f64::from(i)));
        }
        assert_eq!(trail.0.len(), 9, "{:?}", trail.0);
        trail.push(&sample(TRAIL_SPAN + 0.5, 0.0));
        assert_eq!(
            trail.0.front(),
            Some(&TrailPoint {
                t: 0.5,
                d: 8.0,
                in_pit: false,
            })
        );
        // Without a distance, nothing
        trail.push(&Sample {
            lap_distance: None,
            ..sample(TRAIL_SPAN + 1.0, 0.0)
        });
        assert_eq!(
            trail.0.back(),
            Some(&TrailPoint {
                t: TRAIL_SPAN + 0.5,
                d: 0.0,
                in_pit: false,
            })
        );
        // Unless it's a stop: that counts without a distance too
        let mut stopped = unclocked([(1.0, 10.0), (2.0, 30.0)].into());
        stopped.push(&Sample {
            lap_distance: None,
            speed: Some(0.0),
            ..sample(3.0, 0.0)
        });
        assert!(stopped.0.is_empty());
        // Back in time: started over
        trail.push(&sample(3.0, 30.0));
        assert_eq!(
            trail.0,
            [TrailPoint {
                t: 3.0,
                d: 30.0,
                in_pit: false,
            }]
        );
        // Stopped, on the grid or in its pit box: nothing before it counts
        for in_pit in [false, true] {
            trail.push(&Sample {
                speed: Some(20.0),
                ..sample(4.0, 31.0)
            });
            trail.push(&Sample {
                speed: Some(1.0),
                in_pit,
                ..sample(5.0, 31.5)
            });
            assert!(trail.0.is_empty(), "in the pits: {in_pit}");
            trail.push(&Sample {
                speed: Some(20.0),
                ..sample(6.0, 40.0)
            });
            assert_eq!(
                trail.0,
                [TrailPoint {
                    t: 6.0,
                    d: 40.0,
                    in_pit: false,
                }]
            );
            // Seen moving on every row since, until a row without a speed (even one not kept)
            assert!(!trail.1);
            trail.push(&sample(6.05, 41.0));
            assert_eq!(trail.0.len(), 1);
            assert!(trail.1);
            trail.0.clear();
        }
        // Nor does a row without a distance hide that it came without a speed
        let mut unseen = Trail::default();
        unseen.push(&Sample {
            speed: Some(20.0),
            ..sample(1.0, 10.0)
        });
        assert!(!unseen.1);
        unseen.push(&Sample {
            lap_distance: None,
            ..sample(2.0, 0.0)
        });
        assert!(unseen.1);
    }

    #[test]
    fn the_gap_on_track_is_measured_when_the_trail_shows_it() {
        let conn = Connection::open_in_memory().unwrap();
        let practice = session(&conn, "practice");
        let now = Some(500.0);
        let me = standing(&conn, "GT3", 5, (None, None), Some(100.0), None);
        let my_lap = on_lap(&conn, 5, 900.0);
        // A Hypercar 200 m up the road at 80 m/s was where the player is 2.5 s ago, not the 20 s
        // that 200 m takes at the player's pace
        let fast = standing(&conn, "Hypercar", 1, (None, None), Some(80.0), None);
        let fast_lap = on_lap(&conn, 8, 100.0);
        let fast_trail = unclocked([(495.0, 700.0), (497.5, 900.0), (500.0, 100.0)].into());
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, None),
            (&fast, &fast_lap, Some(&fast_trail)),
            now,
        );
        assert!(close(to.track_gap, 2.5), "{to:?}");
        // Behind, from the player's own trail: the player was where it is 5 s ago
        let my_trail = unclocked([(490.0, 700.0), (495.0, 800.0), (500.0, 900.0)].into());
        let slow = standing(&conn, "GT3", 6, (None, None), Some(110.0), None);
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, Some(&my_trail)),
            (&slow, &on_lap(&conn, 5, 800.0), None),
            now,
        );
        assert!(close(to.track_gap, -5.0), "{to:?}");
        // A hole in the trail where it passed: the estimate, at the follower's pace
        let holed = unclocked([(480.0, 700.0), (500.0, 100.0)].into());
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, None),
            (&fast, &fast_lap, Some(&holed)),
            now,
        );
        assert!(close(to.track_gap, 0.2 * 100.0), "{to:?}");
        // Stopped 10 m ahead after arriving there 30 s ago: not a 30 s gap, the distance's
        // (every row kept, as when its speed isn't reported)
        let stopped_trail = unclocked(
            [(469.0, 890.0)]
                .into_iter()
                .chain((0..=300).map(|i| (470.0 + f64::from(i) / 10.0, 910.0)))
                .collect(),
        );
        let stopped = columns(
            &conn,
            "500.0 AS session_time, 5 AS lap, 910.0 AS lap_distance, 400.0 AS lap_start_time, \
             0.0 AS speed",
        );
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, None),
            (&fast, &stopped, Some(&stopped_trail)),
            now,
        );
        assert!(close(to.track_gap, 0.01 * 100.0), "{to:?}");
        // Level, its distance having jittered back a metre and with no lap time: level
        let jittered = unclocked([(498.0, 890.0), (499.0, 901.0), (500.0, 900.0)].into());
        let timeless = standing(&conn, "GT3", 4, (None, None), None, None);
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, None),
            (&timeless, &on_lap(&conn, 5, 900.0), Some(&jittered)),
            now,
        );
        assert_eq!(to.track_gap, Some(0.0), "{to:?}");
    }

    #[test]
    fn without_the_standings_time_the_race_gap_is_measured() {
        let conn = Connection::open_in_memory().unwrap();
        let race = session(&conn, "race");
        let now = Some(500.0);
        // No time behind the leader, as on RaceRoom
        let me = standing(&conn, "GT3", 5, (None, None), Some(100.0), None);
        let my_lap = on_lap(&conn, 11, 900.0);
        let my_trail = unclocked([(490.0, 700.0), (495.0, 800.0), (500.0, 900.0)].into());

        // Ahead in the race, 0.2 laps up the road over the line: when it was where the player is
        let ahead = standing(&conn, "GT3", 4, (None, None), Some(100.0), None);
        let ahead_trail = unclocked([(495.0, 700.0), (497.5, 900.0), (500.0, 100.0)].into());
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&ahead, &on_lap(&conn, 12, 100.0), Some(&ahead_trail)),
            now,
        );
        assert!(close(to.race_gap, 2.5), "{to:?}");
        assert_eq!(to.race_laps, Some(0));

        // Behind in the race: when the player was where it is
        let behind = standing(&conn, "GT3", 6, (None, None), Some(100.0), None);
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&behind, &on_lap(&conn, 11, 800.0), None),
            now,
        );
        assert!(close(to.race_gap, -5.0), "{to:?}");

        // Ahead in the race but 0.7 laps on, so behind on track the nearest way round: the race
        // gap is still from its pass of the player's spot, the track gap the player's of its
        let far_trail = unclocked(
            [
                (490.0, 500.0),
                (494.0, 900.0),
                (497.0, 250.0),
                (500.0, 600.0),
            ]
            .into(),
        );
        let far = standing(&conn, "GT3", 3, (None, None), Some(100.0), None);
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&far, &on_lap(&conn, 12, 600.0), Some(&far_trail)),
            now,
        );
        assert!(close(to.race_gap, 6.0), "{to:?}");
        assert_eq!(to.race_laps, Some(0));
        assert!(to.track_gap.is_some_and(|gap| gap < 0.0), "{to:?}");

        // A different number of laps down on the leader, as when the leader is between them: the
        // standings give no time, the trail does
        let me_down = standing(&conn, "GT3", 5, (Some(2), Some(5.0)), Some(100.0), None);
        let ahead_down = standing(&conn, "GT3", 4, (Some(1), Some(95.0)), Some(100.0), None);
        let to = ToPlayer::new(
            &race,
            (&me_down, &my_lap, Some(&my_trail)),
            (&ahead_down, &on_lap(&conn, 12, 100.0), Some(&ahead_trail)),
            now,
        );
        assert!(close(to.race_gap, 2.5), "{to:?}");

        // A hair short of a lap ahead in the race, so level on track: nearly a lap's time ahead in
        // the race, level on track
        let almost_lap = unclocked(
            (0..=2000)
                .map(|i| {
                    let t = 400.0 + f64::from(i) * 0.05;
                    (t, ((t - 400.0) * 10.0 - 500.005).rem_euclid(1000.0))
                })
                .collect(),
        );
        let me_mid = on_lap(&conn, 11, 500.0);
        let to = ToPlayer::new(
            &race,
            (&me, &me_mid, None),
            (&ahead, &on_lap(&conn, 12, 499.995), Some(&almost_lap)),
            now,
        );
        assert!(
            to.race_gap.is_some_and(|gap| (gap - 99.9995).abs() < 1e-6),
            "{to:?}"
        );
        assert_eq!((to.race_laps, to.track_gap), (Some(0), Some(0.0)), "{to:?}");

        // Measured first, the standings' snapshots only without it
        let me_timed = standing(&conn, "GT3", 5, (Some(0), Some(30.0)), Some(100.0), None);
        let ahead_timed = standing(&conn, "GT3", 4, (Some(0), Some(27.0)), Some(100.0), None);
        let to = ToPlayer::new(
            &race,
            (&me_timed, &my_lap, Some(&my_trail)),
            (&ahead_timed, &on_lap(&conn, 12, 100.0), Some(&ahead_trail)),
            now,
        );
        assert!(close(to.race_gap, 2.5), "{to:?}");
        let to = ToPlayer::new(
            &race,
            (&me_timed, &my_lap, Some(&my_trail)),
            (&ahead_timed, &on_lap(&conn, 12, 100.0), None),
            now,
        );
        assert!(close(to.race_gap, 3.0), "{to:?}");
        // Under different leaders: one leader's gaps don't subtract from another's
        assert_eq!(race_gap(&me_timed, &ahead_timed, false), None);
        // Unknown leader, no standings gap
        let unknown_leader = columns(&conn, "'race' AS session_type, 1000.0 AS track_length");
        let to = ToPlayer::new(
            &unknown_leader,
            (&me_timed, &my_lap, Some(&my_trail)),
            (&ahead_timed, &on_lap(&conn, 12, 100.0), None),
            now,
        );
        assert_eq!(to.race_gap, None);

        // A lap or more apart: laps, never a time
        let lapping = standing(&conn, "GT3", 1, (None, None), Some(100.0), None);
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&lapping, &on_lap(&conn, 13, 100.0), Some(&ahead_trail)),
            now,
        );
        assert_eq!((to.race_gap, to.race_laps), (None, Some(1)));

        // No trail, or a hole where it passed, or in its garage: no time rather than an estimate
        let holed = unclocked([(480.0, 700.0), (500.0, 100.0)].into());
        for (trail, garage) in [(None, 0), (Some(&holed), 0), (Some(&ahead_trail), 1)] {
            let car = columns(
                &conn,
                &format!(
                    "'GT3' AS vehicle_class, 4 AS position, 100.0 AS last_lap_time, \
                     {garage} AS in_garage"
                ),
            );
            let to = ToPlayer::new(
                &race,
                (&me, &my_lap, Some(&my_trail)),
                (&car, &on_lap(&conn, 12, 100.0), trail),
                now,
            );
            assert_eq!(to.race_gap, None, "{to:?}");
        }
        // Standings rows from moments far apart don't subtract: measured instead
        let me_old = columns(
            &conn,
            "470.0 AS session_time, 5 AS position, 0 AS laps_behind_leader, \
             10.0 AS time_behind_leader, 100.0 AS last_lap_time",
        );
        let ahead_new = standing(&conn, "GT3", 4, (Some(0), Some(30.0)), Some(100.0), None);
        let ahead_lap = on_lap(&conn, 12, 100.0);
        let to = ToPlayer::new(
            &race,
            (&me_old, &my_lap, Some(&my_trail)),
            (&ahead_new, &ahead_lap, Some(&ahead_trail)),
            now,
        );
        assert!(close(to.race_gap, 2.5), "{to:?}");
        assert!(close(race_gap(&me_old, &me_old, true), 0.0));
        assert_eq!(race_gap(&me_old, &ahead_new, true), None);

        // Out of the race or finished: no place in it to measure from, even with a time
        for status in ["dnf", "finished", "disqualified"] {
            let out = columns(
                &conn,
                &format!(
                    "500.0 AS session_time, 4 AS position, 0 AS laps_behind_leader, \
                     27.0 AS time_behind_leader, 100.0 AS last_lap_time, \
                     '{status}' AS finish_status"
                ),
            );
            let to = ToPlayer::new(
                &race,
                (&me_timed, &my_lap, Some(&my_trail)),
                (&out, &ahead_lap, Some(&ahead_trail)),
                now,
            );
            assert_eq!((to.race_gap, to.race_laps), (None, None), "{status}");
            assert!(to.track_gap.is_some(), "{status}");
        }
        let garaged = columns(
            &conn,
            "500.0 AS session_time, 4 AS position, 0 AS laps_behind_leader, \
             27.0 AS time_behind_leader, 100.0 AS last_lap_time, 1 AS in_garage",
        );
        let to = ToPlayer::new(
            &race,
            (&me_timed, &my_lap, Some(&my_trail)),
            (&garaged, &ahead_lap, Some(&ahead_trail)),
            now,
        );
        assert_eq!(
            (to.race_gap, to.race_laps, to.track_gap),
            (None, None, None)
        );

        // Just past the line on a lap that began 99 s ago: its distance went round before its lap
        // count did, so how far it is in the race isn't known
        let wrapped = columns(
            &conn,
            "500.0 AS session_time, 11 AS lap, 20.0 AS lap_distance, 401.0 AS lap_start_time, \
             50.0 AS speed",
        );
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&ahead, &wrapped, Some(&ahead_trail)),
            now,
        );
        assert_eq!((to.race_gap, to.race_laps), (None, None), "{to:?}");
        // Without a lap time to tell, as unknown
        let timeless = standing(&conn, "GT3", 4, (None, None), None, None);
        let to = ToPlayer::new(
            &race,
            (&me, &my_lap, Some(&my_trail)),
            (&timeless, &wrapped, Some(&ahead_trail)),
            now,
        );
        assert_eq!((to.race_gap, to.race_laps), (None, None), "{to:?}");

        // Outside a race, none at all
        let practice = session(&conn, "practice");
        let to = ToPlayer::new(
            &practice,
            (&me, &my_lap, Some(&my_trail)),
            (&ahead, &on_lap(&conn, 12, 100.0), Some(&ahead_trail)),
            now,
        );
        assert_eq!(to.race_gap, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cars_now_gives_each_cars_gap_to_the_player() {
        let (dir, engineer) = race();
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE standings SET laps_behind_leader = 0, time_behind_leader = 0.0 WHERE vehicle_id = 1;
             UPDATE standings SET laps_behind_leader = 0, time_behind_leader = 1.5 WHERE vehicle_id = 2;
             UPDATE telemetry SET lap_distance = lap_distance - 30 WHERE vehicle_id = 2 AND session_time = 310;",
        )
        .unwrap();
        drop(conn);
        let rows = query(
            &engineer,
            "SELECT vehicle_id, ROUND(race_gap_to_player_s, 3), race_laps_to_player, \
             ROUND(track_gap_to_player_s, 3) FROM cars_now ORDER BY vehicle_id",
        )
        .await;
        // Fischer 30 m back now, where the player was 3 s ago at 10 m/s: measured, before the
        // standings' 1.5 s
        assert_eq!(
            rows,
            [["1", "0", "0", "0"], ["2", "-3", "0", "-3"]],
            "{rows:?}"
        );
    }

    /// The cars' rows, each car's `driven` with its own number (1 the player's), in the order of
    /// their times as the recording has them.
    fn on_the_grid(cars: Vec<(i64, Vec<Sample>)>) -> Vec<Sample> {
        let mut samples = cars
            .into_iter()
            .flat_map(|(vehicle, samples)| {
                samples.into_iter().map(move |mut sample| {
                    sample.vehicle = vehicle;
                    sample.is_player = vehicle == 1;
                    sample
                })
            })
            .collect::<Vec<_>>();
        samples.sort_by(|a, b| a.session_time.partial_cmp(&b.session_time).unwrap());
        for (i, sample) in samples.iter_mut().enumerate() {
            sample.id = i as i64 + 1;
        }
        samples
    }

    /// A car's newest row of `samples` as `cars_now` reads its telemetry.
    fn newest(conn: &Connection, samples: &[Sample], vehicle: i64) -> Row {
        let sample = samples.iter().rfind(|s| s.vehicle == vehicle).unwrap();
        let sql = |v: Option<f64>| v.map_or_else(|| "NULL".into(), |v| format!("{v:?}"));
        columns(
            conn,
            &format!(
                "{} AS session_time, {} AS lap, {} AS lap_distance, {} AS lap_start_time, \
                 {} AS speed",
                sql(sample.session_time),
                sample
                    .lap
                    .map_or_else(|| "NULL".into(), |lap| lap.to_string()),
                sql(sample.lap_distance),
                sql(sample.lap_start),
                sql(sample.speed),
            ),
        )
    }

    /// Standings on the opening lap: no time behind the leader yet, a best lap from before.
    fn grid_place(conn: &Connection, position: i64) -> Row {
        standing(conn, "GT3", position, (None, None), None, Some(40.0))
    }

    /// The lap `cars_now` counts a car's race distance from, at the newest of `samples`.
    fn race_lap_at(
        conn: &Connection,
        stream: &Stream,
        samples: &[Sample],
        vehicle: i64,
    ) -> Option<i64> {
        counted_at(conn, stream, samples, vehicle).i("lap")
    }

    /// A car's newest row of `samples` with the lap `cars_now` counts its race distance from.
    fn counted_at(conn: &Connection, stream: &Stream, samples: &[Sample], vehicle: i64) -> Row {
        let t = newest(conn, samples, vehicle);
        let now = samples.last().and_then(|s| s.session_time);
        let lap = stream.race_lap(vehicle, &grid_place(conn, vehicle), &t, now, Some(2000.0));
        RaceLap::counted(lap, &t)
    }

    /// The race gap and laps from car 2 to the player, at the newest of `samples`, with the laps
    /// `cars_now` counts their race distance from.
    fn gap_on_the_grid(conn: &Connection, stream: &Stream, samples: &[Sample]) -> ToPlayer {
        let race = columns(
            conn,
            "'race' AS session_type, 2000.0 AS track_length, 1 AS same_leader",
        );
        let now = samples.last().and_then(|s| s.session_time);
        let counted = |vehicle: i64| counted_at(conn, stream, samples, vehicle);
        let trail = |vehicle: i64| stream.cars.get(&vehicle).map(|car| &car.trail);
        ToPlayer::new(
            &race,
            (&grid_place(conn, 1), &counted(1), trail(1)),
            (&grid_place(conn, 2), &counted(2), trail(2)),
            now,
        )
    }

    /// The player 80 m behind car 2 on the grid, both in the lap's last tenth, off at the green at
    /// 0 s: at the newest row, the player's 10 m short of the line and car 2 70 m past it. Car 2 was
    /// where the player is 80 m ago.
    fn the_player_80_m_behind(gap: &ToPlayer) {
        assert_eq!(gap.race_laps, Some(0), "{gap:?}");
        assert!(
            gap.race_gap
                .is_some_and(|gap| (gap - 80.0 / 60.0).abs() < 0.01),
            "{gap:?}"
        );
    }

    #[test]
    fn a_run_to_the_line_under_the_circuits_lap_counts_short_of_the_line() {
        // RaceRoom's way: car 2 crosses the line 1.67 s in and stays on lap 1. Car 3 is at the
        // back of the grid, further back than the lap's last part
        let samples = on_the_grid(vec![
            (1, driven(1820.0, &[(1, 1994.0, &|_, _| Some(0.0))])),
            (2, driven(1900.0, &[(1, 2074.0, &|_, _| Some(0.0))])),
            (3, driven(1560.0, &[(1, 1734.0, &|_, _| Some(0.0))])),
        ]);
        let before = |t: f64| {
            samples
                .iter()
                .filter(|s| s.session_time.unwrap() < t)
                .count()
        };
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let lap_at = |stream: &Stream, upto: usize, vehicle: i64| {
            race_lap_at(&conn, stream, &samples[..upto], vehicle)
        };

        // The first second, a distance in the lap's last part can be taken for the old lap's
        stream
            .apply_telemetry(&conn, &samples[..before(0.5)])
            .unwrap();
        assert_eq!(lap_at(&stream, before(0.5), 1), None);
        // Nobody's crossed yet: how the session counts the run isn't known
        stream
            .apply_telemetry(&conn, &samples[before(0.5)..before(1.5)])
            .unwrap();
        assert_eq!(stream.counting(), None);
        assert_eq!(lap_at(&stream, before(1.5), 1), None);
        assert_eq!(lap_at(&stream, before(1.5), 2), None);
        // Car 2's just crossed, still on lap 1: the count can lag the distance for a moment
        stream
            .apply_telemetry(&conn, &samples[before(1.5)..before(2.2)])
            .unwrap();
        assert!(
            stream.cars[&2]
                .current
                .as_ref()
                .unwrap()
                .line_crossing
                .is_some()
        );
        assert_eq!(stream.counting(), None);
        assert_eq!(lap_at(&stream, before(2.2), 2), None);
        // Over a second on, it's still lap 1: the run and the circuit are one lap
        stream
            .apply_telemetry(&conn, &samples[before(2.2)..])
            .unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunAndCircuit));
        assert_eq!(lap_at(&stream, samples.len(), 1), Some(0));
        assert_eq!(lap_at(&stream, samples.len(), 2), Some(1));
        assert_eq!(lap_at(&stream, samples.len(), 3), Some(0));
        // A row newer than the stream's rows, just past the line: the player's crossed after all
        let newer = newest(&conn, &samples, 1).with(vec![
            ("lap_distance".to_owned(), Value::Real(5.0)),
            ("session_time".to_owned(), Value::Real(3.0)),
        ]);
        let me = grid_place(&conn, 1);
        assert_eq!(
            stream.race_lap(1, &me, &newer, Some(3.0), Some(2000.0)),
            Some(RaceLap {
                lap: 1,
                past_its_crossing: true
            })
        );
        let back = newer.with(vec![("lap_distance".to_owned(), Value::Real(1300.0))]);
        assert_eq!(
            stream.race_lap(1, &me, &back, Some(3.0), Some(2000.0)),
            None
        );
        // A row under a timer started since: nothing of the lap the stream saw is its
        let restarted =
            newest(&conn, &samples, 2).with(vec![("lap_start_time".to_owned(), Value::Real(2.5))]);
        let now = samples.last().unwrap().session_time;
        let lap = stream.race_lap(2, &grid_place(&conn, 2), &restarted, now, Some(2000.0));
        assert_eq!(
            lap,
            Some(RaceLap {
                lap: 1,
                past_its_crossing: false
            })
        );
        // Not almost a lap ahead of car 2, 0.995 to its 0.035: 0.005 short of the line
        the_player_80_m_behind(&gap_on_the_grid(&conn, &stream, &samples));
        // Without a lap time yet either: car 2's seen crossing says it's just past the line on
        // this lap, not on one whose distance went round before its count
        let race = columns(
            &conn,
            "'race' AS session_type, 2000.0 AS track_length, 1 AS same_leader",
        );
        let trail = |vehicle: i64| stream.cars.get(&vehicle).map(|car| &car.trail);
        let (me, car) = (
            standing(&conn, "GT3", 2, (None, None), None, None),
            standing(&conn, "GT3", 1, (None, None), None, None),
        );
        let now = samples.last().unwrap().session_time;
        let counted = |vehicle: i64, st: &Row| {
            let t = newest(&conn, &samples, vehicle);
            RaceLap::counted(stream.race_lap(vehicle, st, &t, now, Some(2000.0)), &t)
        };
        the_player_80_m_behind(&ToPlayer::new(
            &race,
            (&me, &counted(1, &me), trail(1)),
            (&car, &counted(2, &car), trail(2)),
            now,
        ));
    }

    #[test]
    fn a_second_wrap_under_lap_1_can_be_line_lag_again() {
        // RaceRoom's way: car 2 crosses under lap 1, goes round, and its distance wraps again
        // before its lap count goes to 2
        let samples = on_the_grid(vec![(2, driven(1900.0, &[(1, 4010.0, &|_, _| Some(0.0))]))]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let early = samples
            .iter()
            .position(|s| s.session_time.unwrap() > 3.0)
            .unwrap();
        stream.apply_telemetry(&conn, &samples[..early]).unwrap();
        let row = counted_at(&conn, &stream, &samples[..early], 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(row.b(PAST_ITS_CROSSING));
        stream.apply_telemetry(&conn, &samples[early..]).unwrap();
        let row = counted_at(&conn, &stream, &samples, 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(!row.b(PAST_ITS_CROSSING));

        // Rows 1.5 s apart at the line are no hole
        let rows = driven(1900.0, &[(1, 2240.0, &|_, _| Some(0.0))]);
        let apart = on_the_grid(vec![(
            2,
            rows.into_iter()
                .filter(|s| s.session_time.unwrap() <= 1.5 || s.session_time.unwrap() >= 2.99)
                .collect(),
        )]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &apart).unwrap();
        let row = counted_at(&conn, &stream, &apart, 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(row.b(PAST_ITS_CROSSING));

        // Nor with the whole circuit unseen
        let unseen = samples
            .iter()
            .filter(|s| s.session_time.unwrap() <= 3.0 || s.session_time.unwrap() >= 34.99)
            .copied()
            .collect::<Vec<_>>();
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &unseen).unwrap();
        let row = counted_at(&conn, &stream, &unseen, 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(!row.b(PAST_ITS_CROSSING));

        // With no rows of the middle of the lap, passed fast enough to leave no hole: the wrap
        // again says it's been round
        let mut fast = samples
            .iter()
            .filter(|s| !(400.0..1600.0).contains(&s.lap_distance.unwrap()))
            .copied()
            .collect::<Vec<_>>();
        let after = fast
            .windows(2)
            .position(|w| {
                w[0].lap_distance.unwrap() < 400.0 && w[1].lap_distance.unwrap() >= 1600.0
            })
            .unwrap()
            + 1;
        let shift = fast[after].session_time.unwrap() - fast[after - 1].session_time.unwrap() - 4.0;
        for sample in &mut fast[after..] {
            sample.session_time = sample.session_time.map(|t| t - shift);
        }
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &fast).unwrap();
        let build = stream.cars[&2].current.as_ref().unwrap();
        assert!(!build.mid_lap && !build.hole);
        let row = counted_at(&conn, &stream, &fast, 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(!row.b(PAST_ITS_CROSSING));

        // With no rows of the middle of the lap either: half a lap missing is a hole
        let samples = samples
            .into_iter()
            .filter(|s| !(400.0..1600.0).contains(&s.lap_distance.unwrap()))
            .collect::<Vec<_>>();
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let build = stream.cars[&2].current.as_ref().unwrap();
        assert!(!build.mid_lap && build.hole);
        let row = counted_at(&conn, &stream, &samples, 2);
        assert_eq!(row.i("lap"), Some(1));
        assert!(!row.b(PAST_ITS_CROSSING));
    }

    #[test]
    fn a_circuit_without_rows_in_its_middle_isnt_a_run_on_its_own() {
        // Car 2 crosses under lap 1 and stays on it round a circuit the recording has no rows of
        // the middle of, then goes on to lap 2
        let samples = on_the_grid(vec![(
            2,
            driven(
                1900.0,
                &[
                    (1, 3990.0, &|_, _| Some(0.0)),
                    (2, 4100.0, &|_, _| Some(2100.0 / 60.0)),
                ],
            ),
        )])
        .into_iter()
        .filter(|s| !(400.0..1600.0).contains(&s.lap_distance.unwrap()))
        .collect::<Vec<_>>();
        let (conn, mut stream) = stream_with(vec![turn_at(1800.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        assert_eq!(stream.cars[&2].current.as_ref().unwrap().lap, 2);
        assert_eq!(stream.counting(), Some(Counting::RunAndCircuit));

        // Nor with the crossing unseen too: a hole that long could hide a circuit, in the lap's
        // rows or before the next lap's
        let samples = samples
            .into_iter()
            .filter(|s| s.lap == Some(2) || s.session_time.unwrap() < 0.5 || s.id > 400)
            .filter(|s| s.lap == Some(2) || s.lap_distance.unwrap() > 1800.0)
            .collect::<Vec<_>>();
        // Or rows all there but without a distance, from the lap's start: a pit-lane start round
        // to the lap's last part unseen
        let unplaced = on_the_grid(vec![(
            2,
            driven(
                100.0,
                &[
                    (1, 1995.0, &|_, _| Some(0.0)),
                    (2, 2100.0, &|_, _| Some(1900.0 / 60.0)),
                ],
            ),
        )])
        .into_iter()
        .map(|mut s| {
            if s.lap_distance.is_some_and(|d| d < 1900.0) && s.lap == Some(1) {
                s.lap_distance = None;
            }
            s
        })
        .collect::<Vec<_>>();
        let blank = on_the_grid(vec![(
            2,
            driven(
                1900.0,
                &[
                    (1, 3990.0, &|_, _| Some(0.0)),
                    (2, 4100.0, &|_, _| Some(2100.0 / 60.0)),
                ],
            ),
        )])
        .into_iter()
        .map(|mut s| {
            if s.lap == Some(1) && (6..400).contains(&s.id) {
                s.lap_distance = None;
            }
            s
        })
        .collect::<Vec<_>>();
        for samples in [
            samples.clone(),
            samples
                .iter()
                .filter(|s| s.lap == Some(2) || s.session_time.unwrap() < 0.5)
                .copied()
                .collect(),
            blank,
            unplaced,
        ] {
            let (conn, mut stream) = stream_with(vec![turn_at(1800.0)]);
            stream.apply_telemetry(&conn, &samples).unwrap();
            assert_eq!(stream.cars[&2].current.as_ref().unwrap().lap, 2);
            assert_eq!(stream.counting(), None);
        }
    }

    #[test]
    fn a_run_to_the_line_on_a_lap_of_its_own_counts_as_given() {
        // Car 2 goes on to lap 2 at its first crossing: lap 1 was only the run to the line
        let samples = on_the_grid(vec![
            (1, driven(1820.0, &[(1, 1994.0, &|_, _| Some(0.0))])),
            (
                2,
                driven(
                    1900.0,
                    &[
                        (1, 1995.0, &|_, _| Some(0.0)),
                        (2, 2074.0, &|_, _| Some(100.0 / 60.0)),
                    ],
                ),
            ),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunOnly));
        assert_eq!(race_lap_at(&conn, &stream, &samples, 1), Some(1));
        assert_eq!(race_lap_at(&conn, &stream, &samples, 2), Some(2));
        the_player_80_m_behind(&gap_on_the_grid(&conn, &stream, &samples));
    }

    #[test]
    fn a_pit_lane_start_counts_as_given() {
        // RaceRoom's way, shown by car 2 crossing under lap 1. Car 3 starts from the pit lane,
        // past the line: its lap 1 is a circuit, all of it race distance, even in the lap's last
        // part
        let samples = on_the_grid(vec![
            (2, driven(1900.0, &[(1, 2074.0, &|_, _| Some(0.0))])),
            (3, driven(100.0, &[(1, 1950.0, &|_, _| Some(0.0))])),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let after = samples
            .iter()
            .position(|s| s.session_time.unwrap() > 3.0)
            .unwrap();
        stream.apply_telemetry(&conn, &samples[..after]).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunAndCircuit));
        assert_eq!(race_lap_at(&conn, &stream, &samples[..after], 3), Some(1));
        stream.apply_telemetry(&conn, &samples[after..]).unwrap();
        let t = newest(&conn, &samples, 3);
        assert!(t.f("lap_distance").unwrap() > 2000.0 * FIRST_DISTANCE);
        assert_eq!(race_lap_at(&conn, &stream, &samples, 3), Some(1));

        // Seen at the green behind the line and next in the lap's last part half a minute on: it's
        // been round in the hole, not still running to the line
        let rows = driven(1900.0, &[(1, 3820.0, &|_, _| Some(0.0))]);
        let holed = on_the_grid(vec![
            (2, driven(1900.0, &[(1, 2074.0, &|_, _| Some(0.0))])),
            (5, vec![rows[0], rows[12], *rows.last().unwrap()]),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &holed).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunAndCircuit));
        assert_eq!(race_lap_at(&conn, &stream, &holed, 5), Some(1));

        // Seen only at its start and in the lap's last part, nothing between: it started past the
        // line, so it's been round, with no lap time to tell too
        let rows = driven(100.0, &[(1, 1900.0, &|_, _| Some(0.0))]);
        let sparse = on_the_grid(vec![
            (2, driven(1900.0, &[(1, 2074.0, &|_, _| Some(0.0))])),
            (4, vec![rows[0], *rows.last().unwrap()]),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &sparse).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunAndCircuit));
        assert_eq!(race_lap_at(&conn, &stream, &sparse, 4), Some(1));
        let t = newest(&conn, &sparse, 4);
        let timeless = standing(&conn, "GT3", 4, (None, None), None, None);
        let now = t.f("session_time");
        assert_eq!(
            stream
                .race_lap(4, &timeless, &t, now, Some(2000.0))
                .map(|lap| lap.lap),
            Some(1)
        );
    }

    #[test]
    fn joining_mid_race_counts_the_first_lap_seen() {
        // The recording starts with the player and car 2 on lap 8, nothing of them seen before
        let samples = on_the_grid(vec![
            (1, driven(500.0, &[(8, 1450.0, &|_, _| Some(-50.0))])),
            (2, driven(700.0, &[(8, 1650.0, &|_, _| Some(-50.0))])),
            // On lap 1 a minute after a crossing the recording didn't see, now in the lap's last
            // part: seen round the middle of the lap, or else told by its lap time
            (3, driven(1000.0, &[(1, 1950.0, &|_, _| Some(-60.0))])),
            (4, driven(1810.0, &[(1, 1950.0, &|_, _| Some(-60.0))])),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        assert!(stream.cars.values().all(|car| car.finished.is_empty()));
        for (vehicle, lap) in [(1, 8), (2, 8), (3, 1), (4, 1)] {
            assert_eq!(
                race_lap_at(&conn, &stream, &samples, vehicle),
                Some(lap),
                "{vehicle}"
            );
        }
        let gap = gap_on_the_grid(&conn, &stream, &samples);
        assert_eq!(gap.race_laps, Some(0), "{gap:?}");
        assert!(
            gap.race_gap
                .is_some_and(|gap| (gap - 200.0 / 60.0).abs() < 0.01),
            "{gap:?}"
        );
    }

    #[test]
    fn a_wrap_before_the_lap_count_changes_doesnt_decide_the_counting() {
        // Car 2's distance wraps at the line 0.4 s before its lap count goes to 2
        let samples = on_the_grid(vec![
            (1, driven(1820.0, &[(1, 1994.0, &|_, _| Some(0.0))])),
            (
                2,
                driven(
                    1900.0,
                    &[
                        (1, 2025.0, &|_, _| Some(0.0)),
                        (2, 2074.0, &|_, _| Some(100.0 / 60.0)),
                    ],
                ),
            ),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let lap_2 = samples
            .iter()
            .position(|s| s.vehicle == 2 && s.lap == Some(2))
            .unwrap();
        stream.apply_telemetry(&conn, &samples[..lap_2]).unwrap();
        // Past the line under lap 1, but not for long enough to say it stays there
        assert!(
            stream.cars[&2]
                .current
                .as_ref()
                .unwrap()
                .line_crossing
                .is_some()
        );
        assert_eq!(stream.counting(), None);
        assert_eq!(race_lap_at(&conn, &stream, &samples[..lap_2], 2), None);
        // Then lap 2: lap 1 was only the run to the line
        stream.apply_telemetry(&conn, &samples[lap_2..]).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunOnly));
        assert_eq!(race_lap_at(&conn, &stream, &samples, 1), Some(1));
        the_player_80_m_behind(&gap_on_the_grid(&conn, &stream, &samples));

        // A run too short to tell from the old lap's rows leaves the crossing undecided: its wrap,
        // seen from the start, is a crossing all the same
        let samples = on_the_grid(vec![
            (1, driven(1820.0, &[(1, 1994.0, &|_, _| Some(0.0))])),
            (
                2,
                driven(
                    1980.0,
                    &[
                        (1, 2025.0, &|_, _| Some(0.0)),
                        (2, 2154.0, &|_, _| Some(20.0 / 60.0)),
                    ],
                ),
            ),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let lap_2 = samples
            .iter()
            .position(|s| s.vehicle == 2 && s.lap == Some(2))
            .unwrap();
        stream.apply_telemetry(&conn, &samples[..lap_2]).unwrap();
        let build = stream.cars[&2].current.as_ref().unwrap();
        assert_eq!(build.line_crossing, None);
        assert!(build.crossed().is_some());
        assert_eq!(race_lap_at(&conn, &stream, &samples[..lap_2], 2), None);
        stream.apply_telemetry(&conn, &samples[lap_2..]).unwrap();
        assert_eq!(stream.counting(), Some(Counting::RunOnly));

        // A pit-lane start just past the line whose first rows still carry the old lap's distance:
        // that wrap is no crossing it stays past
        let mut stale = driven(40.0, &[(1, 200.0, &|_, _| Some(0.0))]);
        for s in &mut stale {
            s.session_time = s.session_time.map(|t| t + 0.1);
        }
        let mut first = stale[0];
        first.lap_distance = Some(1990.0);
        let mut second = first;
        first.session_time = Some(0.0);
        second.session_time = Some(0.05);
        let samples = on_the_grid(vec![(
            7,
            [first, second].into_iter().chain(stale).collect(),
        )]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let build = stream.cars[&7].current.as_ref().unwrap();
        assert!(build.crossed().is_some());
        assert!(!build.stayed_past_its_crossing());
        assert_eq!(stream.counting(), None);

        // Nor with the lap's start unseen: its first row 0.3 s after the timer started
        let samples = on_the_grid(vec![(
            2,
            driven(
                1980.0,
                &[
                    (1, 2025.0, &|_, _| Some(-0.3)),
                    (2, 2154.0, &|_, _| Some(20.0 / 60.0)),
                ],
            ),
        )]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        let lap_2 = samples.iter().position(|s| s.lap == Some(2)).unwrap();
        stream.apply_telemetry(&conn, &samples[..lap_2]).unwrap();
        let build = stream.cars[&2].current.as_ref().unwrap();
        assert!(!build.seen_from_start());
        assert!(build.first_wrap.is_some());
        assert_eq!(race_lap_at(&conn, &stream, &samples[..lap_2], 2), None);

        // Cars seen going to lap 2 at the line, one staying on lap 1 well past it is a lap count
        // behind for longer: not known
        let samples = on_the_grid(vec![
            (
                2,
                driven(
                    1900.0,
                    &[
                        (1, 1995.0, &|_, _| Some(0.0)),
                        (2, 2240.0, &|_, _| Some(100.0 / 60.0)),
                    ],
                ),
            ),
            (3, driven(1900.0, &[(1, 2240.0, &|_, _| Some(0.0))])),
        ]);
        let (conn, mut stream) = stream_with(vec![turn_at(1000.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        assert!(
            stream.cars[&3]
                .current
                .as_ref()
                .unwrap()
                .stayed_past_its_crossing()
        );
        assert_eq!(stream.counting(), None);
        assert_eq!(race_lap_at(&conn, &stream, &samples, 3), None);

        // Seen both ways, it isn't known
        let both = OpeningLap {
            run_and_circuit: true,
            run_only: true,
        };
        assert_eq!(both.counting(), None);
    }

    #[test]
    fn steps_to_matches_stepping_and_stays_bounded() {
        assert_eq!(steps_to(10.0, 5.0, 3.0), 0.0);
        assert_eq!(steps_to(10.0, 5.0, 10.0), 0.0);
        assert_eq!(steps_to(10.0, 5.0, 10.1), 1.0);
        assert_eq!(steps_to(10.0, 5.0, 20.0), 2.0);
        assert_eq!(steps_to(10.0, 5.0, 20.1), 3.0);
        // Used to loop (near) forever
        assert!(steps_to(0.0, 90.0, 1e19).is_finite());
    }

    #[test]
    fn a_path_becomes_a_read_only_uri() {
        assert_eq!(
            file_uri(Path::new("/a b/c#1?.db")),
            "file:///a b/c%231%3f.db?mode=ro&vfs=bvfs"
        );
        assert_eq!(
            file_uri(Path::new(r"D:\Games\100%\telemetry.db")).replace('\\', "/"),
            "file:///D:/Games/100%25/telemetry.db?mode=ro&vfs=bvfs"
        );
    }

    #[test]
    fn sections_partition_the_lap_without_crossing_the_line() {
        let turn = |start: f64, apex: f64, end: f64| Turn {
            label: String::new(),
            direction: None,
            scale: None,
            start,
            apex,
            end,
        };
        let layout = layout(
            vec![
                // Out of order, and the last runs across the line
                turn(4900.0, 4950.0, 100.0),
                // Before the line
                turn(4950.0, 50.0, 150.0),
                turn(900.0, 1000.0, 1100.0),
                // Overlaps the one before it
                turn(1050.0, 1200.0, 1300.0),
            ],
            5000.0,
            TRACK_DATA,
        );
        let corners = &layout.corners;
        assert_eq!(corners[0].boundary, 0.0);
        assert_eq!(corners[0].exit, 150.0);
        // Halfway from the end of one to the start of the next
        assert_eq!(corners[1].boundary, 525.0);
        // Between the end of the one before and the apex
        assert_eq!(corners[2].boundary, 1150.0);
        // Its end is on the next lap: it's over at the line
        assert_eq!(corners[3].next_boundary, 5000.0);
        assert_eq!(corners[3].exit, 5000.0);
        for pair in corners.windows(2) {
            assert_eq!(pair[0].next_boundary, pair[1].boundary);
            assert!(pair[0].apex <= pair[0].next_boundary);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lap_stats_come_from_the_recording() {
        let (_dir, engineer) = race();
        let rows = query(
            &engineer,
            "SELECT lap, time_s, complete, green, \
             (SELECT stint_number FROM stints t WHERE t.stint_id = l.stint_id), stint_boundary \
             FROM lap_stats l WHERE vehicle_id = 1 ORDER BY lap",
        )
        .await;
        assert_eq!(
            rows,
            [
                ["1", "100 (1:40.0)", "1", "1", "1", "0"],
                ["2", "100 (1:40.0)", "1", "1", "1", "0"],
                ["3", "100 (1:40.0)", "1", "1", "1", "0"],
                ["4", "NULL", "0", "0", "1", "0"],
            ]
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT official_time_s FROM lap_stats WHERE vehicle_id = 2 AND lap = 1"
            )
            .await,
            [["99.8 (1:39.8)"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lap_stats_carry_the_laps_conditions() {
        let (_dir, engineer) = changing_race();
        let rows = query(
            &engineer,
            "SELECT vehicle_id, lap, wetness_avg_pct, rain_avg_pct, front_compound, rear_compound \
             FROM lap_stats WHERE complete = 1 ORDER BY vehicle_id, lap",
        )
        .await;
        // Lap 1 is 0-100 s, lap 2 is 100-200 s: wetness 50% from 150 s, rain 10% from 100 s
        let medium = r#""Medium""#;
        assert_eq!(rows[0], ["1", "1", "0", "0", medium, medium]);
        assert_eq!(rows[1], ["1", "2", "25", "10", medium, medium]);
        // Fitted as lap 1 ended: not what lap 1 was driven on
        assert_eq!(rows[3], ["2", "1", "0", "0", medium, medium]);
        assert_eq!(rows[4], ["2", "2", "25", "10", r#""Wet""#, r#""Wet""#]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lap_conditions_are_null_without_weather() {
        // As simulators without them record
        let (_dir, engineer) = race_without_weather();
        assert_eq!(
            query(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats \
                 WHERE wetness_avg_pct IS NOT NULL OR rain_avg_pct IS NOT NULL"
            )
            .await,
            [["0"]]
        );
    }

    /// The tool on the recording in `dir`, following the weather as for LMU, without learning
    fn weather_tool(dir: &tempfile::TempDir) -> Engineer {
        Engineer::with_weather(pool(dir), None)
    }

    /// Polls `read` until it gives something, for up to a minute
    async fn eventually<T>(read: impl Fn() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(found) = read() {
                return found;
            }
            assert!(Instant::now() < deadline, "nothing came");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_strategy_engine_follows_the_race_into_strategy_now() {
        use crate::{
            engineer::strategy::{
                Move, WakeEvent,
                search::{CustomPlan, SearchConfig},
                worker,
            },
            provider::ToolHandler,
        };
        let (dir, engineer) = race();
        drop(engineer);
        let config = SearchConfig {
            batch_size: 4,
            max_races: 64,
            max_query_races: 16,
            ..SearchConfig::default()
        };
        let engineer = Engineer::start(pool(&dir), true, None, Some(worker::spawn(None, config)));

        // Fitted from the race's laps, and searched from its root
        let calibration = eventually(|| engineer.calibration()).await;
        assert!(!calibration.pace.is_empty(), "{calibration:?}");
        let strategy = eventually(|| engineer.strategy()).await;
        assert!(
            (strategy.plans.iter()).any(|plan| plan.r#move == Move::StayOut),
            "{:?}",
            strategy.plans
        );
        // And answers a plan of the analyst's on the same races
        let scored = engineer
            .score_custom_plan(CustomPlan::Move(Move::StayOut))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(scored.plan, CustomPlan::Move(Move::StayOut));
        // And Hard's, as its tool says it
        let answer = crate::engineer::tool::ScorePlanTool::new(engineer.clone())
            .handle(serde_json::json!({"plan": "stay_out"}))
            .await
            .unwrap();
        assert!(answer.starts_with("stay out: P"), "{answer}");
        assert!(answer.contains(" races"), "{answer}");

        // `quick` gives its plans in `STRATEGY`'s place, ending with the stint's outlook
        engineer.publish_progress().await.unwrap();
        let (out, situation) = engineer.quick_and_situation().await.unwrap();
        let line = (out.lines())
            .find(|line| line.starts_with("STRATEGY_NOW "))
            .unwrap_or_else(|| panic!("{out}"));
        assert!(line.starts_with("STRATEGY_NOW #1 "), "{line}");
        assert!(line.contains(" | stint now: fuel "), "{line}");
        assert!(
            !out.lines().any(|line| line.starts_with("STRATEGY ")),
            "{out}"
        );
        assert!(situation.strategy_now_present);

        // A flat on our newest row wakes it, and staying out is no longer a move
        edit_recording(
            &dir,
            "UPDATE telemetry_wheel SET tire_flat = 1 WHERE wheel = 0 AND telemetry_id = \
             (SELECT MAX(id) FROM telemetry WHERE vehicle_id = 1)",
        );
        let damaged = eventually(|| {
            (engineer.strategy()).filter(|strategy| strategy.wake_event == WakeEvent::Damage)
        })
        .await;
        assert!(!damaged.plans.is_empty());
        assert!(
            (damaged.plans.iter()).all(|plan| plan.r#move != Move::StayOut),
            "{:?}",
            damaged.plans
        );

        // Mirrored for the model, a row each with its summary
        let kinds = query(
            &engineer,
            "SELECT kind, COUNT(*), MIN(summary IS NOT NULL AND summary <> '') FROM strategy_now \
             WHERE kind IN ('calibration', 'search') GROUP BY kind ORDER BY kind",
        )
        .await;
        assert_eq!(
            kinds,
            [[r#""calibration""#, "1", "1"], [r#""search""#, "1", "1"]]
        );
        let plans = query(
            &engineer,
            "SELECT COUNT(*) FROM strategy_now WHERE kind = 'plan' AND rank IS NOT NULL \
             AND summary NOT LIKE '%stay out%'",
        )
        .await;
        assert_eq!(plans, [[damaged.plans.len().to_string()]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn weather_now_tracks_a_changing_race() {
        use crate::engineer::weather::{history::shipped_fitted, rain::level_of};
        // 10% rain from 100 s, the track 50% wet from 150 s
        let (dir, engineer) = changing_race();
        drop(engineer);
        let engineer = weather_tool(&dir);
        let level = LEVELS[usize::from(level_of(0.1))];
        let step = usize::from(history::step_of(0.5));
        assert_eq!(
            number(&engineer, "SELECT rain_level FROM weather_now").await,
            level
        );
        assert_eq!(
            number(&engineer, "SELECT wetness_step_pct FROM weather_now").await,
            STEPS[step] * 100.0
        );
        // No learning: the shipped numbers
        let w = shipped_fitted().water;
        let water = number(&engineer, "SELECT water FROM weather_now").await;
        assert!(w.down[step - 1] <= water && water < w.up[step], "{water}");
        // The query rounds to 3 decimals
        assert!((engineer.weather().unwrap().state.water - water).abs() < 1e-3);
        // Every change came before the scenarios were first drawn: none is judged against them
        assert_eq!(
            query(&engineer, "SELECT plan_score IS NULL FROM weather_now").await,
            [["1"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn other_sims_follow_no_weather() {
        let (_dir, engineer) = changing_race();
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM weather_now").await,
            0.0
        );
        assert!(engineer.weather().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rain_under_a_dry_forecast_scores_on_both() {
        // 15% rain from 100 s, under a forecast of none
        let (dir, engineer) = race_with(
            |t| Some((if t >= 100.0 { 0.15 } else { 0.0 }, 0.0)),
            |_, _| "Medium",
        );
        drop(engineer);
        edit_recording(
            &dir,
            "INSERT INTO forecast (generation, session_type, session_fraction, sky, rain_chance)
             VALUES (1, 'race', 0.0, 1, 0.0), (1, 'race', 0.5, 1, 0.0), (1, 'race', 1.0, 1, 0.0);",
        );
        let engineer = weather_tool(&dir);
        assert!(number(&engineer, "SELECT forecast_score FROM weather_now").await >= 0.9);
        assert_eq!(
            query(&engineer, "SELECT label FROM weather_now").await,
            [["\"rain, forecast 0%\""]]
        );
        assert_eq!(
            number(&engineer, "SELECT computed_at FROM weather_now").await,
            100.0
        );
        let surprise = engineer.weather().unwrap().surprise.unwrap();
        assert_eq!(
            surprise.change,
            crate::engineer::weather::surprise::Change::RainStarted
        );
        assert!(surprise.plan.is_none_or(|plan| (0.0..=1.0).contains(&plan)));
    }

    /// The tool on the recording in `dir`, following the weather and keeping its sessions in
    /// `dir/weather`, the refits it asks for counted on the receiver
    fn learning_tool(dir: &tempfile::TempDir) -> (Engineer, mpsc::Receiver<()>) {
        let (learning, refits) = Learning::capture(dir.path().join("weather"));
        (Engineer::with_weather(pool(dir), Some(learning)), refits)
    }

    /// The history's lines: the sessions kept
    fn history_lines(dir: &tempfile::TempDir) -> Vec<String> {
        std::fs::read_to_string(dir.path().join("weather").join("history.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// `changing_race()` as a practice with a dry forecast, edited further by `sql`, whose weather
    /// the tool learns from
    fn changing_practice(sql: &str) -> (tempfile::TempDir, Engineer, mpsc::Receiver<()>) {
        let (dir, engineer) = changing_race();
        drop(engineer);
        edit_recording(
            &dir,
            &format!(
                "UPDATE session SET session_type = 'practice', session_number = 1;
                 INSERT INTO forecast (generation, session_type, session_fraction, sky, rain_chance)
                 VALUES (1, 'practice', 0.0, 1, 0.0), (1, 'practice', 1.0, 1, 0.0);
                 {sql}"
            ),
        );
        let (engineer, refits) = learning_tool(&dir);
        (dir, engineer, refits)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_end_writes_history() {
        let (dir, engineer, refits) = changing_practice("");
        assert_eq!(complete_laps(&engineer).await, 3.0);
        assert!(
            history_lines(&dir).is_empty(),
            "learned before the session ended"
        );

        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        query(&engineer, "SELECT 1").await;
        let lines = history_lines(&dir);
        assert_eq!(lines.len(), 1);
        let log: history::SessionLog = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(log.session_type, "practice");
        assert!(log.levels.iter().any(|&(_, level)| level > 0));
        assert_eq!(refits.try_iter().count(), 1);
        // The qualifying has no cars loaded: nothing to learn from as the tool ends
        drop(engineer);
        assert_eq!(history_lines(&dir).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_left_by_loading_another_event_is_learned() {
        let (dir, engineer, _refits) = changing_practice("");
        assert_eq!(complete_laps(&engineer).await, 3.0);
        // LMU loading another event: every row deleted, and a new epoch begun in the same breath
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::clear_tables(&conn, Some(i64::MAX)).unwrap();
        drop(conn);
        query(&engineer, "SELECT 1").await;
        // As read at the last lap start
        assert_eq!(history_lines(&dir).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_its_forecast_is_not_learned() {
        let (dir, engineer, _refits) = changing_practice("DELETE FROM forecast;");
        assert_eq!(complete_laps(&engineer).await, 3.0);
        drop(engineer);
        assert!(history_lines(&dir).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_read_as_over_is_learned_from_at_once() {
        let (dir, engineer, _refits) = changing_practice(
            "UPDATE session SET phase = 'over' WHERE id = (SELECT MAX(id) FROM session);",
        );
        assert_eq!(complete_laps(&engineer).await, 3.0);
        assert_eq!(history_lines(&dir).len(), 1);
        drop(engineer);
        assert_eq!(history_lines(&dir).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_engineer_saves_the_session() {
        let (dir, engineer, _refits) = changing_practice("");
        assert_eq!(complete_laps(&engineer).await, 3.0);
        assert!(history_lines(&dir).is_empty());
        drop(engineer);
        assert_eq!(history_lines(&dir).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_weather_dir_no_learning() {
        let (dir, engineer) = changing_race();
        drop(engineer);
        edit_recording(
            &dir,
            "UPDATE session SET session_type = 'practice', session_number = 1;
             INSERT INTO forecast (generation, session_type, session_fraction, sky, rain_chance)
             VALUES (1, 'practice', 0.0, 1, 0.0);",
        );
        let engineer = weather_tool(&dir);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM weather_now").await,
            1.0
        );
        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        query(&engineer, "SELECT 1").await;
        drop(engineer);
        assert!(!dir.path().join("weather").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wheel_stats_read_the_tyres_inner_to_outer() {
        let (_dir, engineer) = race();
        let rows = query(
            &engineer,
            "SELECT wheel_name, ROUND(inner_avg_c - outer_avg_c), ROUND(optimal_c), ROUND(life_start_pct) \
             FROM lap_wheel_stats WHERE vehicle_id = 1 AND lap = 1 ORDER BY wheel",
        )
        .await;
        assert_eq!(rows.len(), 4);
        // The left edge is the hot one: outside on a left tyre, inside on a right tyre
        assert_eq!(rows[0], ["\"FL\"", "-8", "85", "100"]);
        assert_eq!(rows[3], ["\"RR\"", "8", "85", "100"]);
    }

    /// A lap's carcass temperature is the mean of its live readings: not the garage's 0 K, nor a
    /// simulator's last reading
    #[tokio::test(flavor = "multi_thread")]
    async fn wheel_stats_average_the_live_carcass_temperatures() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE telemetry_wheel SET tire_carcass_temperature = 103;
             UPDATE telemetry_wheel SET tire_carcass_temperature = -273.15 \
                 WHERE wheel = 1 OR telemetry_id % 3 = 0;
             UPDATE telemetry_wheel SET tire_carcass_temperature = 0 WHERE wheel = 2;
             UPDATE telemetry_wheel SET tire_reading_time = 0 WHERE wheel = 3;",
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let rows = query(
            &engineer,
            "SELECT wheel_name, carcass_avg_c FROM lap_wheel_stats \
             WHERE vehicle_id = 1 AND lap = 1 ORDER BY wheel",
        )
        .await;
        assert_eq!(rows[0], ["\"FL\"", "103"]);
        assert_eq!(rows[1], ["\"FR\"", "NULL"]);
        assert_eq!(rows[2], ["\"RL\"", "NULL"]);
        assert_eq!(rows[3], ["\"RR\"", "NULL"]);
    }

    /// Each wheel's grip force is the lap's mean of its lateral and longitudinal forces combined;
    /// a sim without them leaves it empty
    #[tokio::test(flavor = "multi_thread")]
    async fn wheel_stats_carry_each_wheels_grip_force() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE telemetry_wheel SET lateral_force = NULL, longitudinal_force = NULL;
             UPDATE telemetry_wheel SET lateral_force = 3000, longitudinal_force = -4000 \
                 WHERE wheel = 0;",
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let rows = query(
            &engineer,
            "SELECT wheel_name, ROUND(grip_force_avg_n) FROM lap_wheel_stats \
             WHERE vehicle_id = 1 AND lap = 1 ORDER BY wheel",
        )
        .await;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], ["\"FL\"", "5000"]);
        assert_eq!(rows[3], ["\"RR\"", "NULL"]);
    }

    /// Tread left and carcass temperatures from a reading the simulator updates now and then are
    /// that reading's, with its age, and no lap's wear; the garage's cold pressures are apart from
    /// the running ones.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_last_tyre_reading_has_its_age_and_is_no_laps_wear() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE telemetry_wheel SET tire_wear = 0.97, tire_carcass_temperature = 80,
                 tire_cold_pressure = 172,
                 tire_reading_time = (SELECT MIN(session_time) FROM telemetry);",
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let rows = query(
            &engineer,
            "SELECT wheel_name, ROUND(life_left_pct), stint_wear_pct_per_lap, ROUND(carcass_c), \
                    reading_age_s = (SELECT session_time_s - (SELECT MIN(session_time) FROM telemetry) \
                                     FROM race_state), \
                    ROUND(pressure_kpa), ROUND(cold_pressure_kpa) \
             FROM wheels_now WHERE vehicle_id = 1 ORDER BY wheel",
        )
        .await;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], ["\"FL\"", "97", "NULL", "80", "1", "170", "172"]);
        let rows = query(
            &engineer,
            "SELECT COUNT(life_start_pct), COUNT(life_end_pct), COUNT(*) FROM lap_wheel_stats \
             WHERE vehicle_id = 1",
        )
        .await;
        assert_eq!(rows[0][..2], ["0", "0"]);
        assert_ne!(rows[0][2], "0");

        // Live wheels have no age
        let (_dir, engineer) = race();
        let rows = query(
            &engineer,
            "SELECT COUNT(reading_age_s), COUNT(cold_pressure_kpa), COUNT(life_left_pct) \
             FROM wheels_now WHERE vehicle_id = 1",
        )
        .await;
        assert_eq!(rows[0], ["0", "0", "4"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn corner_passes_add_up_to_the_lap() {
        let (_dir, engineer) = shifted_ring();
        let rows = query(
            &engineer,
            "SELECT turn_index, turn_name FROM corner_passes WHERE vehicle_id = 1 AND lap = 2 GROUP BY turn_index ORDER BY turn_index",
        )
        .await;
        assert_eq!(rows.len(), 5, "{rows:?}");
        // Counted from 1, as the track numbers its turns
        for (n, row) in (1..).zip(&rows) {
            assert_eq!(row[0], n.to_string(), "{rows:?}");
            assert!(row[1].contains(&format!("T{n}")), "{rows:?}");
        }
        let wheels = query(
            &engineer,
            "SELECT MIN(turn_index), MAX(turn_index) FROM corner_pass_wheels WHERE lap = 2",
        )
        .await;
        assert_eq!(wheels[0], ["1", "5"]);
        let total = number(
            &engineer,
            "SELECT SUM(total_s) FROM corner_passes WHERE vehicle_id = 1 AND lap = 2",
        )
        .await;
        let lap = number(
            &engineer,
            "SELECT time_s + 0 FROM lap_stats WHERE vehicle_id = 1 AND lap = 2",
        )
        .await;
        assert!((total - lap).abs() < 0.01, "{total} {lap}");
        // Braking 100 m before each apex, and the apex where the car is slowest
        let (brake, speed, at) = (
            number(
                &engineer,
                "SELECT brake_m_before_apex FROM corner_passes WHERE lap = 2 AND turn_index = 1",
            )
            .await,
            number(
                &engineer,
                "SELECT min_speed_kmh FROM corner_passes WHERE lap = 2 AND turn_index = 1",
            )
            .await,
            number(
                &engineer,
                "SELECT min_speed_at_m FROM corner_passes WHERE lap = 2 AND turn_index = 1",
            )
            .await,
        );
        assert!((brake - 100.0).abs() < 10.0, "{brake}");
        assert!((speed - 72.0).abs() < 3.0, "{speed}");
        assert!((at - 300.0).abs() < 10.0, "{at}");
    }

    fn lap_with(pit: bool, refuelled: bool, wear: (f64, f64)) -> Lap {
        Lap {
            lap: 1,
            first_id: 0,
            last_id: 0,
            start: None,
            end: None,
            time: None,
            complete: true,
            invalid: false,
            pit,
            refuelled,
            contact: false,
            green: !pit && !refuelled,
            impact: None,
            track_limit_steps: None,
            top_speed: None,
            fuel_start: None,
            fuel_end: None,
            fuel_used: None,
            energy_start: None,
            energy_end: None,
            energy_used: None,
            gap_ahead_end: None,
            gap_behind_end: None,
            min_gap_ahead: None,
            close_ahead_share: None,
            slower_cars_lapped: 0,
            faster_cars_passed_by: 0,
            same_class_close: false,
            corner_same_class_close: false,
            wear_start: [Some(wear.0); 4],
            wear_end: [Some(wear.1); 4],
            pit_span: None,
        }
    }

    #[test]
    fn representative_laps_prefer_clean_but_keep_invalidated_fallbacks() {
        let mut clean = lap_with(false, false, (1.0, 0.9));
        clean.lap = 2;
        clean.time = Some(105.0);
        let mut invalid = clean.clone();
        invalid.lap = 3;
        invalid.invalid = true;
        invalid.time = Some(100.0);
        let mut pit = clean.clone();
        pit.lap = 4;
        pit.green = false;
        pit.pit = true;
        pit.time = Some(90.0);
        let laps = [invalid.clone(), pit, clean];
        assert_eq!(
            best_laps(&laps)
                .iter()
                .map(|lap| lap.lap)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(best_lap(&[invalid]).unwrap().lap, 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reference_trace_uses_invalidated_only_when_no_clean_trace_is_usable() {
        let (dir, _engineer) = race();
        let conn = super::super::tests::open_recording(dir.path());
        let mut invalid = lap_with(false, false, (1.0, 0.9));
        invalid.lap = 3;
        invalid.start = Some(0.0);
        invalid.time = Some(100.0);
        invalid.first_id = 1;
        invalid.last_id = 400;
        invalid.invalid = true;
        let mut missing = invalid.clone();
        missing.lap = 2;
        missing.invalid = false;
        missing.first_id = 999999;
        missing.last_id = 999999;
        let laps = [missing.clone(), invalid.clone()];
        assert_eq!(
            best_seen_lap(&conn, 1, &laps, 1000.0, true)
                .unwrap()
                .unwrap()
                .0
                .lap,
            3
        );
        assert!(
            best_seen_lap(&conn, 1, &laps, 1000.0, false)
                .unwrap()
                .is_none()
        );

        let mut no_zones = invalid.clone();
        no_zones.invalid = false;
        no_zones.lap = 2;
        no_zones.first_id = 401;
        no_zones.last_id = 800;
        no_zones.start = Some(100.0);
        conn.execute(
            "UPDATE telemetry SET brake = 0 WHERE vehicle_id = 1 AND lap = 2",
            [],
        )
        .unwrap();
        let laps = [no_zones, invalid.clone()];
        assert!(
            best_seen_lap(&conn, 1, &laps, 1000.0, true)
                .unwrap()
                .unwrap()
                .0
                .invalid
        );

        let mut clean = invalid.clone();
        clean.lap = 5;
        clean.invalid = false;
        clean.time = Some(101.0);
        // Exhaust usable clean candidates before falling back, rather than stopping after
        // the first few clean laps have missing recordings.
        let laps = [missing.clone(), missing.clone(), missing, invalid, clean];
        assert_eq!(
            best_seen_lap(&conn, 1, &laps, 1000.0, true)
                .unwrap()
                .unwrap()
                .0
                .lap,
            5
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clean_evidence_replaces_an_invalidated_braking_zone_layout_once() {
        let (dir, original) = race();
        drop(original);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(TABLES).unwrap();
        conn.execute("UPDATE telemetry SET brake = CASE WHEN lap_distance BETWEEN 100 AND 145 THEN 1 ELSE 0 END WHERE vehicle_id = 1 AND lap = 1", []).unwrap();
        let mut invalid = lap_with(false, false, (1.0, 0.9));
        invalid.invalid = true;
        invalid.first_id = 1;
        invalid.last_id = 400;
        invalid.start = Some(0.0);
        invalid.time = Some(100.0);
        let car = |laps| Car {
            finished: laps,
            ..Car::default()
        };
        let mut second_invalid = invalid.clone();
        second_invalid.lap = 2;
        second_invalid.first_id = 401;
        second_invalid.last_id = 800;
        second_invalid.start = Some(100.0);
        let mut stream = Stream {
            player: Some(1),
            cars: BTreeMap::from([(1, car(vec![invalid.clone(), second_invalid.clone()]))]),
            ..Stream::default()
        };
        stream.find_braking_zones(&conn).unwrap();
        assert!(stream.zones_from_fallback);
        let fallback = stream.layout.as_ref().unwrap().corners[0].start;
        // Replaying the same invalid evidence doesn't regenerate/rewind the layout.
        stream.cars.insert(1, car(vec![invalid.clone()]));
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.cars[&1].finished.len(), 1);
        let mut clean = invalid.clone();
        clean.invalid = false;
        clean.lap = 3;
        clean.first_id = 801;
        clean.last_id = 1200;
        clean.start = Some(200.0);
        stream
            .cars
            .insert(1, car(vec![invalid, second_invalid, clean]));
        stream.find_braking_zones(&conn).unwrap();
        assert!(!stream.zones_from_fallback);
        assert!(stream.layout.as_ref().unwrap().corners[0].start > fallback + 100.0);
        assert!(stream.cars.is_empty());
        // A clean-sourced layout stays stable after the rebuild.
        stream.find_braking_zones(&conn).unwrap();
        assert!(!stream.zones_from_fallback);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lap_end_gap_of_zero_is_to_no_car() {
        let (dir, original) = race();
        drop(original);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE telemetry SET gap_to_place_ahead = 0.0, gap_to_place_behind = 1.5 \
             WHERE vehicle_id = 1;",
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let gaps = query(
            &engineer,
            "SELECT gap_ahead_end_s IS NULL, gap_behind_end_s FROM lap_stats \
             WHERE vehicle_id = 1 AND lap = 1",
        )
        .await;
        assert_eq!(gaps, [["1", "1.5"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalidated_laps_still_supply_corners_without_a_track_description() {
        let (dir, original) = race();
        drop(original);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE telemetry SET lap_invalidated = 1", [])
            .unwrap();
        let engineer = reopen(&dir);
        let passes = query(
            &engineer,
            "SELECT lap, lap_invalid FROM corner_passes WHERE vehicle_id = 1 ORDER BY lap",
        )
        .await;
        assert_eq!(passes, [["1", "1"], ["2", "1"], ["3", "1"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lap_without_an_official_time_is_invalid() {
        let (dir, original) = race();
        drop(original);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(
            "UPDATE session SET session_type = 'practice';
             UPDATE standings SET lap_time_counts = 1, phase = 'green', finish_status = 'none';
             UPDATE standings SET last_lap_time = NULL WHERE vehicle_id = 1 AND laps_completed = 2;",
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let laps = query(
            &engineer,
            "SELECT lap, invalid, official_time_s FROM lap_stats \
             WHERE vehicle_id = 1 AND complete = 1 ORDER BY lap",
        )
        .await;
        assert_eq!(
            laps,
            [
                ["1", "0", "100 (1:40.0)"],
                ["2", "1", "NULL"],
                ["3", "0", "100 (1:40.0)"],
            ]
        );
        let passes = query(
            &engineer,
            "SELECT lap, lap_invalid FROM corner_passes WHERE vehicle_id = 1 ORDER BY lap",
        )
        .await;
        assert_eq!(passes, [["1", "0"], ["2", "1"], ["3", "0"]]);
    }

    /// A car's own phase is the session's, or a flag shown to it while the session is green
    #[tokio::test(flavor = "multi_thread")]
    async fn lap_started_under_a_blue_or_local_yellow_is_line_checked() {
        for phase in ["under_blue", "under_yellow"] {
            let (dir, original) = race();
            drop(original);
            let conn = super::super::tests::open_recording(dir.path());
            conn.execute_batch(&format!(
                "UPDATE session SET session_type = 'practice';
                 UPDATE standings SET lap_time_counts = 1, phase = '{phase}', finish_status = 'none';
                 UPDATE standings SET last_lap_time = NULL WHERE vehicle_id = 1 AND laps_completed = 2;",
            ))
            .unwrap();
            drop(conn);
            let engineer = reopen(&dir);
            let laps = query(
                &engineer,
                "SELECT lap, invalid FROM lap_stats WHERE vehicle_id = 1 AND complete = 1 ORDER BY lap",
            )
            .await;
            assert_eq!(laps, [["1", "0"], ["2", "1"], ["3", "0"]], "{phase}");
        }
    }

    /// Car 1's lap 1 (from 100 s, 100 s long) and a corner pass of it, once the standings have
    /// `rows` of it in a session of `session_type`: (session time, laps completed, last lap time,
    /// lap time counts). Whether the lap and the pass are invalid.
    fn line_checked(
        session_type: &str,
        pit: bool,
        rows: &[(f64, i64, Option<f64>, Option<bool>)],
    ) -> (i64, i64) {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute(
            "INSERT INTO session (epoch, session_time, session_type) VALUES (1, 0, ?)",
            [session_type],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, invalid, pit) \
             VALUES (1, 1, 100, 100, 1, 0, ?)",
            [pit],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO corner_passes (vehicle_id, lap, turn_index, turn_name, lap_invalid) \
             VALUES (1, 1, 1, 'T1', 0)",
            [],
        )
        .unwrap();
        // Each row with its lap's start: when the count last changed, as LMU has it
        let mut lap_start = None;
        let mut laps_before = None;
        for &(t, laps, last, counts) in rows {
            if laps_before != Some(laps) {
                lap_start = Some(t);
                laps_before = Some(laps);
            }
            conn.execute(
                "INSERT INTO standings (epoch, session_time, vehicle_id, is_player, \
                 laps_completed, last_lap_time, lap_time_counts, phase, finish_status, \
                 lap_start_time) VALUES (1, ?, 1, 1, ?, ?, ?, 'green', 'none', ?)",
                params![t, laps, last, counts, lap_start],
            )
            .unwrap();
        }
        let mut stream = Stream::default();
        while stream.read_standings(&conn).unwrap() {}
        let invalid = |sql| scalar::<i64>(&conn, sql, []).unwrap().unwrap();
        (
            invalid("SELECT invalid FROM lap_stats"),
            invalid("SELECT lap_invalid FROM corner_passes"),
        )
    }

    /// Lap 1 seen from its start, ending at 200 s with no time, and a row a while after
    fn untimed(counts: Option<bool>) -> [(f64, i64, Option<f64>, Option<bool>); 4] {
        [
            (50.0, 0, None, counts),
            (100.0, 1, Some(99.0), counts),
            (200.0, 2, None, counts),
            (204.0, 2, None, counts),
        ]
    }

    #[test]
    fn untimed_lap_is_invalid_once_its_time_cant_come() {
        let mut rows = untimed(Some(true)).to_vec();
        assert_eq!(line_checked("practice", false, &rows), (1, 1));
        // Not before then: it may still come
        rows.pop();
        assert_eq!(line_checked("practice", false, &rows), (0, 0));
    }

    #[test]
    fn pit_lap_without_an_official_time_is_not_invalid() {
        assert_eq!(line_checked("practice", true, &untimed(Some(true))), (0, 0));
    }

    #[test]
    fn time_arriving_a_row_late_is_valid() {
        let mut rows = untimed(Some(true));
        rows[3] = (200.4, 2, Some(100.0), Some(true));
        let mut rows = rows.to_vec();
        rows.push((204.0, 2, Some(100.0), Some(true)));
        assert_eq!(line_checked("practice", false, &rows), (0, 0));
    }

    #[test]
    fn no_line_check_without_lap_time_counts() {
        assert_eq!(line_checked("practice", false, &untimed(None)), (0, 0));
    }

    #[test]
    fn the_last_laps_time_still_showing_at_the_count_is_not_this_ones() {
        let rows = [
            (50.0, 0, None, Some(true)),
            (100.0, 1, Some(99.0), Some(true)),
            (200.0, 2, Some(99.0), Some(true)),
            (200.4, 2, None, Some(true)),
            (204.0, 2, None, Some(true)),
        ];
        assert_eq!(line_checked("practice", false, &rows), (1, 1));
    }

    #[test]
    fn another_cars_first_lap_in_the_slot_is_not_line_checked() {
        let rows = [
            (50.0, 3, None, Some(true)),
            (100.0, 0, None, Some(true)),
            (200.0, 1, None, Some(true)),
            (204.0, 1, None, Some(true)),
        ];
        assert_eq!(line_checked("practice", false, &rows), (0, 0));
    }

    #[test]
    fn braking_zones_wait_for_the_lines_verdict() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let mut lap = lap_with(false, false, (1.0, 0.9));
        lap.start = Some(100.0);
        lap.time = Some(100.0);
        let mut stream = Stream {
            player: Some(1),
            cars: BTreeMap::from([(
                1,
                Car {
                    finished: vec![lap],
                    ..Car::default()
                },
            )]),
            awaiting: HashMap::from([(1, 200.0)]),
            ..Stream::default()
        };
        // Not from a lap that may yet turn out lost
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.zones_from, None);
        stream.settle_untimed(&conn, 204.0).unwrap();
        assert!(stream.cars[&1].finished[0].invalid);
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.zones_from, Some((1, 1)));
    }

    #[test]
    fn quicks_last_lap_has_no_verdict_while_the_line_may_cancel_it() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player) VALUES (1, 1);
             INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, official_time_s, complete,
                 invalid, pit) VALUES (1, 1, 0, 100.2, 100.0, 1, 0, 0),
                 (1, 2, 100, 99.0, NULL, 1, 0, 0), (1, 3, 199, 30.0, NULL, 0, 0, 0);",
        )
        .unwrap();
        // The lap's end awaits its official time
        let stream = Stream {
            awaiting: HashMap::from([(1, 199.0)]),
            ..Stream::default()
        };
        let lap = last_lap(&conn, &stream).unwrap().unwrap();
        assert_eq!(
            (lap.vehicle, lap.lap, lap.time_s, lap.invalid),
            (1, 2, Some(99.0), None)
        );
        // Settled
        let lap = last_lap(&conn, &Stream::default()).unwrap().unwrap();
        assert_eq!(lap.invalid, Some(false));
        conn.execute("UPDATE lap_stats SET invalid = 1 WHERE lap = 2", [])
            .unwrap();
        let lap = last_lap(&conn, &Stream::default()).unwrap().unwrap();
        assert_eq!(lap.invalid, Some(true));
    }

    #[test]
    fn braking_zones_wait_for_a_judged_laps_count() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let mut lap = lap_with(false, false, (1.0, 0.9));
        lap.lap = 1;
        lap.start = Some(100.0);
        lap.time = Some(100.0);
        // The telemetry's finished lap 1, its count not yet in the standings
        let mut stream = Stream {
            player: Some(1),
            cars: BTreeMap::from([(
                1,
                Car {
                    finished: vec![lap],
                    ..Car::default()
                },
            )]),
            judged: HashSet::from([1]),
            laps_completed: HashMap::from([(1, (1, 100.0))]),
            ..Stream::default()
        };
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.zones_from, None);
        // Counted, and settled
        stream.laps_completed.insert(1, (2, 200.0));
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.zones_from, Some((1, 1)));
    }

    #[test]
    fn the_last_laps_time_still_showing_after_the_count_is_not_this_ones() {
        let rows = [
            (50.0, 0, None, Some(true)),
            (100.0, 1, Some(99.0), Some(true)),
            (200.0, 2, Some(99.0), Some(true)),
            (200.2, 2, Some(99.0), Some(false)),
            (200.4, 2, None, Some(false)),
            (204.0, 2, None, Some(false)),
        ];
        assert_eq!(line_checked("practice", false, &rows), (1, 1));
    }

    #[test]
    fn the_verdict_comes_with_the_telemetry_without_waiting_for_standings() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, invalid, pit) \
             VALUES (1, 1, 100, 100, 1, 0, 0)",
            [],
        )
        .unwrap();
        let mut stream = Stream {
            awaiting: HashMap::from([(1, 200.0)]),
            ..Stream::default()
        };
        // Telemetry 5 s past the line, no standings row since
        stream.settle_from_telemetry(&conn, Some(205.0)).unwrap();
        let invalid = scalar::<i64>(&conn, "SELECT invalid FROM lap_stats", []).unwrap();
        assert_eq!(invalid, Some(1));
    }

    #[test]
    fn a_lap_begun_unrecorded_is_not_line_checked() {
        // A replay (not recorded) spans lap 1's start: the first row after has its count changed,
        // but the lap began long before
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute(
            "INSERT INTO session (epoch, session_time, session_type) VALUES (1, 0, 'practice')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, invalid, pit) \
             VALUES (1, 1, 100, 100, 1, 0, 0)",
            [],
        )
        .unwrap();
        for (t, laps, start) in [
            (50.0, 0, 0.0),
            (150.0, 1, 100.0),
            (200.0, 2, 200.0),
            (204.0, 2, 200.0),
        ] {
            conn.execute(
                "INSERT INTO standings (epoch, session_time, vehicle_id, is_player, \
                 laps_completed, lap_start_time, lap_time_counts, phase, finish_status) \
                 VALUES (1, ?, 1, 1, ?, ?, 1, 'green', 'none')",
                params![t, laps, start],
            )
            .unwrap();
        }
        let mut stream = Stream::default();
        while stream.read_standings(&conn).unwrap() {}
        let invalid = scalar::<i64>(&conn, "SELECT invalid FROM lap_stats", []).unwrap();
        assert_eq!(invalid, Some(0));
    }

    #[test]
    fn any_cars_verdict_can_be_pending() {
        let stream = Stream {
            player: Some(1),
            awaiting: HashMap::from([(2, 200.0)]),
            ..Stream::default()
        };
        assert!(!stream.verdict_pending(1));
        assert!(stream.verdict_pending(2));
    }

    #[test]
    fn another_car_in_the_slot_is_no_lap_end() {
        // Lap 1 (100 to 200 s) driven from its start, then someone else takes the slot over
        let rows = [
            (50.0, 0, None, Some(true)),
            (100.0, 1, Some(99.0), Some(true)),
            (200.0, 0, None, Some(true)),
            (204.0, 0, None, Some(true)),
        ];
        assert_eq!(line_checked("practice", false, &rows), (0, 0));
    }

    #[test]
    fn no_line_check_in_races() {
        assert_eq!(line_checked("race", false, &untimed(Some(true))), (0, 0));
    }

    #[test]
    fn first_lap_seen_is_not_line_checked() {
        let rows = [
            (150.0, 1, None, Some(true)),
            (200.0, 2, None, Some(true)),
            (204.0, 2, None, Some(true)),
        ];
        assert_eq!(line_checked("practice", false, &rows), (0, 0));
    }

    #[test]
    fn invalidation_updates_corners_already_written_on_the_current_lap() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let mut stream = Stream {
            player: Some(1),
            layout: Some(layout(
                vec![Turn {
                    label: "T1".into(),
                    direction: None,
                    scale: None,
                    start: 450.0,
                    apex: 500.0,
                    end: 550.0,
                }],
                2000.0,
                TRACK_DATA,
            )),
            ..Stream::default()
        };
        let samples = partial(1900.0);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let invalid = || scalar::<i64>(&conn, "SELECT lap_invalid FROM corner_passes", []).unwrap();
        assert_eq!(invalid(), Some(0));
        let mut late = *samples.last().unwrap();
        late.id += 1;
        late.session_time = late.session_time.map(|t| t + 0.1);
        late.lap_distance = Some(1905.0);
        late.invalid = true;
        stream.apply_telemetry(&conn, &[late]).unwrap();
        assert_eq!(invalid(), Some(1));
    }

    /// Laps of 100 s from lap 1, each `(pit, refuelled)`.
    fn spans_of(laps: &[(bool, bool)]) -> Vec<LapSpan> {
        laps.iter()
            .zip(1..)
            .map(|((pit, refuelled), lap)| LapSpan {
                lap,
                start: Some((lap - 1) as f64 * 100.0),
                end: Some(lap as f64 * 100.0),
                stopped: *pit || *refuelled,
            })
            .collect()
    }

    fn spell(driver: i64, first: f64, last: f64) -> Run {
        Run {
            driver,
            first,
            last,
            standing_id: Some((first * 10.0) as i64),
        }
    }

    fn stints_of(spans: &[LapSpan], runs: &[Run]) -> Vec<Segment> {
        numbered(1, segment(spans, runs), &mut StintIds::default())
    }

    /// Each lap's stint number, 0 across the start of one.
    fn numbers(stints: &[Segment], spans: &[LapSpan]) -> Vec<i64> {
        spans
            .iter()
            .map(|span| match place(stints, span.lap, span.start, span.end) {
                Place::Stint(i) => stints[i].number,
                Place::Across => 0,
                Place::Unknown => -1,
            })
            .collect()
    }

    /// A car at 60 m/s round a 2000 m lap, every 5 m from `from` m on: `laps` of (lap number, how
    /// far it's driven to under it, when its timer started given a row's time and lap distance).
    type DrivenLap<'a> = (i64, f64, &'a dyn Fn(f64, f64) -> Option<f64>);

    fn driven(from: f64, laps: &[DrivenLap]) -> Vec<Sample> {
        let mut samples = Vec::new();
        let mut travelled = 0.0;
        let mut d = from;
        for (lap, end, start) in laps {
            while d <= *end {
                let t = travelled / 60.0;
                let mut sample = partial(0.0)[0];
                sample.id = samples.len() as i64 + 1;
                sample.session_time = Some(t);
                sample.lap = Some(*lap);
                sample.lap_start = start(t, d % 2000.0);
                sample.lap_distance = Some(d % 2000.0);
                sample.fuel = Some(50.0 - travelled / 1000.0);
                samples.push(sample);
                travelled += 5.0;
                d += 5.0;
            }
        }
        samples
    }

    fn stream_with(turns: Vec<Turn>) -> (Connection, Stream) {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let stream = Stream {
            player: Some(1),
            layout: Some(layout(turns, 2000.0, TRACK_DATA)),
            ..Stream::default()
        };
        (conn, stream)
    }

    fn turn_at(apex: f64) -> Turn {
        Turn {
            label: format!("T{apex}"),
            direction: None,
            scale: None,
            start: apex - 50.0,
            apex,
            end: apex + 50.0,
        }
    }

    #[test]
    fn rows_before_a_laps_timer_starts_arent_the_laps() {
        // Out on track from 1400 m under lap 1's number before its timer starts at 1850 m: then
        // round to the line, a whole lap, and into lap 2
        let timer = 450.0 / 60.0;
        let lap_2 = (450.0 + 150.0 + 2000.0) / 60.0;
        let samples = driven(
            1400.0,
            &[
                (1, 3995.0, &|t, _| (t >= timer).then_some(timer)),
                (2, 4300.0, &|_, _| Some(lap_2)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![turn_at(1700.0)]);
        // A row at a time, as the recording's followed
        for sample in &samples {
            stream.apply_telemetry(&conn, &[*sample]).unwrap();
        }
        let first_timed = samples
            .iter()
            .find(|sample| sample.lap_start.is_some())
            .unwrap();

        let lap = &stream.cars[&1].finished[0];
        assert_eq!(lap.first_id, first_timed.id);
        assert_eq!(lap.start, Some(timer));
        assert_eq!(lap.fuel_start, first_timed.fuel);
        assert!(
            !lap.green,
            "the run to the line isn't a representative pace lap"
        );
        let rows = samples
            .iter()
            .filter(|sample| (lap.first_id..=lap.last_id).contains(&sample.id))
            .copied()
            .collect::<Vec<_>>();
        let trace = Trace::build(&rows, lap.start, lap.time, 2000.0);
        assert!(trace.ok, "the full circuit still supplies corner geometry");
        assert!((trace.time_at(0.0) - 600.0 / 60.0).abs() < 0.01);
        assert!((trace.span(0.0, 100.0) - 100.0 / 60.0).abs() < 0.01);
        assert!((trace.time_at(2000.0) - lap_2).abs() < 0.01);

        // The turn passed before the timer started isn't the lap's pass of it: that one's left at
        // its exit after 350 m, the lap's after 600 m to the line and 1750 m more
        let passes = conn
            .prepare(
                "SELECT first_id, exited_at_s FROM corner_passes WHERE vehicle_id = 1 AND lap = 1",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(passes.len(), 1, "{passes:?}");
        assert!(passes[0].0 >= first_timed.id, "{passes:?}");
        assert!((passes[0].1 - 2350.0 / 60.0).abs() < 0.1, "{passes:?}");

        // All of it in one go reads the same
        let (conn, mut stream) = stream_with(vec![turn_at(1700.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        assert_eq!(stream.cars[&1].finished[0].first_id, first_timed.id);
    }

    #[test]
    fn an_opening_lap_supplies_geometry_without_becoming_a_pace_reference() {
        for timed_distance in [1700.0, 1850.0] {
            let timer = (timed_distance - 1400.0) / 60.0;
            let next = 2600.0 / 60.0;
            let mut samples = driven(
                1400.0,
                &[
                    (1, 3995.0, &|t, _| (t >= timer).then_some(timer)),
                    (2, 4300.0, &|_, _| Some(next)),
                ],
            );
            let (conn, mut stream) = stream_with(vec![]);
            stream.layout = None;
            conn.execute("INSERT INTO session (track_length) VALUES (2000)", [])
                .unwrap();
            for sample in &mut samples {
                let d = sample.lap_distance.unwrap();
                sample.brake = Some(if (100.0..200.0).contains(&d) {
                    1.0
                } else {
                    0.0
                });
                sample.speed = Some(20.0 + (d - 250.0).abs().min(40.0));
                conn.execute(
                    "INSERT INTO telemetry (id, vehicle_id, is_player, session_time, lap, lap_start_time, lap_distance, in_pit_lane, lap_invalidated, speed, brake, throttle, gear) VALUES (?, 1, 1, ?, ?, ?, ?, 0, 0, ?, ?, ?, ?)",
                    params![sample.id, sample.session_time, sample.lap, sample.lap_start,
                        sample.lap_distance, sample.speed, sample.brake, sample.throttle, sample.gear],
                ).unwrap();
            }
            stream.apply_telemetry(&conn, &samples).unwrap();
            assert!(!stream.cars[&1].finished[0].green);
            stream.find_braking_zones(&conn).unwrap();
            let layout = stream.layout.unwrap();
            assert_eq!(layout.source, "braking zones");
            assert_eq!(layout.corners.len(), 1);
            assert_eq!(layout.corners[0].apex, 250.0);
        }
    }

    #[test]
    fn an_opening_laps_braking_zones_give_way_to_a_green_laps() {
        let timer = 450.0 / 60.0;
        let mut samples = driven(
            1400.0,
            &[
                (1, 3995.0, &|t, _| (t >= timer).then_some(timer)),
                (2, 5995.0, &|_, _| Some(2600.0 / 60.0)),
                (3, 6300.0, &|_, _| Some(4600.0 / 60.0)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![]);
        stream.layout = None;
        conn.execute("INSERT INTO session (track_length) VALUES (2000)", [])
            .unwrap();
        for sample in &mut samples {
            let d = sample.lap_distance.unwrap();
            // Lap 1 brakes for 250 m, lap 2 for 1050 m
            let apex = if sample.lap == Some(1) { 250.0 } else { 1050.0 };
            sample.brake = Some(if (apex - 150.0..apex - 50.0).contains(&d) {
                1.0
            } else {
                0.0
            });
            sample.speed = Some(20.0 + (d - apex).abs().min(40.0));
            conn.execute(
                "INSERT INTO telemetry (id, vehicle_id, is_player, session_time, lap, lap_start_time, lap_distance, in_pit_lane, lap_invalidated, speed, brake, throttle, gear) VALUES (?, 1, 1, ?, ?, ?, ?, 0, 0, ?, ?, ?, ?)",
                params![sample.id, sample.session_time, sample.lap, sample.lap_start,
                    sample.lap_distance, sample.speed, sample.brake, sample.throttle, sample.gear],
            ).unwrap();
        }
        // Lap 1 over: its zones are all there is
        let lap_2 = samples.iter().position(|s| s.lap == Some(2)).unwrap();
        stream
            .apply_telemetry(&conn, &samples[..lap_2 + 10])
            .unwrap();
        stream.find_braking_zones(&conn).unwrap();
        assert_eq!(stream.layout.as_ref().unwrap().corners[0].apex, 250.0);
        assert!(stream.zones_from_fallback);
        // Read again from the start, with lap 2 over too
        stream.apply_telemetry(&conn, &samples).unwrap();
        stream.find_braking_zones(&conn).unwrap();
        let layout = stream.layout.as_ref().unwrap();
        assert_eq!(layout.corners.len(), 1);
        assert_eq!(layout.corners[0].apex, 1050.0);
        assert!(!stream.zones_from_fallback);
    }

    #[test]
    fn late_recorded_and_short_opening_approaches_keep_full_geometry() {
        // From just over a second short of the line too
        for (from, start) in [(1700.0, -10.0), (1950.0, -10.0), (1920.0, 0.0)] {
            let next = (4000.0 - from) / 60.0;
            let samples = driven(
                from,
                &[
                    (1, 3995.0, &|_, _| Some(start)),
                    (2, 4300.0, &|_, _| Some(next)),
                ],
            );
            for chunk_size in [1, samples.len()] {
                let (conn, mut stream) = stream_with(vec![turn_at(250.0), turn_at(1500.0)]);
                stream.apply_telemetry(&conn, &samples[..1]).unwrap();
                for chunk in samples[1..].chunks(chunk_size) {
                    stream.apply_telemetry(&conn, chunk).unwrap();
                }
                let lap = &stream.cars[&1].finished[0];
                assert!(!lap.green, "approach from {from}, start {start}");
                let trace = Trace::build(
                    &samples[..lap.last_id as usize],
                    lap.start,
                    lap.time,
                    2000.0,
                );
                assert!(trace.ok);
                let crossing = (2000.0 - from) / 60.0;
                assert!((trace.time_at(0.0) - crossing).abs() < 0.01);
                let entered: f64 = conn
                    .query_row(
                        "SELECT entered_at_s FROM corner_passes WHERE lap = 1 AND turn_index = 1",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!((entered - crossing).abs() < 0.01);
            }
        }
    }

    #[test]
    fn a_late_start_preserves_timed_temperature_rises_across_chunks() {
        let start = 300.0 / 60.0;
        let samples = driven(
            1400.0,
            &[(1, 4005.0, &|t, _| (t >= 1100.0 / 60.0).then_some(start))],
        );
        for with_prestart in [true, false] {
            let samples = samples
                .iter()
                .filter(|s| with_prestart || s.session_time.unwrap() >= start)
                .copied()
                .map(|mut s| {
                    if !with_prestart {
                        s.session_time = s.session_time.map(|t| t - start);
                        s.lap_start = s.lap_start.map(|t| t - start);
                    }
                    s
                })
                .collect::<Vec<_>>();
            for chunk_size in [1, 37, samples.len()] {
                let (conn, mut stream) = stream_with(vec![turn_at(250.0), turn_at(1500.0)]);
                for sample in &samples {
                    conn.execute(
                        "INSERT INTO telemetry (id, vehicle_id) VALUES (?, 1)",
                        [sample.id],
                    )
                    .unwrap();
                    let t = sample.session_time.unwrap() + if with_prestart { 0.0 } else { start };
                    // Pre-start heat must be discarded. The timed rise happens before the start
                    // is reported, then cools before the reporting row: endpoints alone lose it.
                    let brake = if t < start {
                        900.0
                    } else if t < 800.0 / 60.0 {
                        100.0
                    } else if t < 900.0 / 60.0 {
                        300.0
                    } else {
                        200.0
                    };
                    conn.execute(
                        "INSERT INTO telemetry_wheel (telemetry_id, wheel, brake_temperature) VALUES (?, 0, ?)",
                        params![sample.id, brake],
                    ).unwrap();
                }
                for chunk in samples.chunks(chunk_size) {
                    stream.apply_telemetry(&conn, chunk).unwrap();
                }
                let (rise, end): (f64, f64) = conn.query_row(
                    "SELECT brake_rise_c, brake_end_c FROM corner_pass_wheels WHERE vehicle_id = 1 AND lap = 1 AND wheel = 0 AND turn_index = 1",
                    [], |row| Ok((row.get(0)?, row.get(1)?)),
                ).unwrap();
                assert_eq!((rise, end), (200.0, 200.0), "chunk size {chunk_size}");
                let later_rise: f64 = conn.query_row(
                    "SELECT brake_rise_c FROM corner_pass_wheels WHERE vehicle_id = 1 AND lap = 1 AND wheel = 0 AND turn_index = 2",
                    [], |row| row.get(0),
                ).unwrap();
                assert_eq!(later_rise, 0.0, "heat belongs to the first section");
            }
        }
    }

    #[test]
    fn a_timer_started_just_past_the_line_still_finds_a_second_circuit() {
        // Lap 1's timer starts 50 m past the line, and its number holds for another circuit
        let samples = driven(
            50.0,
            &[
                (1, 3995.0, &|_, _| Some(0.0)),
                (2, 4300.0, &|_, _| Some(3950.0 / 60.0)),
            ],
        );
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[0];
            assert!(!lap.green, "two circuits aren't a pace lap");
            let trace = Trace::build(
                &samples[..lap.last_id as usize],
                lap.start,
                lap.time,
                2000.0,
            );
            assert!(trace.ok);
            assert!((trace.time_at(0.0) - 1950.0 / 60.0).abs() < 0.01);
            let entered: Vec<f64> = conn
                .prepare("SELECT entered_at_s FROM corner_passes WHERE lap = 1")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(entered.len(), 1, "chunk size {chunk_size}");
            assert!((entered[0] - 1950.0 / 60.0).abs() < 0.01, "{entered:?}");
        }
    }

    #[test]
    fn a_stale_first_row_in_a_sparse_recording_is_still_an_ordinary_lap() {
        let dense = driven(
            0.0,
            &[
                (1, 1995.0, &|_, _| Some(0.0)),
                (2, 3995.0, &|_, _| Some(2000.0 / 60.0)),
                (3, 4300.0, &|_, _| Some(4000.0 / 60.0)),
            ],
        );
        // Every half second, and lap 2's first row still has lap 1's distance
        let mut samples = dense
            .iter()
            .filter(|sample| sample.lap != Some(2) || (sample.id - 401) % 6 == 0)
            .copied()
            .collect::<Vec<_>>();
        let first = samples.iter().position(|s| s.lap == Some(2)).unwrap();
        samples[first].lap_distance = Some(1995.0);
        let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let lap = &stream.cars[&1].finished[1];
        assert_eq!(lap.lap, 2);
        assert!(lap.green);
    }

    #[test]
    fn several_stale_first_rows_are_still_an_ordinary_lap() {
        let dense = driven(
            0.0,
            &[
                (1, 1995.0, &|_, _| Some(0.0)),
                (2, 3995.0, &|_, _| Some(2000.0 / 60.0)),
                (3, 4300.0, &|_, _| Some(4000.0 / 60.0)),
            ],
        );
        // Lap 2's first half second still has lap 1's distance, advancing
        let mut samples = dense.clone();
        for (k, sample) in samples
            .iter_mut()
            .filter(|s| s.lap == Some(2))
            .take(6)
            .enumerate()
        {
            sample.lap_distance = Some(1970.0 + 5.0 * k as f64);
        }
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[1];
            assert_eq!(lap.lap, 2);
            assert!(lap.green, "chunk size {chunk_size}");
            let rows = samples
                .iter()
                .filter(|s| (lap.first_id..=lap.last_id).contains(&s.id))
                .copied()
                .collect::<Vec<_>>();
            let trace = Trace::build(&rows, lap.start, lap.time, 2000.0);
            assert_eq!(trace.time_at(0.0), 2000.0 / 60.0);
        }
    }

    #[test]
    fn a_stale_row_after_the_first_is_still_an_ordinary_lap() {
        let mut samples = driven(
            0.0,
            &[
                (1, 1995.0, &|_, _| Some(0.0)),
                (2, 3995.0, &|_, _| Some(2000.0 / 60.0)),
                (3, 4300.0, &|_, _| Some(4000.0 / 60.0)),
            ],
        );
        let second = samples.iter().position(|s| s.lap == Some(2)).unwrap() + 1;
        samples[second].lap_distance = Some(1995.0);
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[1];
            assert_eq!(lap.lap, 2);
            assert!(lap.green, "chunk size {chunk_size}");
        }
    }

    #[test]
    fn a_gap_across_the_line_is_judged_by_the_tracks_length() {
        // Timer from 50 m, nothing recorded from 1995 m to 100 m of the next circuit: 100 m is
        // within 5 per cent of the track, not of the furthest row
        let samples = driven(
            50.0,
            &[
                (1, 3995.0, &|_, _| Some(0.0)),
                (2, 4300.0, &|_, _| Some(3950.0 / 60.0)),
            ],
        )
        .into_iter()
        .filter(|s| !(1945.0..2050.0).contains(&(s.session_time.unwrap() * 60.0)))
        .collect::<Vec<_>>();
        for with_layout in [true, false] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            if !with_layout {
                stream.layout = None;
                conn.execute("INSERT INTO session (track_length) VALUES (2000)", [])
                    .unwrap();
            }
            stream.apply_telemetry(&conn, &samples).unwrap();
            let lap = &stream.cars[&1].finished[0];
            assert!(!lap.green, "with layout {with_layout}");
        }
    }

    #[test]
    fn a_stale_first_row_doesnt_hide_a_second_circuit() {
        // Lap 1's timer starts at the line, its first row has the old lap's distance, and its
        // number holds for two circuits
        let mut samples = driven(
            0.0,
            &[
                (1, 3995.0, &|_, _| Some(0.0)),
                (2, 4300.0, &|_, _| Some(4000.0 / 60.0)),
            ],
        );
        samples[0].lap_distance = Some(1995.0);
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[0];
            assert!(!lap.green, "two circuits aren't a pace lap");
            let entered: Vec<f64> = conn
                .prepare("SELECT entered_at_s FROM corner_passes WHERE lap = 1")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(entered.len(), 1, "chunk size {chunk_size}");
            assert!((entered[0] - 2000.0 / 60.0).abs() < 0.01, "{entered:?}");
        }
    }

    #[test]
    fn a_crossing_at_a_rows_time_keeps_the_rise_after_it() {
        // The run to the line ends exactly at the row at 0 m: the rise from it to the next row
        // is the circuit's
        let samples = driven(
            1850.0,
            &[
                (1, 3995.0, &|_, _| Some(0.0)),
                (2, 4300.0, &|_, _| Some(2150.0 / 60.0)),
            ],
        );
        let at_line = samples
            .iter()
            .position(|s| s.lap_distance == Some(0.0))
            .unwrap();
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(250.0)]);
            for (k, sample) in samples.iter().enumerate() {
                conn.execute(
                    "INSERT INTO telemetry (id, vehicle_id) VALUES (?, 1)",
                    [sample.id],
                )
                .unwrap();
                let brake = if k <= at_line { 100.0 } else { 120.0 };
                conn.execute(
                    "INSERT INTO telemetry_wheel (telemetry_id, wheel, brake_temperature) VALUES (?, 0, ?)",
                    params![sample.id, brake],
                )
                .unwrap();
            }
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let rise: f64 = conn
                .query_row(
                    "SELECT brake_rise_c FROM corner_pass_wheels WHERE lap = 1 AND wheel = 0 AND turn_index = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rise, 20.0, "chunk size {chunk_size}");
        }
    }

    #[test]
    fn a_first_row_without_a_time_doesnt_keep_the_rows_before_the_start() {
        let timer = 450.0 / 60.0;
        let mut samples = driven(
            1400.0,
            &[
                (1, 3995.0, &|t, _| (t >= timer).then_some(timer)),
                (2, 4300.0, &|_, _| Some(2600.0 / 60.0)),
            ],
        );
        samples[0].session_time = None;
        let (conn, mut stream) = stream_with(vec![turn_at(1700.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let first_timed = samples.iter().find(|s| s.lap_start.is_some()).unwrap();
        let lap = &stream.cars[&1].finished[0];
        assert_eq!(lap.first_id, first_timed.id);
        assert_eq!(lap.fuel_start, first_timed.fuel);
    }

    #[test]
    fn a_sparse_opening_lap_is_found_without_a_row_at_its_end() {
        // Once a second (60 m), starting a moment after the timer, and never in the lap's last
        // 2 per cent: 1955 m is the furthest row of the circuit
        let timer = 440.0 / 60.0;
        let samples = driven(
            1400.0,
            &[
                (1, 3995.0, &|t, _| (t >= timer).then_some(timer)),
                (2, 4300.0, &|_, _| Some(2600.0 / 60.0)),
            ],
        )
        .into_iter()
        .filter(|sample| (sample.id - 1) % 12 == 7)
        .collect::<Vec<_>>();
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[0];
            assert!(!lap.green);
            let rows = samples
                .iter()
                .filter(|s| (lap.first_id..=lap.last_id).contains(&s.id))
                .copied()
                .collect::<Vec<_>>();
            let trace = Trace::build(&rows, lap.start, lap.time, 2000.0);
            assert!((trace.time_at(0.0) - 600.0 / 60.0).abs() < 0.01);
            let entered: f64 = conn
                .query_row(
                    "SELECT entered_at_s FROM corner_passes WHERE lap = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                (entered - 600.0 / 60.0).abs() < 0.01,
                "chunk size {chunk_size}"
            );
        }
    }

    #[test]
    fn a_row_without_a_distance_doesnt_hide_the_circuit_from_the_live_lap() {
        // Recorded from 1700 m of a lap whose timer started earlier: the run to the line is
        // believable, so the circuit only shows once it's past 1800 m; that row of it has no
        // distance
        let mut samples = driven(1700.0, &[(1, 3995.0, &|_, _| Some(-10.0))]);
        let missing = samples
            .iter()
            .position(|s| s.session_time.unwrap() > 10.0 && s.lap_distance == Some(1800.0))
            .unwrap();
        samples[missing].lap_distance = None;
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(250.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            // The lap's still under way
            let entered: Vec<f64> = conn
                .prepare("SELECT entered_at_s FROM corner_passes WHERE lap = 1")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(entered.len(), 1, "chunk size {chunk_size}");
            assert!((entered[0] - 300.0 / 60.0).abs() < 0.01, "{entered:?}");
        }
    }

    #[test]
    fn a_lap_seen_from_mid_lap_keeps_its_passes_when_its_distance_wraps_first() {
        // Out of the pits at 200 m with the timer starting, the distance wraps before the number
        let samples = driven(
            200.0,
            &[
                (1, 2005.0, &|_, _| Some(0.0)),
                (2, 2300.0, &|_, _| Some(1800.0 / 60.0)),
            ],
        );
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(1500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let passes: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM corner_passes WHERE vehicle_id = 1 AND lap = 1",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(passes, 1, "chunk size {chunk_size}");
        }
    }

    #[test]
    fn a_lap_start_told_late_keeps_the_rows_since_it() {
        // The timer ran from the line, but the first rows didn't say so
        let samples = driven(
            0.0,
            &[
                (1, 1995.0, &|_, d| (d >= 20.0).then_some(0.0)),
                (2, 2300.0, &|_, _| Some(2000.0 / 60.0)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let lap = &stream.cars[&1].finished[0];
        assert_eq!(lap.first_id, 1);
        assert!(lap.green);
    }

    #[test]
    fn a_midway_join_keeps_passes_when_distance_wraps_before_the_counter() {
        let samples = driven(
            700.0,
            &[
                (1, 2005.0, &|_, _| Some(-700.0 / 60.0)),
                (2, 2300.0, &|_, _| Some(1300.0 / 60.0)),
            ],
        );
        for chunk_size in [1, samples.len()] {
            let (conn, mut stream) = stream_with(vec![turn_at(500.0), turn_at(1500.0)]);
            for chunk in samples.chunks(chunk_size) {
                stream.apply_telemetry(&conn, chunk).unwrap();
            }
            let lap = &stream.cars[&1].finished[0];
            assert!(!lap.green);
            let (passes, imprecise): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), MIN(low_precision) FROM corner_passes WHERE vehicle_id = 1 AND lap = 1 AND turn_index = 2",
                [], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!((passes, imprecise), (1, 1));
        }
    }

    #[test]
    fn a_lap_joined_midway_is_still_not_whole() {
        // The timer ran from the line, but the car was only seen from 700 m
        let samples = driven(
            700.0,
            &[
                (1, 1995.0, &|_, _| Some(-700.0 / 60.0)),
                (2, 2300.0, &|_, _| Some(1300.0 / 60.0)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![turn_at(500.0)]);
        stream.apply_telemetry(&conn, &samples).unwrap();
        let lap = &stream.cars[&1].finished[0];
        assert_eq!(lap.first_id, 1);
        assert!(!lap.green);
        let rows = &samples[..lap.last_id as usize];
        assert!(!Trace::build(rows, lap.start, lap.time, 2000.0).ok);
    }

    #[test]
    fn one_stop_is_one_more_stint() {
        let run = |laps: &[(bool, bool)]| {
            let spans = spans_of(laps);
            numbers(&stints_of(&spans, &[]), &spans)
        };
        let (no, pit, refuel) = ((false, false), (true, false), (false, true));
        // The in lap and the out lap both show the pit lane
        assert_eq!(run(&[no, pit, pit, no, no]), [1, 1, 2, 2, 2]);
        // A pit lane that doesn't cross the line
        assert_eq!(run(&[no, pit, no, no]), [1, 1, 2, 2]);
        // Leaving the garage isn't a stop
        assert_eq!(run(&[pit, no, no]), [1, 1, 1]);
        assert_eq!(run(&[no, refuel, no]), [1, 1, 2]);
        // The in lap still under way: no stop yet
        assert_eq!(run(&[no, pit]), [1, 1]);
    }

    #[test]
    fn a_driver_change_in_a_stop_is_the_stops_stint() {
        let (no, pit) = ((false, false), (true, false));
        let spans = spans_of(&[no, no, pit, pit, no]);
        // Last seen at the line, the next driver ten seconds into the out lap
        let stints = stints_of(&spans, &[spell(1, 0.0, 300.0), spell(2, 310.0, 450.0)]);
        assert_eq!(stints.len(), 2);
        assert_eq!(stints[1].start.reason, "pit stop and driver change");
        assert_eq!(stints[1].start.lap, Some(4));
        assert_eq!(
            (stints[1].start.from, stints[1].start.to),
            (Some(300.0), Some(310.0))
        );
        assert_eq!(stints[1].start.standing_id, Some(3100));
        assert_eq!((stints[0].driver, stints[1].driver), (Some(1), Some(2)));
        // The out lap had both of them: it's no one stint's
        assert_eq!(numbers(&stints, &spans), [1, 1, 1, 0, 2]);
        // So are its corners up to the handover, but not those after it
        assert_eq!(place(&stints, 4, Some(300.0), Some(305.0)), Place::Across);
        assert_eq!(place(&stints, 4, Some(320.0), Some(330.0)), Place::Stint(1));
        assert_eq!(place(&stints, 3, Some(250.0), Some(260.0)), Place::Stint(0));
        // When it was driven isn't known
        assert_eq!(place(&stints, 5, None, None), Place::Unknown);
    }

    /// A setup change is its stint's by when it came, not by the first lap wholly in a stint: the
    /// lap of a driver change belongs to neither.
    #[test]
    fn a_setup_change_on_a_driver_change_lap_is_the_new_stints() {
        let no = (false, false);
        let spans = spans_of(&[no, no, no]);
        let stints = stints_of(&spans, &[spell(1, 0.0, 150.0), spell(2, 160.0, 290.0)]);
        // Lap 2 is the handover's, from 150 s to 160 s
        assert_eq!(
            setup_stint(&stints, Some(2), Some(200.0)),
            Some(stints[1].id)
        );
        assert_eq!(
            setup_stint(&stints, Some(2), Some(120.0)),
            Some(stints[0].id)
        );
        // During the handover, or not known when
        assert_eq!(setup_stint(&stints, Some(2), Some(155.0)), None);
        assert_eq!(setup_stint(&stints, None, Some(200.0)), None);
        assert_eq!(setup_stint(&[], Some(2), Some(200.0)), None);
    }

    #[test]
    fn a_returning_driver_starts_a_new_stint_as_themselves() {
        let (no, pit) = ((false, false), (true, false));
        let spans = spans_of(&[no, pit, pit, no, pit, pit, no]);
        // Each last seen at the line, the next driver a little into the out lap
        let runs = [
            spell(1, 0.0, 200.0),
            spell(2, 205.0, 500.0),
            spell(1, 505.0, 690.0),
        ];
        let stints = stints_of(&spans, &runs);
        let drivers = stints.iter().map(|stint| stint.driver).collect::<Vec<_>>();
        assert_eq!(drivers, [Some(1), Some(2), Some(1)]);
        assert_eq!(numbers(&stints, &spans), [1, 1, 0, 2, 2, 0, 3]);
    }

    #[test]
    fn a_driver_change_away_from_a_stop_is_a_stint_of_its_own() {
        let no = (false, false);
        let spans = spans_of(&[no, no, no]);
        let stints = stints_of(&spans, &[spell(1, 0.0, 150.0), spell(2, 160.0, 290.0)]);
        assert_eq!(stints[1].start.reason, "driver change");
        assert_eq!(numbers(&stints, &spans), [1, 0, 2]);
        // Its drivers alone, for a car without laps
        let stints = stints_of(&[], &[spell(1, 0.0, 150.0), spell(2, 160.0, 290.0)]);
        assert_eq!(stints.len(), 2);
        assert_eq!(stints[1].driver, Some(2));
    }

    #[test]
    fn another_car_in_the_slot_leaves_its_drivers_behind() {
        let mut drivers = Drivers::default();
        // The last car's driver, still named a little after its last telemetry
        for t in [0.0, 450.0, 900.0, 900.2] {
            drivers.seen(2, "Ana Lopes", t, t as i64);
        }
        // The new car's telemetry shows up at 910 s, its driver named a little before
        drivers.seen(2, "Bea Costa", 905.0, 905);
        drivers.seen(2, "Bea Costa", 950.0, 950);
        drivers.replaced(2, 910.0);
        // The last car's standings read late
        assert!(!drivers.seen(2, "Ana Lopes", 900.5, 901));
        let runs = drivers.runs(2).to_vec();
        assert_eq!(
            runs,
            [Run {
                driver: 2,
                first: 910.0,
                last: 950.0,
                standing_id: None
            }]
        );
        let stints = stints_of(&[], &runs);
        assert_eq!(stints.len(), 1);
        assert_eq!(stints[0].driver, Some(2));
        // The same name in the new car, named before its telemetry shows up
        drivers.seen(3, "Ana Lopes", 0.0, 1);
        drivers.seen(3, "Ana Lopes", 950.0, 950);
        drivers.replaced(3, 910.0);
        let runs = drivers.runs(3);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].first, runs[0].last), (910.0, 950.0));
        // The last car's driver is gone, and someone new if the name's seen again
        let gone = |drivers: &Drivers, name: &str| {
            drivers
                .known
                .iter()
                .filter(|driver| driver.vehicle == 2 && driver.name == name)
                .map(|driver| driver.gone)
                .collect::<Vec<_>>()
        };
        assert_eq!(gone(&drivers, "Ana Lopes"), [true]);
        assert_eq!(gone(&drivers, "Bea Costa"), [false]);
        drivers.seen(2, "Ana Lopes", 990.0, 990);
        assert_eq!(gone(&drivers, "Ana Lopes"), [true, false]);
    }

    #[test]
    fn another_epoch_inherits_nothing_of_a_reused_slot() {
        use bono_sim::sql::{EpochReason, begin_epoch};
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let insert = |t: f64, driver: &str, laps: i64| {
            conn.execute(
                "INSERT INTO standings (session_time, vehicle_id, driver, laps_completed) \
                 VALUES (?, 2, ?, ?)",
                params![t, driver, laps],
            )
            .unwrap();
        };
        let mut stream = Stream::default();
        begin_epoch(&conn, 1, EpochReason::Start).unwrap();
        stream
            .enter_epoch(
                &conn,
                &shared_for(PathBuf::new()),
                active_epoch(&conn).unwrap(),
            )
            .unwrap();
        insert(100.0, "Ana Lopes", 10);
        stream.read_standings(&conn).unwrap();
        assert_eq!(stream.drivers.runs(2).len(), 1);

        stream.player = Some(2);

        // Another session: the clock and the lap count carry on, so only the epoch tells
        begin_epoch(&conn, 2, EpochReason::Session).unwrap();
        insert(300.0, "Ana Lopes", 12);
        insert(400.0, "Ana Lopes", 13);
        stream
            .enter_epoch(
                &conn,
                &shared_for(PathBuf::new()),
                active_epoch(&conn).unwrap(),
            )
            .unwrap();
        stream.read_standings(&conn).unwrap();
        let runs = stream.drivers.runs(2);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].first, runs[0].last), (300.0, 400.0));
        assert_eq!(stream.drivers.known.len(), 1);
        assert_eq!(stream.laps_completed[&2].0, 13);
        // Nor is car 2 the player's until this epoch's rows say so
        assert_eq!(stream.player, None);
    }

    #[test]
    fn the_standings_say_when_another_car_takes_the_slot() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let mut stream = Stream::default();
        // Whichever session the telemetry has got to, the standings alone say who drove the slot
        stream.start_session(&conn, 1).unwrap();
        for (t, driver, laps) in [
            (1000.0, "Old Session", 10),
            // The next session
            (50.0, "Ana Lopes", 2),
            (100.0, "Ana Lopes", 3),
            // Another car takes the slot
            (150.0, "Bea Costa", 0),
            (200.0, "Bea Costa", 1),
        ] {
            conn.execute(
                "INSERT INTO standings (session_time, vehicle_id, driver, laps_completed) \
                 VALUES (?, 2, ?, ?)",
                params![t, driver, laps],
            )
            .unwrap();
        }
        stream.read_standings(&conn).unwrap();
        let runs = stream.drivers.runs(2).to_vec();
        assert_eq!(runs.len(), 1);
        let bea = &stream.drivers.known[(runs[0].driver - 1) as usize];
        assert_eq!(bea.name, "Bea Costa");
        assert_eq!((runs[0].first, runs[0].last), (150.0, 200.0));
        let listed = stream
            .drivers
            .known
            .iter()
            .filter(|driver| !driver.gone)
            .map(|driver| driver.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(listed, ["Bea Costa"]);
    }

    #[test]
    fn a_short_stint_borrows_its_drivers_laps_first() {
        let (no, pit) = ((false, false), (true, false));
        let flags = [no, no, no, pit, pit, no, pit, pit, no];
        let spans = spans_of(&flags);
        let laps = flags
            .iter()
            .zip(&spans)
            .map(|((pit, refuelled), span)| Lap {
                lap: span.lap,
                start: span.start,
                end: span.end,
                time: Some(100.0 + span.lap as f64),
                ..lap_with(*pit, *refuelled, (1.0, 1.0))
            })
            .collect::<Vec<_>>();
        let runs = [
            spell(1, 0.0, 395.0),
            spell(2, 405.0, 695.0),
            spell(1, 705.0, 890.0),
        ];
        let stints = stints_of(&spans, &runs);
        assert_eq!(stints.len(), 3);
        // One green lap of their own, none from before: anyone's
        let second = Stint::new(&laps, &places(&laps, &stints), &stints, 1, None);
        assert_eq!(second.baseline_source, Some("any driver"));
        // One green lap of their own, and this driver's from before
        let third = Stint::new(&laps, &places(&laps, &stints), &stints, 2, None);
        assert_eq!(third.baseline_source, Some("this driver"));
        let used = third.baseline.iter().map(|lap| lap.lap).collect::<Vec<_>>();
        assert_eq!(used, [1, 2, 3, 9]);
        assert_eq!(third.own.iter().map(|lap| lap.lap).collect::<Vec<_>>(), [9]);
        // Enough of its own
        assert_eq!(
            Stint::new(&laps, &places(&laps, &stints), &stints, 0, None).baseline_source,
            Some("this stint")
        );
    }

    /// Five laps of a 1000 m track at 10 m/s, a stop between laps 3 and 4, and one driver handing
    /// over to another during it, as the standings saw it.
    fn relay(standings_first: bool) -> (Connection, Stream) {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let mut stream = Stream {
            player: Some(1),
            layout: Some(layout(
                vec![Turn {
                    label: "T1".into(),
                    direction: None,
                    scale: None,
                    start: 450.0,
                    apex: 500.0,
                    end: 550.0,
                }],
                1000.0,
                TRACK_DATA,
            )),
            ..Stream::default()
        };
        let samples = (0..=460)
            .map(|i| {
                let t = i as f64;
                // Laps done; the car is on the next
                let lap = i / 100;
                let d = t * 10.0 - lap as f64 * 1000.0;
                Sample {
                    id: i + 1,
                    vehicle: 1,
                    is_player: true,
                    session_time: Some(t),
                    lap: Some(lap + 1),
                    lap_start: Some(lap as f64 * 100.0),
                    lap_distance: Some(d),
                    in_pit: (lap == 2 && d >= 900.0) || (lap == 3 && d < 100.0),
                    invalid: false,
                    speed: Some(10.0),
                    brake: Some(f64::from((400.0..450.0).contains(&d))),
                    throttle: Some(f64::from(!(400.0..500.0).contains(&d))),
                    gear: Some(3),
                    fuel: Some(50.0 - t * 0.02),
                    energy: None,
                    ..Sample::default()
                }
            })
            .collect::<Vec<_>>();
        let standings = |conn: &Connection| {
            for (t, driver) in [
                (0.0, "Ana Lopes"),
                (100.0, "Ana Lopes"),
                (200.0, "Ana Lopes"),
                (300.0, "Ana Lopes"),
                (310.0, "Bea Costa"),
                (400.0, "Bea Costa"),
            ] {
                conn.execute(
                    "INSERT INTO standings (session_time, vehicle_id, is_player, driver) \
                     VALUES (?, 1, 1, ?)",
                    params![t, driver],
                )
                .unwrap();
            }
        };
        if standings_first {
            standings(&conn);
            stream.read_standings(&conn).unwrap();
            stream.apply_telemetry(&conn, &samples).unwrap();
        } else {
            stream.apply_telemetry(&conn, &samples).unwrap();
            standings(&conn);
            stream.read_standings(&conn).unwrap();
        }
        (conn, stream)
    }

    #[test]
    fn a_handover_in_the_pits_splits_laps_and_corners_by_stint() {
        for standings_first in [true, false] {
            let (conn, stream) = relay(standings_first);
            let car = &stream.cars[&1];
            let reasons = car
                .stints
                .iter()
                .map(|stint| (stint.start.reason, stint.driver))
                .collect::<Vec<_>>();
            assert_eq!(
                reasons,
                [
                    ("first seen", Some(1)),
                    ("pit stop and driver change", Some(2))
                ]
            );
            let names = stream
                .drivers
                .known
                .iter()
                .map(|driver| driver.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(names, ["Ana Lopes", "Bea Costa"]);
            let (first, second) = (car.stints[0].id, car.stints[1].id);
            let laps = rows(
                &conn,
                "SELECT lap, stint_id, stint_boundary FROM lap_stats ORDER BY lap",
                [],
            )
            .unwrap()
            .iter()
            .map(|r| (r.i("lap"), r.i("stint_id"), r.i("stint_boundary")))
            .collect::<Vec<_>>();
            assert_eq!(
                laps,
                [
                    (Some(1), Some(first), Some(0)),
                    (Some(2), Some(first), Some(0)),
                    (Some(3), Some(first), Some(0)),
                    // The out lap: one driver, then the other
                    (Some(4), None, Some(1)),
                ],
                "standings first: {standings_first}"
            );
            let passes = rows(
                &conn,
                "SELECT lap, stint_id, stint_boundary FROM corner_passes ORDER BY lap",
                [],
            )
            .unwrap()
            .iter()
            .map(|r| (r.i("lap"), r.i("stint_id"), r.i("stint_boundary")))
            .collect::<Vec<_>>();
            assert_eq!(
                passes,
                [
                    (Some(1), Some(first), Some(0)),
                    (Some(2), Some(first), Some(0)),
                    (Some(3), Some(first), Some(0)),
                    // Its section starts at the line, before the handover
                    (Some(4), None, Some(1)),
                    (Some(5), Some(second), Some(0)),
                ],
                "standings first: {standings_first}"
            );
        }
    }

    #[test]
    fn new_tyres_say_nothing_about_what_wear_means() {
        // Worn tyres replaced on the first lap with any change
        let laps = [
            lap_with(true, false, (0.2, 1.0)),
            lap_with(false, false, (1.0, 0.98)),
        ];
        assert!(wear_remaining(&laps));
        // Wear that really counts up
        assert!(!wear_remaining(&[lap_with(false, false, (0.0, 0.02))]));
        assert!(wear_remaining(&[lap_with(true, false, (0.2, 1.0))]));
    }

    #[test]
    fn a_new_session_starts_after_the_old_one_however_short() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        for (id, time) in [(1, 0.0), (2, 0.4), (3, 1.0), (4, 1.6), (5, 0.0), (6, 0.1)] {
            conn.execute(
                "INSERT INTO telemetry (id, vehicle_id, is_player, session_time) VALUES (?, 1, 1, ?)",
                params![id, time],
            )
            .unwrap();
        }
        assert_eq!(frame_start(&conn, 5, 0.0).unwrap(), 5);
        // Everything before it is of the same frame: the rows of other cars of the new session
        conn.execute("DELETE FROM telemetry WHERE id < 4", [])
            .unwrap();
        conn.execute(
            "INSERT INTO telemetry (id, vehicle_id, is_player, session_time) VALUES (10, 2, 0, 0.2), (11, 1, 1, 0.2)",
            [],
        )
        .unwrap();
        assert_eq!(frame_start(&conn, 11, 0.2).unwrap(), 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_short_session_doesnt_stop_the_tables() {
        let (dir, engineer) = race();
        let conn = super::super::tests::open_recording(dir.path());
        // A session of just over a second, then another
        for t in [0.0, 0.5, 1.6, 0.0, 0.5] {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time) VALUES (1, 1, ?, 1, 0)",
                [t],
            )
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(20), engineer.sync())
            .await
            .expect("the tables never caught up")
            .unwrap();
        let top: i64 = conn
            .query_row("SELECT MAX(id) FROM telemetry", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            number(&engineer, "SELECT session_first_id FROM race_state").await,
            (top - 1) as f64
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lap_number_going_back_is_a_late_row_or_another_car() {
        let (dir, engineer) = race();
        let count = "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 2";
        assert_eq!(number(&engineer, count).await, 4.0);
        let conn = super::super::tests::open_recording(dir.path());
        // A late row of the lap just ended changes nothing
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time, lap_distance) VALUES (2, 0, 311, 3, 200, 999)",
            [],
        )
        .unwrap();
        assert_eq!(number(&engineer, count).await, 4.0);
        // Someone else in the slot, on their first laps: none of the last car's is theirs
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time, lap_distance) VALUES (2, 0, 311.5, 2, 290, 100)",
            [],
        )
        .unwrap();
        assert_eq!(number(&engineer, count).await, 1.0);
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM corner_passes WHERE vehicle_id = 2"
            )
            .await,
            0.0
        );
        // The other car's untouched
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            4.0
        );
    }

    #[test]
    fn large_numbers_keep_their_precision() {
        assert_eq!(real_text(3605.2), "3605.2");
        assert_eq!(real_text(12345.678), "12345.678");
        assert_eq!(real_text(1000.0), "1000");
        assert_eq!(real_text(99.8), "99.8");
        // Lap times keep their milliseconds, whatever the track
        assert_eq!(real_text(101.234), "101.234");
        assert_eq!(real_text(95.123), "95.123");
        assert_eq!(real_text(2.977), "2.977");
        assert_eq!(real_text(-2.5), "-2.5");
    }

    #[test]
    fn a_first_distance_is_believed_unless_its_the_old_laps() {
        assert!(believable(0.0, 10.0, 2000.0));
        // Joined midway
        assert!(believable(0.0, 1200.0, 2000.0));
        // The old lap's, or waiting just short of the line
        assert!(!believable(0.0, 1990.0, 2000.0));
        assert!(believable(1200.0, 1300.0, 2000.0));
        assert!(!believable(100.0, 1200.0, 2000.0));
    }

    fn build_of(lap: i64, samples: &[Sample], start: f64) -> LapBuild {
        let mut build = LapBuild::new(&samples[0], lap, None);
        for sample in samples {
            build.add(sample, None);
        }
        build.start = Some(start);
        build
    }

    #[test]
    fn a_lap_is_only_green_with_all_of_it_and_the_next_one_seen() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        let whole = partial(2000.0);
        let lap = |number: i64, next: i64, samples: &[Sample]| {
            let next = build_of(next, &whole, 100.0);
            build_of(number, samples, 60.0)
                .lap(&conn, 1, Some(&next), None, None, None)
                .unwrap()
        };
        let clean = lap(2, 3, &whole);
        assert!(clean.green);
        assert_eq!(clean.time, Some(40.0));
        assert_eq!(clean.fuel_used, Some(0.0));

        // Laps missing after it: nothing says how long this one took or what it used
        let skipped = lap(2, 4, &whole);
        assert!(skipped.complete && !skipped.green);
        assert_eq!((skipped.time, skipped.fuel_used), (None, None));

        // Joined in the last stretch of the lap, with or without a distance that wraps early
        let last = whole
            .iter()
            .filter(|s| s.lap_distance.unwrap() >= 1900.0)
            .copied()
            .collect::<Vec<_>>();
        assert!(!lap(2, 3, &last).green);
        let mut last_wrapped = last.clone();
        let mut row = *last_wrapped.last().unwrap();
        row.lap_distance = Some(1.0);
        last_wrapped.push(row);
        assert!(!lap(2, 3, &last_wrapped).green);

        // Joined midway
        let joined = whole
            .iter()
            .filter(|s| s.lap_distance.unwrap() >= 1200.0)
            .copied()
            .collect::<Vec<_>>();
        assert!(!lap(2, 3, &joined).green);
        // Nor does a distance wrapping before the lap number make it a whole lap
        let mut wrapped = joined.clone();
        let mut row = *wrapped.last().unwrap();
        row.lap_distance = Some(1.0);
        wrapped.push(row);
        assert!(!lap(2, 3, &wrapped).green);
        // And rows of the old lap's distance don't stop one being one
        let mut stale = whole.clone();
        stale[0].lap_distance = Some(1999.0);
        assert!(lap(2, 3, &stale).green);
    }

    /// Which of three laps of 33.3 s are green, with the session's rows (time,
    /// `full_course_yellow`, `phase`).
    fn green_laps(session: &[(f64, Option<&str>, &str)]) -> Vec<bool> {
        let samples = driven(
            0.0,
            &[
                (1, 1995.0, &|_, _| Some(0.0)),
                (2, 3995.0, &|_, _| Some(2000.0 / 60.0)),
                (3, 5995.0, &|_, _| Some(4000.0 / 60.0)),
                (4, 6300.0, &|_, _| Some(6000.0 / 60.0)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![]);
        for row in session {
            conn.execute(
                "INSERT INTO session (session_time, full_course_yellow, phase) VALUES (?, ?, ?)",
                params![row.0, row.1, row.2],
            )
            .unwrap();
        }
        stream.read_cautions(&conn, i64::MAX).unwrap();
        for chunk in samples.chunks(100) {
            stream.apply_telemetry(&conn, chunk).unwrap();
        }
        let laps = stream.cars[&1].laps(&conn, 1, stream.track_length).unwrap();
        laps[..3].iter().map(|lap| lap.green).collect()
    }

    #[test]
    fn a_lap_under_a_full_course_yellow_is_not_green() {
        let none = (0.0, Some("none"), "green");
        assert_eq!(green_laps(&[]), [true; 3]);
        assert_eq!(green_laps(&[none]), [true; 3]);
        // A simulator that doesn't say
        assert_eq!(green_laps(&[(0.0, None, "green")]), [true; 3]);
        let on = |t, state| (t, Some(state), "green");
        // Within a lap, whatever its state
        for state in ["pending", "pits_closed", "resume", "race_halt"] {
            let rows = [none, on(50.0, state), on(60.0, "none")];
            assert_eq!(green_laps(&rows), [true, false, true], "{state}");
        }
        // Through its states, and other changes meanwhile, into the next lap
        let rows = [
            none,
            on(50.0, "pending"),
            on(55.0, "pits_open"),
            on(60.0, "pits_open"),
            on(80.0, "resume"),
            on(85.0, "none"),
            on(90.0, "none"),
        ];
        assert_eq!(green_laps(&rows), [true, false, false]);
        // Still on, without a row during the laps after it's called
        assert_eq!(green_laps(&[none, on(30.0, "pending")]), [false; 3]);
        // Two: one over as lap 2 starts, the other from when lap 3 does
        let rows = [
            on(10.0, "pending"),
            on(2000.0 / 60.0, "none"),
            on(4000.0 / 60.0, "pending"),
        ];
        assert_eq!(green_laps(&rows), [false, true, false]);
        // Only the phase says
        let rows = [
            (0.0, None, "green"),
            (50.0, None, "full_course_yellow"),
            (60.0, None, "green"),
        ];
        assert_eq!(green_laps(&rows), [true, false, true]);
        // An earlier session's, in a recording without epochs
        assert_eq!(green_laps(&[none, on(50.0, "pending"), none]), [true; 3]);
    }

    #[test]
    fn time_weighted_counts_how_long_each_value_held() {
        let changes = [(0.0, Some(0.0)), (50.0, Some(0.5))];
        assert_eq!(time_weighted(&changes, 0.0, 100.0), Some(0.25));
        // The value in force at the start counts from the start
        assert_eq!(time_weighted(&changes, 60.0, 100.0), Some(0.5));
        // NULL carries no weight; all NULL is None
        assert_eq!(
            time_weighted(&[(0.0, None), (50.0, Some(0.4))], 0.0, 100.0),
            Some(0.4)
        );
        assert_eq!(time_weighted(&[(0.0, None)], 0.0, 100.0), None);
        assert_eq!(time_weighted(&[], 0.0, 100.0), None);
    }

    #[test]
    fn a_laps_wetness_is_of_its_own_session() {
        let samples = driven(
            0.0,
            &[
                (1, 1995.0, &|_, _| Some(0.0)),
                (2, 3995.0, &|_, _| Some(2000.0 / 60.0)),
                (3, 4300.0, &|_, _| Some(4000.0 / 60.0)),
            ],
        );
        let (conn, mut stream) = stream_with(vec![]);
        // An earlier session's wet track, then this one's dry, in a recording without epochs
        for (t, wetness) in [(0.0, 0.8), (50.0, 0.9), (0.0, 0.0)] {
            conn.execute(
                "INSERT INTO session (session_time, track_wetness_average) VALUES (?, ?)",
                params![t, wetness],
            )
            .unwrap();
        }
        stream.read_cautions(&conn, i64::MAX).unwrap();
        for chunk in samples.chunks(100) {
            stream.apply_telemetry(&conn, chunk).unwrap();
        }
        let wetness = conn
            .prepare("SELECT wetness_avg_pct FROM lap_stats WHERE complete = 1 ORDER BY lap")
            .unwrap()
            .query_map([], |r| r.get::<_, Option<f64>>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(wetness, [Some(0.0), Some(0.0)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn caution_laps_are_left_out_of_the_stints_baseline() {
        use bono_sim::sql::{EpochReason, begin_epoch};
        let (dir, engineer) = race();
        let mut conn = super::super::tests::open_recording(dir.path());
        let session = |conn: &Connection, t: f64, yellow: &str| {
            conn.execute(
                "INSERT INTO session (session_time, session_type, full_course_yellow) \
                 VALUES (?, 'race', ?)",
                params![t, yellow],
            )
            .unwrap();
        };
        let green = "SELECT lap, green FROM lap_stats WHERE vehicle_id = 1 AND complete = 1";
        // Called after its last lap, and still on as its epoch ends
        session(&conn, 305.0, "pending");
        assert_eq!(
            query(&engineer, green).await,
            [["1", "1"], ["2", "1"], ["3", "1"]]
        );

        // The same laps in the next one, at 2 L each but the second, under caution, at 1 L
        let tx = conn.transaction().unwrap();
        begin_epoch(&tx, i64::MAX, EpochReason::Session).unwrap();
        session(&tx, 0.0, "none");
        session(&tx, 110.0, "pending");
        session(&tx, 190.0, "none");
        tx.execute_batch(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time, \
                 lap_distance, speed, fuel) \
             SELECT vehicle_id, vehicle_id = 1, session_time, lap, lap_start_time, lap_distance, \
                 speed, 60 - 0.02 * session_time \
                     + 0.01 * max(0, min(session_time, 200) - 100) \
             FROM telemetry ORDER BY id;
             INSERT INTO standings (session_time, vehicle_id, is_player, position, laps_completed) \
             VALUES (310, 1, 1, 1, 3);",
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            query(&engineer, green).await,
            [["1", "1"], ["2", "0"], ["3", "1"]]
        );
        let baseline =
            "SELECT baseline_laps, round(fuel_per_lap_l, 6) FROM stints WHERE vehicle_id = 1";
        assert_eq!(query(&engineer, baseline).await, [["2", "2"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_is_told_when_the_tables_are_behind() {
        let (_dir, engineer) = race();
        let out = run(
            &engineer,
            serde_json::json!({"command": "sql", "query": "SELECT 1"}),
        )
        .await;
        assert!(!out.contains("still reading"), "{out}");
    }

    #[test]
    fn a_trace_only_trusts_what_the_car_was_seen_doing() {
        let whole = partial(2000.0);
        // Seen all the way round
        assert!(Trace::build(&whole, Some(0.0), Some(40.0), 2000.0).ok);
        // Joined 700 m in: the lap's end doesn't make it a whole lap
        let joined = whole
            .iter()
            .filter(|s| s.lap_distance.unwrap() >= 700.0)
            .copied()
            .collect::<Vec<_>>();
        let trace = Trace::build(&joined, Some(0.0), Some(40.0), 2000.0);
        assert!(!trace.ok);
        assert!(trace.seen(0.0, 600.0).is_empty());
        assert_eq!(trace.seen(700.0, 800.0).len(), 21);
        // Past halfway too: the corners it did get to count
        let late = whole
            .iter()
            .filter(|s| s.lap_distance.unwrap() >= 1200.0)
            .copied()
            .collect::<Vec<_>>();
        let trace = Trace::build(&late, Some(0.0), Some(40.0), 2000.0);
        assert!(!trace.ok);
        assert_eq!(trace.seen(1200.0, 1300.0).len(), 21);
        // A gap in the recording
        let gap = whole
            .iter()
            .filter(|s| !(800.0..1100.0).contains(&s.lap_distance.unwrap()))
            .copied()
            .collect::<Vec<_>>();
        assert!(!Trace::build(&gap, Some(0.0), Some(40.0), 2000.0).ok);

        // Waiting on the grid just short of the line, then driving off
        let mut grid = whole.clone();
        for sample in grid.iter_mut().take(15) {
            sample.lap_distance = Some(1990.0);
        }
        assert!(Trace::build(&grid, Some(0.0), Some(40.0), 2000.0).ok);

        // The distance reaching the line early doesn't end the lap early
        let trace = Trace::build(&whole, Some(0.0), Some(40.0), 2000.0);
        assert_eq!(trace.time_at(2000.0), 40.0);
        let mut early = whole.clone();
        early.last_mut().unwrap().session_time = Some(33.0);
        assert_eq!(
            Trace::build(&early, Some(0.0), Some(40.0), 2000.0).time_at(2000.0),
            40.0
        );
    }

    #[test]
    fn a_corner_the_car_wasnt_seen_in_gets_no_pass() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let turn = |apex: f64| Turn {
            label: format!("T{apex}"),
            direction: None,
            scale: None,
            start: apex - 50.0,
            apex,
            end: apex + 50.0,
        };
        let layout = layout(vec![turn(500.0), turn(1500.0)], 2000.0, TRACK_DATA);
        let official = HashMap::new();
        let compounds = HashMap::new();
        let classes = HashMap::new();
        let writer = Writer {
            conn: &conn,
            layout: Some(&layout),
            track_length: None,
            official: &official,
            player: Some(1),
            wetness: &[],
            rain: &[],
            compounds: &compounds,
            classes: &classes,
        };
        let joined = partial(2000.0)
            .into_iter()
            .filter(|s| s.lap_distance.unwrap() >= 900.0)
            .collect::<Vec<_>>();
        let mut build = LapBuild::new(&joined[0], 1, Some(&layout));
        for sample in &joined {
            build.add(sample, Some(2000.0));
        }
        build.start = Some(0.0);
        let mut next = LapBuild::new(&joined[0], 2, Some(&layout));
        next.start = Some(33.0);
        let mut cars = BTreeMap::from([(1, Car::default())]);
        writer.finish(1, &mut cars, build, Some(&next)).unwrap();
        let rows = conn
            .prepare("SELECT turn_index, low_precision FROM corner_passes")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, [(2, 1)]);
    }

    #[test]
    fn joining_midway_through_a_corners_section_is_low_precision_at_once() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let layout = layout(
            vec![Turn {
                label: "T1".into(),
                direction: None,
                scale: None,
                start: 1400.0,
                apex: 1500.0,
                end: 1600.0,
            }],
            2000.0,
            TRACK_DATA,
        );
        let official = HashMap::new();
        let compounds = HashMap::new();
        let classes = HashMap::new();
        let writer = Writer {
            conn: &conn,
            layout: Some(&layout),
            track_length: None,
            official: &official,
            player: Some(1),
            wetness: &[],
            rain: &[],
            compounds: &compounds,
            classes: &classes,
        };
        let joined = partial(1650.0)
            .into_iter()
            .filter(|s| s.lap_distance.unwrap() >= 1200.0)
            .collect::<Vec<_>>();
        let mut build = LapBuild::new(&joined[0], 1, Some(&layout));
        let cars = BTreeMap::new();
        for sample in &joined {
            build.add(sample, Some(2000.0));
            writer.sample_added(1, &mut build, &[], &cars).unwrap();
        }
        let low: i64 = conn
            .query_row("SELECT low_precision FROM corner_passes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(low, 1);
    }

    #[test]
    fn range_runs_out_at_zero_only_when_the_use_is_known() {
        assert_eq!(
            range(Some(0.0), Some(0.05), Some(3), 0.5),
            (Some(0.0), Some(3.5))
        );
        assert_eq!(range(Some(0.0), None, Some(3), 0.5), (None, None));
    }

    #[test]
    fn a_pit_service_list_says_when_nothing_is_selected() {
        let conn = Connection::open_in_memory().unwrap();
        let services = |sql: &str| pit_services(&row(&conn, sql, []).unwrap().unwrap());
        assert_eq!(services("SELECT 1 AS other"), (None, None));
        assert_eq!(
            services("SELECT 0 AS pit_service_refuel_selected"),
            (Some("none".to_owned()), None)
        );
        assert_eq!(
            services(
                "SELECT 1 AS pit_service_refuel_selected, 1 AS pit_service_front_tires_active"
            ),
            (Some("refuel".to_owned()), Some("front tires".to_owned()))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_is_told_when_the_current_state_tables_are_empty() {
        let (dir, engineer) = race();
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE telemetry SET is_player = 0", [])
            .unwrap();
        let out = run(
            &engineer,
            serde_json::json!({"command": "sql", "query": "SELECT COUNT(*) AS n FROM telemetry"}),
        )
        .await;
        assert!(
            out.contains("-- the current-state tables are incomplete: no rows flagged"),
            "{out}"
        );
        assert!(out.contains("\"n\"\n1242"), "{out}");
    }

    /// A lap of the ring as far as `distance`, for a car at 60 m/s.
    fn partial(distance: f64) -> Vec<Sample> {
        (0..)
            .map(|i| i as f64 * 5.0)
            .take_while(|d| *d <= distance)
            .enumerate()
            .map(|(i, d)| Sample {
                id: i as i64 + 1,
                vehicle: 1,
                is_player: true,
                session_time: Some(d / 60.0),
                lap: Some(1),
                lap_start: Some(0.0),
                lap_distance: Some(d),
                in_pit: false,
                invalid: false,
                speed: Some(60.0),
                brake: Some(0.0),
                throttle: Some(1.0),
                gear: Some(5),
                fuel: Some(50.0),
                energy: Some(0.5),
                ..Sample::default()
            })
            .collect()
    }

    #[test]
    fn a_pass_appears_at_the_corners_exit_and_fills_in_later() {
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let turn = |apex: f64| Turn {
            label: format!("T{apex}"),
            direction: None,
            scale: None,
            start: apex - 50.0,
            apex,
            end: apex + 50.0,
        };
        let layout = layout(vec![turn(500.0), turn(1500.0)], 2000.0, TRACK_DATA);
        let official = HashMap::new();
        let compounds = HashMap::new();
        let classes = HashMap::new();
        let writer = Writer {
            conn: &conn,
            layout: Some(&layout),
            track_length: None,
            official: &official,
            player: Some(1),
            wetness: &[],
            rain: &[],
            compounds: &compounds,
            classes: &classes,
        };
        let samples = partial(1990.0);
        let mut build = LapBuild::new(&samples[0], 1, Some(&layout));
        let cars = BTreeMap::new();
        let pass = |conn: &Connection, column: &str| -> Option<Option<f64>> {
            let sql = format!("SELECT {column} FROM corner_passes WHERE turn_index = 1");
            conn.query_row(&sql, [], |r| r.get(0)).ok()
        };
        for sample in samples {
            build.add(&sample, Some(2000.0));
            writer.sample_added(1, &mut build, &[], &cars).unwrap();
            let d = sample.lap_distance.unwrap();
            let row = pass(&conn, "entry_s");
            // The boundary with the next turn is at 1000 m, and the throttle's search ends 300 m
            // past the exit at 550 m
            assert_eq!(row.is_some(), d >= 550.0, "{d}");
            if d >= 550.0 {
                assert!(row.unwrap().is_some());
                let straight = pass(&conn, "straight_s").unwrap();
                assert_eq!(straight.is_some(), d >= 1000.0, "{d}");
                assert_eq!(
                    pass(&conn, "total_s").unwrap().is_some(),
                    d >= 1000.0,
                    "{d}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn current_lap_passes_are_there_before_the_lap_ends() {
        let (_dir, engineer) = race();
        // Lap 4 is under way at 100 m of a 1000 m track, before its one braking zone
        let rows = query(
            &engineer,
            "SELECT lap, turn_name, total_s IS NOT NULL FROM corner_passes WHERE vehicle_id = 1 ORDER BY lap",
        )
        .await;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows.iter().all(|row| row[1].contains("braking zone 1")));
        // Without a description the corners were found on the first clean lap, then read again
        assert_eq!(rows[0][0], "1");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn heat_shows_in_the_corner_it_builds_in() {
        let (_dir, engineer) = race();
        let fl = query(
            &engineer,
            "SELECT surface_rise_c, surface_rise_braking_c, brake_rise_braking_c \
             FROM corner_pass_wheels WHERE vehicle_id = 1 AND lap = 2 AND wheel = 0",
        )
        .await;
        assert_eq!(fl.len(), 1, "{fl:?}");
        let values = fl[0]
            .iter()
            .map(|v| v.parse::<f64>().unwrap())
            .collect::<Vec<_>>();
        assert!(values[0] >= 9.0, "{values:?}");
        // Most of it under braking
        assert!(values[1] / values[0] > 0.85, "{values:?}");
        assert!(values[2] >= 180.0, "{values:?}");
        // Only the player's car
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM corner_pass_wheels WHERE vehicle_id = 2"
            )
            .await,
            0.0
        );
        // The rear right never warms mid-lap
        assert_eq!(
            number(
                &engineer,
                "SELECT brake_rise_c FROM corner_pass_wheels WHERE lap = 2 AND wheel = 3"
            )
            .await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rivals_are_marked_as_less_precise() {
        let (_dir, engineer) = race();
        for (vehicle, expected) in [(1, 0.0), (2, 1.0)] {
            let sql = format!(
                "SELECT low_precision FROM corner_passes WHERE vehicle_id = {vehicle} AND lap = 2"
            );
            assert_eq!(number(&engineer, &sql).await, expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn now_tables_describe_this_moment() {
        let (_dir, engineer) = race();
        let state = query(
            &engineer,
            "SELECT session_type, player_vehicle_id, session_first_id, track_length_m, derived_catching_up FROM race_state",
        )
        .await;
        assert_eq!(state, [["\"race\"", "1", "1", "1000", "0"]]);

        let cars = query(
            &engineer,
            "SELECT c.vehicle_id, is_player, d.name, position, ROUND(ahead_of_player_m), ROUND(right_of_player_m), place_behind_vehicle_id \
             FROM cars_now c JOIN stints s ON s.stint_id = c.current_stint_id JOIN drivers_now d USING (driver_id) \
             ORDER BY c.vehicle_id",
        )
        .await;
        assert_eq!(cars[0][..4], ["1", "1", "\"Ana Lopes\"", "1"]);
        assert_eq!(cars[0][4], "NULL");
        assert_eq!(cars[0][6], "2");
        // Alongside on the right
        assert_eq!(cars[1][2], "\"Lena Fischer\"");
        assert_eq!(cars[1][4], "-3");
        assert_eq!(cars[1][5], "3");

        let wheels = query(
            &engineer,
            "SELECT wheel_name, ROUND(optimal_c), ROUND(pressure_kpa) FROM wheels_now WHERE vehicle_id = 1 ORDER BY wheel",
        )
        .await;
        assert_eq!(wheels[0], ["\"FL\"", "85", "170"]);
        assert_eq!(wheels.len(), 4);
    }

    /// The player's setup: {A 1, B 2} on lap 2, B to 3 on lap 3, A gone on lap 4 after a stop.
    fn changing_setup(dir: &tempfile::TempDir) {
        write_setup_set(
            dir,
            Some(1),
            2,
            (Some("a.sto"), Some(false), Some("garage")),
            &[("A", Some("1")), ("B", Some("2"))],
        );
        write_setup_set(
            dir,
            Some(1),
            3,
            (Some("a.sto"), Some(true), None),
            &[("B", Some("3"))],
        );
        write_setup_set(
            dir,
            Some(1),
            4,
            (Some("a.sto"), Some(true), Some("pit stop")),
            &[("A", None)],
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_now_is_the_latest_value_of_each_setting() {
        let (dir, engineer) = race();
        changing_setup(&dir);
        let now = query(
            &engineer,
            "SELECT name, value, step, saved_value, changed_lap FROM setup_now ORDER BY name",
        )
        .await;
        assert_eq!(now, [["\"B\"", "\"3\"", "NULL", "NULL", "3"]]);
        let state = query(
            &engineer,
            "SELECT setup_file, setup_modified, setup_as_of_lap FROM race_state",
        )
        .await;
        assert_eq!(state, [["\"a.sto\"", "1", "4"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setup_changes_list_each_change_after_the_first_setup() {
        let (dir, engineer) = race();
        changing_setup(&dir);
        let changes = query(
            &engineer,
            "SELECT name, lap, old_value, new_value, source, \
             stint_id = (SELECT stint_id FROM stints WHERE vehicle_id = 1), \
             session_time_s BETWEEN 100 AND 400, this_session \
             FROM setup_changes ORDER BY lap",
        )
        .await;
        assert_eq!(
            changes,
            [
                ["\"B\"", "3", "\"2\"", "\"3\"", "NULL", "1", "1", "1"],
                ["\"A\"", "4", "\"1\"", "NULL", "\"pit stop\"", "1", "1", "1"],
            ]
        );
    }

    /// The setup carries over to the next session, but its laps were the earlier session's: lap 3
    /// of practice isn't lap 3 of the race.
    #[tokio::test(flavor = "multi_thread")]
    async fn setup_laps_from_an_earlier_session_are_not_this_sessions() {
        let (dir, engineer) = race();
        write_setup_set(
            &dir,
            Some(1),
            2,
            (Some("a.sto"), Some(false), Some("garage")),
            &[("A", Some("1"))],
        );
        write_setup_set(
            &dir,
            Some(1),
            3,
            (Some("a.sto"), Some(true), None),
            &[("A", Some("2"))],
        );
        // The next session: the player's clock starts again
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE setup_set SET session_type = 'practice'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO session (session_type, session_time) VALUES ('race', 0)",
            [],
        )
        .unwrap();
        for i in 0..20 {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_distance, speed) \
                 VALUES (1, 1, ?, 1, ?, 10)",
                params![i as f64 * 0.5, i as f64 * 5.0],
            )
            .unwrap();
        }
        drop(conn);
        assert!(number(&engineer, "SELECT session_first_id FROM race_state").await > 1.0);

        let now = query(&engineer, "SELECT name, value, changed_lap FROM setup_now").await;
        assert_eq!(now, [["\"A\"", "\"2\"", "NULL"]]);
        let state = query(
            &engineer,
            "SELECT setup_file, setup_as_of_lap FROM race_state",
        )
        .await;
        assert_eq!(state, [["\"a.sto\"", "NULL"]]);
        let changes = query(
            &engineer,
            "SELECT name, lap, this_session, stint_id FROM setup_changes",
        )
        .await;
        assert_eq!(changes, [["\"A\"", "NULL", "0", "NULL"]]);
    }

    /// A setup loaded in this session's garage before the player drives is this session's, with no
    /// lap yet: iRacing writes no rows for the player there, as the others go on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_garage_setup_before_the_players_first_row_is_this_sessions() {
        let (dir, engineer) = race();
        write_setup_set(
            &dir,
            Some(1),
            2,
            (Some("a.sto"), Some(false), Some("garage")),
            &[("A", Some("1"))],
        );
        let conn = super::super::tests::open_recording(dir.path());
        // The next session: the others drive while the player is in the garage
        let row = |vehicle: i64, t: f64| {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_distance, speed) \
                 VALUES (?1, ?1 = 1, ?2, 1, ?2 * 10, 10)",
                params![vehicle, t],
            )
            .unwrap();
        };
        for i in 0..200 {
            row(2, i as f64 * 0.1);
        }
        // The race's setup, dated by their latest row: the player's latest is still the last session's
        conn.execute(
            "INSERT INTO setup_set (telemetry_id, player_telemetry_id, vehicle_id, session_time, \
             file_name, modified, source, session_type) VALUES ((SELECT max(id) FROM telemetry), \
             (SELECT max(id) FROM telemetry WHERE is_player = 1), 1, 20.0, 'race.sto', 0, 'garage', \
             'race')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO setup (setup_set_id, name, value) VALUES (last_insert_rowid(), 'A', '2')",
            [],
        )
        .unwrap();
        for i in 0..20 {
            row(1, 21.0 + i as f64 * 0.5);
        }
        drop(conn);

        let changes = query(
            &engineer,
            "SELECT name, new_value, lap, this_session FROM setup_changes",
        )
        .await;
        assert_eq!(changes, [["\"A\"", "\"2\"", "NULL", "1"]]);
        let now = query(&engineer, "SELECT value, changed_lap FROM setup_now").await;
        assert_eq!(now, [["\"2\"", "NULL"]]);
        let state = query(
            &engineer,
            "SELECT setup_file, setup_as_of_lap FROM race_state",
        )
        .await;
        assert_eq!(state, [["\"race.sto\"", "NULL"]]);
    }

    /// A setup changed in the garage of a session the player didn't drive in (qualifying, say) isn't
    /// the next session's: that session's clock was past it when the player first drove.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skipped_sessions_garage_setup_is_not_this_sessions() {
        let (dir, engineer) = race();
        write_setup_set(
            &dir,
            Some(1),
            2,
            (Some("a.sto"), Some(false), Some("garage")),
            &[("A", Some("1"))],
        );
        let conn = super::super::tests::open_recording(dir.path());
        let row = |vehicle: i64, t: f64| {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_distance, speed) \
                 VALUES (?1, ?1 = 1, ?2, 1, ?2 * 10, 10)",
                params![vehicle, t],
            )
            .unwrap();
        };
        // Qualifying, driven by the others only, with a garage change late in it
        for i in 0..200 {
            row(2, i as f64 * 0.1);
        }
        conn.execute(
            "INSERT INTO setup_set (telemetry_id, player_telemetry_id, vehicle_id, session_time, \
             file_name, modified, source, session_type, session_number) VALUES \
             ((SELECT max(id) FROM telemetry), (SELECT max(id) FROM telemetry WHERE is_player = 1), \
             1, 20.0, 'a.sto', 1, 'garage', 'qualifying', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO setup (setup_set_id, name, value) VALUES (last_insert_rowid(), 'A', '2')",
            [],
        )
        .unwrap();
        // The race: its clock starts again, and the player drives from early on
        for i in 0..200 {
            row(2, i as f64 * 0.01);
        }
        for i in 0..20 {
            row(1, 5.0 + i as f64 * 0.5);
        }
        drop(conn);

        let changes = query(&engineer, "SELECT name, this_session FROM setup_changes").await;
        assert_eq!(changes, [["\"A\"", "0"]]);
    }

    /// The same setup written again (as after a recorder restart) isn't news of it: its age stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_setup_written_again_does_not_look_newer() {
        let (dir, engineer) = race();
        let set = (Some("a.sto"), Some(false), Some("garage"));
        write_setup_set(&dir, Some(1), 2, set, &[("A", Some("1"))]);
        write_setup_set(&dir, Some(1), 3, set, &[("A", Some("1"))]);
        let state = query(&engineer, "SELECT setup_as_of_lap FROM race_state").await;
        assert_eq!(state, [["2"]]);
        // A change, or another file, does make it newer
        write_setup_set(&dir, Some(1), 4, (Some("b.sto"), Some(false), None), &[]);
        let state = query(&engineer, "SELECT setup_as_of_lap FROM race_state").await;
        assert_eq!(state, [["4"]]);
    }

    /// Before the player drives (iRacing writes no rows for their car in the garage), their car is
    /// the standings' and its setup is there to read.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_setup_is_there_before_the_player_drives() {
        use bono_sim::{
            recorder::Recorder,
            sys::{bono_session_info, bono_standing, bono_telemetry},
        };
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let mut session = bono_session_info::default();
        session.session_type = Some("practice".to_owned()).into();
        let player = |vehicle: i64| {
            let mut s = bono_standing::default();
            s.vehicle_id = Some(vehicle).into();
            s.is_player = Some(vehicle == 1).into();
            s
        };
        recorder.push_scoring(session, vec![player(1), player(2)]);
        // Only the other car drives
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(2).into();
        telemetry.session_time = Some(1.0).into();
        assert!(recorder.wants_telemetry(2, 1.0, 0.0));
        recorder.push_telemetry(&telemetry);
        recorder.push_setup(bono_sim::setup::Setup {
            settings: vec![bono_sim::setup::Setting {
                name: "VM_REAR_WING".into(),
                value: "P5".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        drop(recorder);

        let engineer = super::super::tests::reopen(&dir);
        // Told first that the other tables can't be relied on: there are no player rows yet
        let now = query(&engineer, "SELECT name, value FROM setup_now").await;
        assert!(
            now.contains(&vec!["\"VM_REAR_WING\"".to_owned(), "\"P5\"".to_owned()]),
            "{now:?}"
        );
    }

    /// In the next session's garage, before the player drives there, their rows are still the
    /// last session's: a change from then has no lap or stint of this session's.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_earlier_sessions_lap_is_not_this_sessions_before_the_player_drives() {
        let (dir, engineer) = race();
        let set = (Some("a.sto"), Some(false), Some("garage"));
        write_setup_set(&dir, Some(1), 2, set, &[("A", Some("1"))]);
        write_setup_set(&dir, Some(1), 3, set, &[("A", Some("2"))]);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE setup_set SET session_type = 'practice'", [])
            .unwrap();
        // Qualifying, as scoring names it; the player hasn't driven in it yet
        conn.execute(
            "INSERT INTO session (session_type, session_time) VALUES ('qualifying', 0)",
            [],
        )
        .unwrap();
        drop(conn);

        let changes = query(
            &engineer,
            "SELECT lap, this_session, stint_id FROM setup_changes",
        )
        .await;
        assert_eq!(changes, [["NULL", "0", "NULL"]]);
        let now = query(&engineer, "SELECT changed_lap FROM setup_now").await;
        assert_eq!(now, [["NULL"]]);
        let state = query(&engineer, "SELECT setup_as_of_lap FROM race_state").await;
        assert_eq!(state, [["NULL"]]);
    }

    /// A change in the next session's garage, before the player drives there, is this session's,
    /// but the player's row it was written with is still the last session's: no lap or stint.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_garage_change_before_the_player_drives_has_no_lap() {
        let (dir, engineer) = race();
        let set = (Some("a.sto"), Some(false), Some("garage"));
        write_setup_set(&dir, Some(1), 2, set, &[("A", Some("1"))]);
        write_setup_set(&dir, Some(1), 3, set, &[("A", Some("2"))]);
        let conn = super::super::tests::open_recording(dir.path());
        // At once: the data thread reads a set only once, and may do so between two commits
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute("UPDATE setup_set SET session_type = 'practice'", [])
            .unwrap();
        // Qualifying, as scoring names it, its clock a few seconds in
        tx.execute(
            "INSERT INTO session (session_type, session_time) VALUES ('qualifying', 5)",
            [],
        )
        .unwrap();
        tx.execute(
            "UPDATE setup_set SET session_type = 'qualifying', session_time = 5 \
             WHERE id = (SELECT max(id) FROM setup_set)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(conn);

        let changes = query(
            &engineer,
            "SELECT lap, this_session, stint_id FROM setup_changes",
        )
        .await;
        assert_eq!(changes, [["NULL", "1", "NULL"]]);
        let now = query(&engineer, "SELECT changed_lap FROM setup_now").await;
        assert_eq!(now, [["NULL"]]);
        let state = query(&engineer, "SELECT setup_as_of_lap FROM race_state").await;
        assert_eq!(state, [["NULL"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_value_is_not_a_change() {
        let (dir, engineer) = race();
        let none = (None, None, None);
        write_setup_set(
            &dir,
            Some(1),
            2,
            none,
            &[("A", Some("1")), ("B", Some("2"))],
        );
        // The whole setup again, as after a recorder restart
        write_setup_set(
            &dir,
            Some(1),
            3,
            none,
            &[("A", Some("1")), ("B", Some("2"))],
        );
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM setup_changes").await,
            0.0
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT name, changed_lap FROM setup_now ORDER BY name"
            )
            .await,
            [["\"A\"", "2"], ["\"B\"", "2"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_cars_setup_is_not_the_players() {
        let (dir, engineer) = race();
        let none = (None, None, None);
        write_setup_set(&dir, Some(2), 2, none, &[("X", Some("9"))]);
        write_setup_set(&dir, None, 3, none, &[("A", Some("1"))]);
        assert_eq!(
            query(&engineer, "SELECT name FROM setup_now").await,
            [["\"A\""]]
        );

        // The player in another car and back: that set is the whole setup, with nothing left over
        let (dir, engineer) = race();
        write_setup_set(
            &dir,
            Some(1),
            2,
            none,
            &[("A", Some("1")), ("B", Some("2"))],
        );
        write_setup_set(&dir, Some(2), 3, none, &[("C", Some("5"))]);
        write_setup_set(
            &dir,
            Some(1),
            4,
            none,
            &[("A", Some("1")), ("D", Some("4"))],
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT name, changed_lap FROM setup_now ORDER BY name"
            )
            .await,
            [["\"A\"", "4"], ["\"D\"", "4"]]
        );
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM setup_changes").await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn recordings_without_setup_tables_have_no_setup() {
        let (dir, engineer) = race();
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch("DROP TABLE setup; DROP TABLE setup_set;")
            .unwrap();
        let out = run(
            &engineer,
            serde_json::json!({"command": "sql", "query":
                "SELECT (SELECT COUNT(*) FROM setup_now) + (SELECT COUNT(*) FROM setup_changes) AS n, \
                 setup_file, setup_modified, setup_as_of_lap FROM race_state"}),
        )
        .await;
        assert!(!out.contains("incomplete"), "{out}");
        assert!(out.contains("\n0 | NULL | NULL | NULL"), "{out}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_current_stint_gives_the_verdict() {
        let (_dir, engineer) = race();
        let rows = query(
            &engineer,
            "SELECT limited_by, ROUND(laps_left, 1), ROUND(laps_needed), last_full_lap, margin_laps < 0, \
             save_pct_needed > 0, ROUND(avg_lap_s), baseline_source, start_reason, start_lap, \
             calculated_at_s = (SELECT session_time_s FROM race_state) \
             FROM stints s JOIN cars_now c ON s.stint_id = c.current_stint_id WHERE c.vehicle_id = 1",
        )
        .await;
        // 1.0 - t * 0.0005 energy over 100 s laps: 0.05 a lap, at 0.845 left after 310 s
        // 60 - t * 0.02 fuel: 2 L a lap, 53.8 L left
        assert_eq!(
            rows,
            [[
                "\"energy\"",
                "16.9",
                "15",
                "19",
                "0",
                "NULL",
                "100",
                "\"this stint\"",
                "\"first seen\"",
                "1",
                "1"
            ]],
            "{rows:?}"
        );
        // A rival's too, from what the recording has of it
        assert_eq!(number(&engineer, "SELECT COUNT(*) FROM stints").await, 2.0);
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM drivers_now").await,
            2.0
        );
    }

    #[test]
    fn the_lap_fuel_runs_out_on_is_the_games() {
        let conn = Connection::open_in_memory().unwrap();
        let mut used = lap_with(false, false, (1.0, 1.0));
        used.fuel_used = Some(2.0);
        let stint = Stint {
            own: vec![&used],
            baseline: vec![&used],
            baseline_source: Some("this stint"),
            baseline_session: None,
            avg_time: Some(100.0),
        };
        let sc = Scoring {
            session: None,
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::new(),
            player: None,
            event: Vec::new(),
            rules: Vec::new(),
        };
        // Halfway round lap 3, as the game numbers it, with 2.6 laps of fuel at 2 L a lap: out 0.1
        // into lap 6, so lap 5 is the last it finishes. With the lap not known, it's taken for the
        // opening lap: out 0.1 into lap 4
        for (lap, out, last) in [("3", 6.1, 5), ("NULL", 4.1, 3)] {
            let p = columns(&conn, &format!("{lap} AS lap, 5.2 AS fuel"));
            let row = projection(&sc, &BTreeMap::new(), 1, &p, &stint, 0.5, Some(500.0), true);
            let value = |name: &str| {
                row.iter()
                    .find(|(column, _)| *column == name)
                    .map(|(_, value)| value.clone())
                    .unwrap()
            };
            assert!(
                matches!(value("fuel_runs_out_lap"), Value::Real(at) if (at - out).abs() < 1e-9),
                "{row:?}"
            );
            assert_eq!(value("last_full_lap"), Value::Integer(last), "{row:?}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stints_strategy_columns_handle_missing_capacity_and_dual_limits() {
        let lookup = |row: &Columns, name: &str| {
            row.iter()
                .find(|(column, _)| *column == name)
                .map(|(_, value)| value.clone())
                .unwrap_or_else(|| panic!("missing column {name}: {row:?}"))
        };
        let assert_real_close = |row: &Columns, name: &str, expected: f64| {
            let actual = lookup(row, name);
            assert!(
                matches!(actual, Value::Real(v) if (v - expected).abs() < 1e-6),
                "{name}: expected {expected}, got {actual:?}"
            );
        };

        // (a) Short on both fuel and VE: verify stops_needed, *_to_finish_*, and *_deficit_*
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE session SET session_end_time = 5000.0", [])
            .unwrap();
        conn.execute(
            "INSERT INTO car_state (telemetry_id, vehicle_id, session_time, fuel_capacity) \
             VALUES ((SELECT MIN(id) FROM telemetry WHERE vehicle_id = 1), 1, 0.0, 60.0)",
            [],
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let row = query(
            &engineer,
            "SELECT s.limited_by, s.laps_needed, s.fuel_l, s.fuel_per_lap_l, s.tank_capacity_l, \
                    s.energy_left_pct, s.energy_per_lap_pct, s.margin_laps, \
                    s.stops_needed, s.fuel_to_finish_l, s.fuel_deficit_l, \
                    s.energy_to_finish_pct, s.energy_deficit_pct \
             FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id WHERE c.is_player = 1",
        )
        .await;
        assert_eq!(row.len(), 1, "{row:?}");
        let need: f64 = row[0][1].parse().unwrap();
        let fuel: f64 = row[0][2].parse().unwrap();
        let fuel_use: f64 = row[0][3].parse().unwrap();
        let cap: f64 = row[0][4].parse().unwrap();
        let energy_left: f64 = row[0][5].parse().unwrap();
        let energy_use: f64 = row[0][6].parse().unwrap();
        let margin: f64 = row[0][7].parse().unwrap();
        let stops: i64 = row[0][8].parse().unwrap();
        let fuel_need: f64 = row[0][9].parse().unwrap();
        let fuel_def: f64 = row[0][10].parse().unwrap();
        let energy_need: f64 = row[0][11].parse().unwrap();
        let energy_def: f64 = row[0][12].parse().unwrap();
        assert!(margin < 0.0, "expected short stint, got margin {margin}");
        assert!((fuel_need - need * fuel_use).abs() < 0.05, "{row:?}");
        assert!(fuel_def > 0.0 && (fuel_def - (need * fuel_use - fuel)).abs() < 0.05, "{row:?}");
        assert!((energy_need - need * energy_use).abs() < 0.05, "{row:?}");
        assert!(
            energy_def > 0.0 && (energy_def - (need * energy_use - energy_left)).abs() < 0.05,
            "{row:?}"
        );
        let full_stint = (cap / fuel_use).min(100.0 / energy_use);
        assert_eq!(stops, (-margin / full_stint).ceil() as i64, "{row:?}");
        // `quick` shows the same figures, once the thread has published them
        engineer.ask(Job::Progress).await.unwrap();
        let quick = run(&engineer, serde_json::json!({"command": "quick"})).await;
        let line = quick
            .lines()
            .find(|line| line.starts_with("STRATEGY "))
            .unwrap_or_else(|| panic!("{quick}"));
        for part in [
            format!("fuel {fuel_use:.2} L/lap"),
            format!("VE {energy_use:.2}%/lap"),
            format!("tank {cap:.1} L"),
            format!("to the flag {need:.1} laps, {fuel_need:.1} L, {energy_need:.1}% VE"),
            format!("{:.1} laps short on {}", -margin, row[0][0].trim_matches('"')),
            format!("{fuel_def:.1} L to add in total, {energy_def:.1}% VE to add in total"),
            format!(", {stops} stop"),
            "lap 4 ".to_owned(),
        ] {
            assert!(line.contains(&part), "{part} not in {line}");
        }
        // Not for another car the player has since been put in
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute(
            "INSERT INTO telemetry (epoch, vehicle_id, is_player, session_time) \
             SELECT epoch, 2, 1, session_time FROM telemetry ORDER BY id DESC LIMIT 1",
            [],
        )
        .unwrap();
        let quick = run(&engineer, serde_json::json!({"command": "quick"})).await;
        assert!(!quick.contains("STRATEGY"), "{quick}");
        conn.execute(
            "DELETE FROM telemetry WHERE id = (SELECT MAX(id) FROM telemetry)",
            [],
        )
        .unwrap();
        // Nothing to reach outside races: the use and the tank are still there
        conn.execute("UPDATE session SET session_type = 'practice'", [])
            .unwrap();
        drop(engineer);
        let engineer = reopen(&dir);
        engineer.ask(Job::Progress).await.unwrap();
        let quick = run(&engineer, serde_json::json!({"command": "quick"})).await;
        assert!(quick.contains("STRATEGY fuel "), "{quick}");
        assert!(quick.contains("| tank 60.0 L"), "{quick}");
        assert!(!quick.contains("to the flag"), "{quick}");
        assert_eq!(
            query(
                &engineer,
                "SELECT stops_needed, fuel_to_finish_l, fuel_deficit_l, energy_to_finish_pct,                         energy_deficit_pct                  FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id                  WHERE c.is_player = 1",
            )
            .await,
            [["NULL"; 5]]
        );
        conn.execute("UPDATE session SET session_type = 'race'", [])
            .unwrap();
        drop(conn);

        // (b) Fuel-limited with tank_capacity_l = NULL and 0.0 when short: stops_needed is NULL
        drop(engineer);
        for cap_sql in ["NULL", "0.0"] {
            let conn = super::super::tests::open_recording(dir.path());
            conn.execute(
                "UPDATE telemetry SET virtual_energy = NULL WHERE vehicle_id = 1",
                [],
            )
            .unwrap();
            conn.execute(
                &format!("UPDATE car_state SET fuel_capacity = {cap_sql} WHERE vehicle_id = 1"),
                [],
            )
            .unwrap();
            drop(conn);
            let engineer = reopen(&dir);
            let res = query(
                &engineer,
                "SELECT limited_by, margin_laps < 0, stops_needed, \
                        fuel_to_finish_l IS NOT NULL, fuel_deficit_l > 0, \
                        energy_to_finish_pct, energy_deficit_pct \
                 FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id WHERE c.is_player = 1",
            )
            .await;
            assert_eq!(
                res,
                [["\"fuel\"", "1", "NULL", "1", "1", "NULL", "NULL"]],
                "cap_sql={cap_sql}: {res:?}"
            );
        }

        // (c) Enough fuel to finish (margin_laps >= 0) with full_stint_laps == None
        // (fuel-only, virtual_energy = NULL, tank_capacity_l = NULL or 0): stops_needed = 0
        for cap_sql in ["NULL", "0.0"] {
            let conn = super::super::tests::open_recording(dir.path());
            conn.execute("UPDATE session SET session_end_time = 1800.0", [])
                .unwrap();
            conn.execute(
                "UPDATE telemetry SET virtual_energy = NULL WHERE vehicle_id = 1",
                [],
            )
            .unwrap();
            conn.execute(
                &format!("UPDATE car_state SET fuel_capacity = {cap_sql} WHERE vehicle_id = 1"),
                [],
            )
            .unwrap();
            drop(conn);
            let engineer = reopen(&dir);
            let enough = query(
                &engineer,
                "SELECT limited_by, margin_laps >= 0, stops_needed, \
                        fuel_deficit_l, energy_deficit_pct \
                 FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id WHERE c.is_player = 1",
            )
            .await;
            assert_eq!(
                enough,
                [["\"fuel\"", "1", "0", "0", "NULL"]],
                "cap_sql={cap_sql}: {enough:?}"
            );
        }

        // Direct projection() tests for (d) dual fuel+VE limits, (e) non-fraction VE, and boundaries
        let conn = Connection::open_in_memory().unwrap();
        let sess = columns(&conn, "'race' AS session_type, 36 AS max_laps");
        let me = columns(
            &conn,
            "1 AS vehicle_id, 1 AS position, 1 AS laps_completed, 0 AS laps_behind_leader",
        );
        let sc = Scoring {
            session: Some(sess),
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::from([(1, me.clone())]),
            player: Some(me),
            event: Vec::new(),
            rules: Vec::new(),
        };
        let mut baseline_lap = lap_with(false, false, (1.0, 1.0));
        baseline_lap.fuel_used = Some(2.0);
        baseline_lap.energy_start = Some(1.0);
        baseline_lap.energy_used = Some(0.05);
        let stint = Stint {
            own: vec![&baseline_lap],
            baseline: vec![&baseline_lap],
            baseline_source: Some("this stint"),
            baseline_session: None,
            avg_time: Some(100.0),
        };

        // (d1) Cross-resource min: limited_by = "fuel" (fuel_laps = 10, energy_laps = 15),
        // fuel_full = 30 > energy_full = 20, margin_laps = -25.0 -> stops_needed = ceil(25/20) = 2
        let p_fuel_min_ve = columns(
            &conn,
            "2 AS lap, 20.0 AS fuel, 60.0 AS fuel_capacity, 0.75 AS virtual_energy",
        );
        let fuel_min_ve = projection(
            &sc,
            &BTreeMap::new(),
            1,
            &p_fuel_min_ve,
            &stint,
            0.0,
            Some(200.0),
            true,
        );
        assert_eq!(lookup(&fuel_min_ve, "limited_by"), Value::Text("fuel".into()));
        assert_real_close(&fuel_min_ve, "margin_laps", -25.0);
        assert_eq!(lookup(&fuel_min_ve, "stops_needed"), Value::Integer(2));
        assert_real_close(&fuel_min_ve, "fuel_to_finish_l", 70.0);
        assert_real_close(&fuel_min_ve, "fuel_deficit_l", 50.0);
        assert_real_close(&fuel_min_ve, "energy_to_finish_pct", 175.0);
        assert_real_close(&fuel_min_ve, "energy_deficit_pct", 100.0);

        // (d2) Symmetric cross-resource min: limited_by = "energy" (energy_laps = 10, fuel_laps = 15),
        // energy_full = 25 > fuel_full = 20, margin_laps = -25.0 -> stops_needed = ceil(25/20) = 2
        let mut ve_longer_lap = lap_with(false, false, (1.0, 1.0));
        ve_longer_lap.fuel_used = Some(2.0);
        ve_longer_lap.energy_start = Some(1.0);
        ve_longer_lap.energy_used = Some(0.04);
        let ve_longer_stint = Stint {
            own: vec![&ve_longer_lap],
            baseline: vec![&ve_longer_lap],
            baseline_source: Some("this stint"),
            baseline_session: None,
            avg_time: Some(100.0),
        };
        let p_ve_min_fuel = columns(
            &conn,
            "2 AS lap, 30.0 AS fuel, 40.0 AS fuel_capacity, 0.40 AS virtual_energy",
        );
        let ve_min_fuel = projection(
            &sc,
            &BTreeMap::new(),
            1,
            &p_ve_min_fuel,
            &ve_longer_stint,
            0.0,
            Some(200.0),
            true,
        );
        assert_eq!(
            lookup(&ve_min_fuel, "limited_by"),
            Value::Text("energy".into())
        );
        assert_real_close(&ve_min_fuel, "margin_laps", -25.0);
        assert_eq!(lookup(&ve_min_fuel, "stops_needed"), Value::Integer(2));

        // (d3) Fuel-limited with missing/zero tank_capacity_l while VE is present:
        // stops_needed MUST be NULL (must NOT fall back to VE's 20-lap full stint)
        for cap_sql in ["NULL", "0.0"] {
            let p_fuel_no_cap = columns(
                &conn,
                &format!(
                    "2 AS lap, 20.0 AS fuel, {cap_sql} AS fuel_capacity, 0.75 AS virtual_energy"
                ),
            );
            let fuel_no_cap = projection(
                &sc,
                &BTreeMap::new(),
                1,
                &p_fuel_no_cap,
                &stint,
                0.0,
                Some(200.0),
                true,
            );
            assert_eq!(lookup(&fuel_no_cap, "limited_by"), Value::Text("fuel".into()));
            assert_real_close(&fuel_no_cap, "margin_laps", -25.0);
            assert_eq!(
                lookup(&fuel_no_cap, "stops_needed"),
                Value::Null,
                "cap_sql={cap_sql}: must not fall back to VE"
            );
        }

        // (d4) Exact ceil boundaries (margin = 0 -> 0, -20/20 -> 1, -20.01/20 -> 2) & NULL session
        for (ve, expected_stops) in [
            (1.75, 0),
            (0.75, 1),
            (0.7495, 2),
            // Short by a rounding error
            (1.75 - 1e-12, 0),
            (0.75 - 1e-12, 1),
        ] {
            let p_bound = columns(
                &conn,
                &format!("2 AS lap, 80.0 AS fuel, 60.0 AS fuel_capacity, {ve} AS virtual_energy"),
            );
            let bound = projection(
                &sc,
                &BTreeMap::new(),
                1,
                &p_bound,
                &stint,
                0.0,
                Some(200.0),
                true,
            );
            assert_eq!(
                lookup(&bound, "stops_needed"),
                Value::Integer(expected_stops),
                "ve={ve}"
            );
        }
        let no_session = Scoring {
            session: None,
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::new(),
            player: None,
            event: Vec::new(),
            rules: Vec::new(),
        };
        let practice = projection(
            &no_session,
            &BTreeMap::new(),
            1,
            &p_fuel_min_ve,
            &stint,
            0.0,
            Some(200.0),
            true,
        );
        for col in [
            "stops_needed",
            "fuel_to_finish_l",
            "fuel_deficit_l",
            "energy_to_finish_pct",
            "energy_deficit_pct",
        ] {
            assert_eq!(lookup(&practice, col), Value::Null, "{col}");
        }

        // (e) Non-fraction virtual_energy > 1.0 -> energy_*_pct NULL, stops_needed NULL when short
        // and 0 when margin_laps >= 0 (even though full_stint_laps is None)
        let mut non_frac_lap = lap_with(false, false, (1.0, 1.0));
        non_frac_lap.fuel_used = Some(2.0);
        non_frac_lap.energy_start = Some(100.0);
        non_frac_lap.energy_used = Some(5.0);
        let non_frac_stint = Stint {
            own: vec![&non_frac_lap],
            baseline: vec![&non_frac_lap],
            baseline_source: Some("this stint"),
            baseline_session: None,
            avg_time: Some(100.0),
        };
        let p_non_frac = columns(
            &conn,
            "2 AS lap, 40.0 AS fuel, 60.0 AS fuel_capacity, 50.0 AS virtual_energy",
        );
        let non_frac = projection(
            &sc,
            &BTreeMap::new(),
            1,
            &p_non_frac,
            &non_frac_stint,
            0.0,
            Some(200.0),
            true,
        );
        assert_eq!(lookup(&non_frac, "limited_by"), Value::Text("energy".into()));
        assert_eq!(lookup(&non_frac, "energy_left_pct"), Value::Null);
        assert_eq!(lookup(&non_frac, "energy_to_finish_pct"), Value::Null);
        assert_eq!(lookup(&non_frac, "energy_deficit_pct"), Value::Null);
        assert_eq!(lookup(&non_frac, "stops_needed"), Value::Null);
        assert_real_close(&non_frac, "fuel_to_finish_l", 70.0);
        assert_real_close(&non_frac, "fuel_deficit_l", 30.0);

        let p_non_frac_enough = columns(
            &conn,
            "2 AS lap, 80.0 AS fuel, 60.0 AS fuel_capacity, 200.0 AS virtual_energy",
        );
        let non_frac_enough = projection(
            &sc,
            &BTreeMap::new(),
            1,
            &p_non_frac_enough,
            &non_frac_stint,
            0.0,
            Some(200.0),
            true,
        );
        assert_eq!(lookup(&non_frac_enough, "stops_needed"), Value::Integer(0));
        assert_real_close(&non_frac_enough, "fuel_deficit_l", 0.0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queries_can_join_both_kinds_of_tables_but_never_write() {
        let (_dir, engineer) = race();
        let rows = query(
            &engineer,
            "SELECT COUNT(*) > 0 FROM lap_stats l JOIN telemetry t ON t.id = l.first_id",
        )
        .await;
        assert_eq!(rows, [["1"]]);

        for (sql, expected) in [
            ("DELETE FROM session", "only SELECT"),
            (
                "WITH x AS (SELECT 1) DELETE FROM lap_stats",
                "not authorized",
            ),
            ("PRAGMA query_only = 1", "not authorized"),
            (
                "SELECT * FROM lap_stats; DROP TABLE lap_stats",
                "not authorized",
            ),
        ] {
            let error = engineer
                .run(
                    serde_json::from_value(serde_json::json!({"command": "sql", "query": sql}))
                        .unwrap(),
                )
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{sql}: {error:#}");
        }
        // And nothing was changed for the thread's own writes
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM cars_now").await,
            2.0
        );
        let table_info = query(&engineer, "PRAGMA table_info(lap_stats)").await;
        assert!(table_info.iter().any(|row| row[1] == "\"stint_id\""));
    }

    fn sample_brief_row(lap: u32, trigger: &str) -> BriefRow {
        use crate::engineer::analyst::brief::{
            Brief, BriefCheckState, BriefSnapshot, InvalidateTag, Posture,
        };
        let snapshot = BriefSnapshot {
            as_of_session_time_s: 1800.0,
            trigger: trigger.into(),
            baseline: BriefCheckState {
                lap,
                under_fcy: true,
                pit_stops: 0,
                wetness_step: 0,
                rain_level: 0,
            },
            box_this_lap: false,
            brief: Brief {
                posture: Posture::OverrideEngine,
                call: "Box now under FCY for Mediums.".into(),
                why: "FCY cuts the pit loss.".into(),
                pilot_context: None,
                contingencies: Vec::new(),
                invalidate_when: vec![InvalidateTag::FcyEnds],
                invalidate_note: None,
            },
        };
        BriefRow::new(&snapshot, false)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn set_brief_replaces_single_row_and_clears_on_none() {
        let (_dir, engineer) = race();
        let rows = async || {
            query(
                &engineer,
                "SELECT as_of_lap, wake_trigger, posture, stale, brief_text FROM brief_now",
            )
            .await
        };
        engineer
            .set_brief(Some(sample_brief_row(10, "full_course_yellow")))
            .await
            .unwrap();
        let first = rows().await;
        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(
            first[0][..4],
            ["10", "\"full_course_yellow\"", "\"override_engine\"", "0"]
        );
        assert!(first[0][4].contains("BRIEF as_of=L10"), "{first:?}");
        engineer
            .set_brief(Some(sample_brief_row(12, "rival_pitted")))
            .await
            .unwrap();
        let second = rows().await;
        assert_eq!(second.len(), 1, "{second:?}");
        assert_eq!(second[0][..2], ["12", "\"rival_pitted\""]);
        engineer.set_brief(None).await.unwrap();
        assert!(rows().await.is_empty());
        // Mirrored even when the wake that published it was dropped before the thread got to it
        let (reply, answer) = tokio::sync::oneshot::channel();
        drop(answer);
        let job = Job::SetBrief(Some(sample_brief_row(14, "our_pit_stop")));
        engineer.inner.data.send(Request { job, reply }).unwrap();
        assert_eq!(rows().await[0][..2], ["14", "\"our_pit_stop\""]);
    }

    #[test]
    fn body_severity_sums_the_zones_named() {
        assert_eq!(body_severity(Some("front 2, rear 2")), 4);
        assert_eq!(body_severity(Some("front_left 1")), 1);
        assert_eq!(body_severity(Some("none")), 0);
        assert_eq!(body_severity(None), 0);
    }

    /// The race analyst reads the player's race from the tables of how things are now: its wake
    /// gate's with every progress snapshot, its digest's when it wakes.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_analyst_reads_the_race_from_the_tables_of_how_things_are_now() {
        let (_dir, engineer) = race();
        engineer.ask(Job::Progress).await.unwrap();
        let progress = engineer.progress().unwrap();
        let now = progress.race.expect("a race with the player's car in it");
        assert_eq!(now.phase.as_deref(), Some("green"));
        assert!(now.lap >= 3 && now.session_time_s > 300.0, "{now:?}");
        assert!(!now.under_fcy && !now.tire_flat_or_detached && !now.parts_detached);
        assert_eq!((now.max_damage, now.pit_stops, now.penalties), (0.0, 0, 0));

        let race = engineer.analyst_race().await.unwrap();
        assert_eq!((race.track.as_str(), race.lap), ("Test Ring", now.lap));
        assert!(race.time_or_laps_left.ends_with(" left"), "{race:?}");
        assert_eq!(race.rivals.len(), 1, "{race:?}");
        let rival = &race.rivals[0];
        assert_eq!(rival.name, "Lena Fischer");
        assert_eq!(rival.compound, "Medium");
        assert!(rival.summary.starts_with("pit stops "), "{rival:?}");
        assert!(rival.vehicle_id.is_some(), "{rival:?}");
        // Without a strategy engine, nothing in `strategy_now` to say
        assert_eq!(race.strategy, None);
    }

    #[test]
    fn the_analysts_strategy_is_strategy_now_in_words() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO race_state (track) VALUES ('Test Ring');
             INSERT INTO cars_now (vehicle_id, is_player, car_number, vehicle_class, \
                 class_position, lap) \
             VALUES (1, 1, '22', 'LMP2', 2, 5), (12, 0, '7', 'LMP2', 1, 5);
             INSERT INTO strategy_now (kind, rank, summary) VALUES \
                 ('rival', NULL, 'vehicle 12: stops ~L31'), ('plan', 2, '#2 box now'), \
                 ('plan', 1, '#1 stay out'), ('search', NULL, '1024 races'), \
                 ('pace', NULL, 'Medium: 100 s'), ('calibration', NULL, 'use 3 L a lap');",
        )
        .unwrap();
        let race = analyst_race(&conn).unwrap();
        assert_eq!(
            race.strategy.as_deref(),
            Some(
                "calibration: use 3 L a lap\npace: Medium: 100 s\nsearch: 1024 races\n\
                 plan: #1 stay out\nplan: #2 box now\nrival: vehicle 12: stops ~L31"
            )
        );
        // The rival as `score_custom_plan` names it, and as the strategy rows do
        let rival = &race.rivals[0];
        assert_eq!(
            (rival.car_number.as_str(), rival.vehicle_id),
            ("7", Some(12))
        );

        // Before the race's first plans, the calibration alone: it says there are none yet
        conn.execute("DELETE FROM strategy_now WHERE kind <> 'calibration'", [])
            .unwrap();
        assert_eq!(
            analyst_race(&conn).unwrap().strategy.as_deref(),
            Some(
                "calibration: use 3 L a lap\n\
                 plan: none yet, the strategy engine hasn't published plans for this race"
            )
        );

        conn.execute("DELETE FROM strategy_now", []).unwrap();
        assert_eq!(analyst_race(&conn).unwrap().strategy, None);
    }

    /// The analyst's `sql` reads the derived tables only: nothing of the recording attached under
    /// them, however it's named or joined, and no `PRAGMA`. The answer path's `sql` still reads all
    /// of it, before and after.
    #[tokio::test(flavor = "multi_thread")]
    async fn analyst_sql_allows_derived_tables_and_denies_attached_recording_tables() {
        let (_dir, engineer) = race();
        engineer.sync().await.unwrap();
        engineer
            .set_brief(Some(sample_brief_row(10, "full_course_yellow")))
            .await
            .unwrap();
        let brief = engineer
            .analyst_sql("SELECT posture, brief_text FROM brief_now".into(), 10)
            .await
            .unwrap();
        assert!(brief.contains("override_engine"), "{brief}");
        // Nothing about the recording's ids, which it can't read
        assert!(!brief.contains("vehicle_id"), "{brief}");
        for allowed in [
            "SELECT lap FROM lap_stats LIMIT 1",
            "SELECT * FROM weather_now",
            "SELECT COUNT(*) FROM cars_now",
            "WITH laps AS (SELECT lap FROM main.lap_stats) SELECT MAX(lap) FROM laps",
            "WITH laps AS (SELECT lap FROM main.lap_stats) SELECT COUNT(*) FROM laps",
        ] {
            let out = engineer.analyst_sql(allowed.into(), 10).await;
            assert!(out.is_ok(), "{allowed}: {out:?}");
        }
        let laps = engineer
            .analyst_sql("SELECT lap FROM lap_stats".into(), 2)
            .await
            .unwrap();
        assert!(laps.contains("(stopped at 2 rows)"), "{laps}");
        for denied in [
            "SELECT id FROM recording.telemetry LIMIT 1",
            "SELECT id FROM telemetry LIMIT 1",
            "SELECT 1 FROM telemetry LIMIT 1",
            "SELECT COUNT(*) FROM telemetry",
            "SELECT COUNT(*) FROM RECORDING.Telemetry",
            "SELECT COUNT(*) FROM (SELECT 1 FROM telemetry)",
            "SELECT l.lap FROM lap_stats l JOIN telemetry t ON t.id = l.first_id",
            "SELECT lap FROM lap_stats WHERE first_id IN (SELECT id FROM standings)",
            "SELECT name FROM recording.sqlite_master",
            "SELECT COUNT(*) FROM lap_stats NATURAL JOIN telemetry",
            "SELECT lap_distance FROM (SELECT NULL AS lap_distance) x \
             FULL JOIN recording.telemetry USING (lap_distance) \
             WHERE lap_distance IS NOT NULL ORDER BY lap_distance DESC LIMIT 3",
            "PRAGMA table_info(telemetry)",
            "SELECT * FROM pragma_table_list",
        ] {
            let out = engineer.analyst_sql(denied.into(), 10).await;
            assert!(out.is_err(), "{denied}: {out:?}");
            // The answer path's `sql` reads it, the recording attached again: the analyst's alone
            // can't
            let answer = engineer
                .ask(Job::Sql {
                    query: denied.into(),
                    limit: Some(10),
                })
                .await;
            assert!(answer.is_ok(), "{denied}");
        }
        for denied in [
            "PRAGMA table_info(lap_stats)",
            "  /* a comment */ pragma table_list",
            "ATTACH DATABASE 'other.db' AS recording",
            "DELETE FROM brief_now",
            "SELECT 1; DELETE FROM brief_now",
        ] {
            let out = engineer.analyst_sql(denied.into(), 10).await;
            assert!(out.is_err(), "{denied}: {out:?}");
        }
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM brief_now").await,
            1.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hard_prompt_and_schemas_document_every_column() {
        let hard = include_str!("../answer/hard.md");
        let derived_docs = format!("{hard}\n{DERIVED_SCHEMA}");
        let (_dir, engineer) = race();
        for table in STREAM_TABLES.into_iter().chain(NOW_TABLES) {
            let columns = query(&engineer, &format!("PRAGMA table_info({table})")).await;
            assert!(!columns.is_empty(), "{table}");
            for column in columns {
                let name = column[1].trim_matches('"');
                assert!(
                    derived_docs.contains(&format!("`{name}`")),
                    "{table}.{name}"
                );
            }
        }
        for table in ["telemetry", "telemetry_wheel", "car_state"] {
            let columns = query(&engineer, &format!("PRAGMA table_info({table})")).await;
            assert!(!columns.is_empty(), "{table}");
            for column in columns {
                let name = column[1].trim_matches('"');
                assert!(RAW_SCHEMA.contains(&format!("`{name}`")), "{table}.{name}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sql_rejects_large_values_and_recovers_after_errors() {
        let (_dir, engineer) = race();
        for sql in ["SELECT randomblob(2097152)", "SELECT hex(zeroblob(600000))"] {
            let error = engineer
                .run(
                    serde_json::from_value(serde_json::json!({
                        "command": "sql", "query": sql
                    }))
                    .unwrap(),
                )
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("too big"), "{sql}: {error:#}");
        }
        // Authorizer and limits are restored after failure: current-state writes and
        // ordinary model queries still work on this same worker connection.
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM cars_now").await,
            2.0
        );
        assert_eq!(
            query(&engineer, "SELECT zeroblob(16)").await,
            [["<16 bytes>"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sql_has_hard_row_and_byte_limits() {
        let (_dir, engineer) = race();
        let rows = run(&engineer, serde_json::json!({
            "command": "sql", "limit": 1000000,
            "query": "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<1000) SELECT x FROM n"
        })).await;
        assert!(rows.contains("stopped at 200 rows"), "{rows}");
        let bytes = run(&engineer, serde_json::json!({
            "command": "sql", "limit": 200,
            "query": "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<200) SELECT char(1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31) FROM n"
        })).await;
        assert!(bytes.len() <= SQL_MAX_BYTES, "{}", bytes.len());
        assert!(bytes.contains("byte limit"), "{bytes}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_session_starts_the_tables_over() {
        let (dir, engineer) = race();
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            4.0
        );
        let conn = super::super::tests::open_recording(dir.path());
        // An opponent's clock alone doesn't start one
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap) VALUES (2, 0, 0, 1)",
            [],
        )
        .unwrap();
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            4.0
        );
        // The player's does
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time) VALUES (1, 1, 0, 1, 0)",
            [],
        )
        .unwrap();
        let first = number(&engineer, "SELECT session_first_id FROM race_state").await;
        assert!(first > 1.0, "{first}");
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            1.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_epoch_starts_the_tables_over_without_the_players_clock() {
        let (dir, engineer) = race();
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            4.0
        );
        let conn = super::super::tests::open_recording(dir.path());
        // Another session: no row of it yet, the player's or anyone's
        bono_sim::sql::begin_epoch(&conn, i64::MAX, bono_sim::sql::EpochReason::Session).unwrap();
        engineer.sync().await.unwrap();
        // Told the current-state tables have no player yet, before the rows
        for table in ["lap_stats", "cars_now"] {
            let rows = query(&engineer, &format!("SELECT COUNT(*) FROM {table}")).await;
            assert_eq!(rows.last(), Some(&vec!["0".to_owned()]), "{table}");
        }
        // Its first row: the same slot, the clock later than the last session's
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time) VALUES (1, 1, 5000, 1, 5000)",
            [],
        )
        .unwrap();
        let top: i64 = conn
            .query_row("SELECT MAX(id) FROM telemetry", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            number(&engineer, "SELECT session_first_id FROM race_state").await,
            top as f64
        );
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1"
            )
            .await,
            1.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_in_the_file_before_this_one_is_skipped() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time) VALUES (1, 1, 0, 1, 0)",
            [],
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM lap_stats").await,
            1.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sectors_are_as_many_as_the_simulator_times() {
        let (dir, engineer) = race();
        assert_eq!(
            number(&engineer, "SELECT sector_count FROM race_state").await,
            3.0
        );
        // Each complete lap's official sectors, which add up to its official time
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_sector_stats WHERE vehicle_id = 2"
            )
            .await,
            9.0
        );
        let lap = "SELECT SUM(s.time_s) - l.official_time_s FROM lap_sector_stats s \
                   JOIN lap_stats l USING (vehicle_id, lap) WHERE vehicle_id = 2 AND lap = 2";
        assert!(number(&engineer, lap).await.abs() < 1e-9);
        assert_eq!(
            number(
                &engineer,
                "SELECT time_s FROM lap_sector_stats WHERE vehicle_id = 2 AND lap = 2 AND sector = 2"
            )
            .await,
            35.0
        );
        // The newest standing's, one row a sector
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM sectors_now WHERE vehicle_id = 1"
            )
            .await,
            3.0
        );
        let last = number(
            &engineer,
            "SELECT last_lap_s FROM sectors_now WHERE vehicle_id = 2 AND sector = 3",
        )
        .await;
        assert!((last - 34.8).abs() < 1e-9, "{last}");

        // A local yellow in the second sector
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute(
            "UPDATE session_sector SET local_yellow = 1 \
             WHERE session_id = (SELECT MAX(id) FROM session) AND sector = 1",
            [],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            number(&engineer, "SELECT local_yellow FROM race_state").await,
            1.0
        );
        let quick = run(&engineer, serde_json::json!({"command": "quick"})).await;
        assert!(quick.contains("local yellow in sector 2"), "{quick}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_tracks_sectors_are_the_simulators() {
        let (dir, engineer) = race();
        // Another split of the lap than the simulator's
        std::fs::write(
            dir.path().join(crate::track::TRACK_FILE),
            serde_json::json!({
                "name": "Test Ring",
                "length": 1000.0,
                "source_track": "Test Ring",
                "sector": [
                    {"name": "1", "marker": 0.2}, {"name": "2", "marker": 0.5},
                    {"name": "3", "marker": 0.8}, {"name": "4", "marker": 1.0},
                ],
            })
            .to_string(),
        )
        .unwrap();
        // The session's start known, as it is once the tables have read the recording
        engineer.sync().await.unwrap();
        let track = run(&engineer, serde_json::json!({"command": "track"})).await;
        assert!(track.contains("sectors timing"), "{track}");
        assert!(
            track.contains("SECTORS S1 ends 300 m, S2 ends 650 m, S3 ends 1000 m"),
            "{track}"
        );

        // Lines out of the window, or never crossed: what was seen of them this session stands
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("UPDATE telemetry SET sector = 0", []).unwrap();
        drop(conn);
        let track = run(&engineer, serde_json::json!({"command": "track"})).await;
        assert!(track.contains("sectors timing"), "{track}");
        assert!(
            track.contains("SECTORS S1 ends 300 m, S2 ends 650 m, S3 ends 1000 m"),
            "{track}"
        );

        // Without the lines ever seen, the description's four can't stand for the three
        drop(engineer);
        let engineer = reopen(&dir);
        engineer.sync().await.unwrap();
        let track = run(&engineer, serde_json::json!({"command": "track"})).await;
        assert!(track.contains("sectors none"), "{track}");
        assert!(!track.contains("SECTORS "), "{track}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_track_is_its_description_lined_up_with_the_laps() {
        let (_dir, engineer) = shifted_ring();
        engineer.sync().await.unwrap();
        let track = run(&engineer, serde_json::json!({"command": "track"})).await;
        assert!(
            track.contains("TRACK \"Shifted Ring\" | length 2000 m"),
            "{track}"
        );
        assert!(track.contains("SOURCE "), "{track}");
        let parse_m = |prefix: &str| -> i64 {
            let rest = track
                .split_once(prefix)
                .unwrap_or_else(|| panic!("missing `{prefix}` in:\n{track}"))
                .1;
            rest.split_once(" m")
                .unwrap_or_else(|| panic!("missing ` m` after `{prefix}` in:\n{track}"))
                .0
                .parse()
                .unwrap_or_else(|e| panic!("bad integer after `{prefix}` ({e}) in:\n{track}"))
        };
        let shift = parse_m("calibration calibrated (shift ");
        assert!((shift + 150).abs() <= 5, "shift={shift}\n{track}");
        // Where the car slows
        let t1 = track
            .lines()
            .find(|line| line.starts_with("T1 "))
            .unwrap_or_else(|| panic!("missing T1 line in:\n{track}"));
        let apex: i64 = t1
            .split_once("(apex ")
            .and_then(|(_, rest)| rest.split_once(" m)"))
            .unwrap_or_else(|| panic!("missing apex in `{t1}`"))
            .0
            .parse()
            .unwrap();
        assert!((apex - 300).abs() <= 5, "apex={apex}\n{track}");
        let pit_entry = parse_m("PIT LANE entry ");
        assert!(
            (pit_entry - 1750).abs() <= 5,
            "pit_entry={pit_entry}\n{track}"
        );

        // Quick and the corners use the same correction
        let quick = run(&engineer, serde_json::json!({"command": "quick"})).await;
        assert!(quick.contains("TRACK"), "{quick}");
        let apex = number(
            &engineer,
            "SELECT apex_m FROM corner_passes WHERE lap = 2 AND turn_index = 1",
        )
        .await;
        assert!((apex - 300.0).abs() < 5.0, "{apex}");
        assert_eq!(
            number(
                &engineer,
                "SELECT corner_source = 'track data' FROM race_state"
            )
            .await,
            1.0
        );
    }

    #[test]
    fn format_track_summary_converts_fractions_to_metres_and_formats_pit_losses() {
        let track = serde_json::json!({
            "name": "Monza",
            "borrowed": {"sim": "iRacing", "layout": "Autodromo Nazionale Monza", "length": 5793.0},
            "pitentry": 0.96,
            "pitexit": 0.04,
            "sector": [
                {"name": "1", "marker": 0.33},
                {"name": "2", "marker": 0.67},
                {"name": "3", "marker": 1.0}
            ],
            "time": [{
                "gt3": [{"name": "dt", "time": 19}, {"name": "pit", "time": 61}],
                "hyp": [{"name": "pit", "time": 87.5}]
            }],
            "turn": [
                {"number": 1, "name": "Rettifilo", "direction": 1, "scale": 2, "start": 0.14, "marker": 0.16, "end": 0.18},
                {"number": "2a", "direction": 0, "start": 0.20, "end": 0.24},
                {"number": 11, "name": "Parabolica", "direction": 1, "scale": 4, "start": 0.90, "marker": 0.95, "end": 0.02}
            ],
            "straight": [{"name": "Main Straight", "start": 0.96, "end": 0.15}]
        });
        let cal = Some(Calibration {
            shift: -12.4,
            matched: 8,
            turns: 11,
            vehicle: 1,
            lap: 2,
            player: true,
        });
        let out = format_track_summary(&track, Some(5000.0), cal, "timing");
        assert!(
            out.contains(
                "TRACK \"Monza\" | length 5000 m | sectors timing | calibration calibrated (shift -12 m) | borrowed from \"iRacing\" \"Autodromo Nazionale Monza\""
            ),
            "{out}"
        );
        assert!(out.contains("PIT LOSS "), "{out}");
        assert!(
            out.contains("gt3: dt 19s, pit 61s") && out.contains("hyp: pit 87.5s"),
            "{out}"
        );
        assert!(out.contains("PIT LANE entry 4800 m, exit 200 m"), "{out}");
        assert!(
            out.contains("SECTORS S1 ends 1650 m, S2 ends 3350 m, S3 ends 5000 m"),
            "{out}"
        );
        assert!(
            out.contains("T1 \"Rettifilo\" right scale 2 700-900 m (apex 800 m)"),
            "{out}"
        );
        // String turn number + missing optional name, scale, and apex
        assert!(out.contains("T2a left 1000-1200 m"), "{out}");
        assert!(!out.contains("T2a left 1000-1200 m (apex"), "{out}");
        // Wrap-around turn across start/finish line
        assert!(
            out.contains("T11 \"Parabolica\" right scale 4 4500-100 m (apex 4750 m)"),
            "{out}"
        );
        assert!(
            out.contains("STRAIGHTS \"Main Straight\" 4800-750 m"),
            "{out}"
        );
        assert!(
            out.lines().last().is_some_and(
                |line| line.starts_with("SOURCE ") && line.contains("Bono track catalog")
            ),
            "{out}"
        );

        // Plain map pit-loss format with non-integer times + partial pit lane (exit only)
        let plain_map = serde_json::json!({
            "name": "Spa",
            "pitexit": 0.05,
            "time": [{"gt3": {"pit": 61.25, "dt": 19, "sng10": 29.5}}]
        });
        let plain_out = format_track_summary(&plain_map, Some(7000.0), None, "none");
        assert!(
            plain_out.contains(
                "TRACK \"Spa\" | length 7000 m | sectors none | calibration uncalibrated"
            ),
            "{plain_out}"
        );
        assert!(!plain_out.contains("borrowed"), "{plain_out}");
        assert!(
            plain_out.contains("PIT LOSS gt3: dt 19s, pit 61.25s, sng10 29.5s"),
            "{plain_out}"
        );
        assert!(plain_out.contains("PIT LANE exit 350 m"), "{plain_out}");
        assert!(!plain_out.contains("entry"), "{plain_out}");
        assert!(!plain_out.contains("SECTORS "), "{plain_out}");

        // Uncalibrated + missing length: never panics or emits NaN, emits fractions cleanly
        let minimal = serde_json::json!({
            "name": "Unknown",
            "pitentry": 0.9,
            "sector": [{"name": "1", "marker": 0.5}, {"name": "2", "marker": 1.0}],
            "turn": [{"number": 1, "start": 0.1, "marker": 0.15, "end": 0.2}],
            "straight": [{"name": "Back", "start": 0.3, "end": 0.6}]
        });
        let fallback = format_track_summary(&minimal, None, None, "track data");
        assert!(
            fallback.contains(
                "TRACK \"Unknown\" | length unknown | sectors track data | calibration uncalibrated"
            ),
            "{fallback}"
        );
        assert!(fallback.contains("PIT LANE entry 0.900"), "{fallback}");
        assert!(
            fallback.contains("SECTORS S1 ends 0.500, S2 ends 1.000"),
            "{fallback}"
        );
        assert!(
            fallback.contains("T1 0.100-0.200 (apex 0.150)"),
            "{fallback}"
        );
        assert!(fallback.contains("STRAIGHTS \"Back\" 0.300-0.600"), "{fallback}");
        assert!(!fallback.contains("NaN"), "{fallback}");
        assert!(!fallback.contains("inf"), "{fallback}");

        // Untrusted text escaping: newlines and control chars cannot forge output lines
        let injected = serde_json::json!({
            "name": "Evil\nPIT LOSS forged",
            "source": "Catalog\nFAKE_SOURCE",
            "borrowed": {"sim": "Sim\r\nFAKE", "layout": "Lay\x07out"},
            "time": [{"gt3\nFAKE": [{"name": "pit\nFAKE", "time": 42}]}],
            "turn": [{"number": "1\nFAKE", "name": "Turn\nFORGED", "start": 0.1, "end": 0.2}],
            "straight": [{"name": "Main\nFORGED_STRAIGHT", "start": 0.5, "end": 0.7}]
        });
        let escaped = format_track_summary(&injected, Some(1000.0), None, "none");
        assert_eq!(escaped.lines().count(), 6, "{escaped}");
        assert!(
            !escaped.lines().any(|line| {
                line.starts_with("PIT LOSS forged")
                    || line.starts_with("FAKE")
                    || line.starts_with("FORGED")
            }),
            "{escaped}"
        );
        assert!(escaped.contains("\\u{000a}"), "{escaped}");
        assert!(escaped.contains("\\u{000d}"), "{escaped}");
        assert!(escaped.contains("\\u{0007}"), "{escaped}");

        // Unicode line separators, BiDi controls, and oversized `source` strings must be escaped/capped
        let tricky_source = serde_json::json!({
            "name": "Track",
            "source": "Catalog\u{2028}PIT LOSS gt3\u{202e}spoof",
            "turn": [{"number": 1, "start": 0.1, "end": 0.2}]
        });
        let tricky = format_track_summary(&tricky_source, Some(1000.0), None, "none");
        assert!(tricky.contains("\\u{2028}"), "{tricky}");
        assert!(tricky.contains("\\u{202e}"), "{tricky}");
        assert!(!tricky.contains('\u{2028}'), "{tricky}");
        assert!(!tricky.contains('\u{202e}'), "{tricky}");

        let long_source = serde_json::json!({
            "name": "Track",
            "source": "A".repeat(200),
            "turn": [{"number": 1, "start": 0.1, "end": 0.2}]
        });
        let capped = format_track_summary(&long_source, Some(1000.0), None, "none");
        let source_line = capped.lines().find(|l| l.starts_with("SOURCE ")).unwrap();
        assert!(source_line.contains('\u{2026}'), "{source_line}");
        assert!(source_line.chars().count() <= 140, "{source_line}");
    }

    // ----------------------------------------------------------------------- progress

    use bono_sim::{
        recorder::Recorder,
        sys::{bono_session_info, bono_standing, bono_telemetry},
    };

    /// A session of the player's car alone (vehicle 1, "Ana Lopes"), `t` seconds in and `laps`
    /// laps completed, as the simulator's scoring has it.
    fn scoring(kind: &str, t: f64, laps: i64) -> (bono_session_info, Vec<bono_standing>) {
        let mut session = bono_session_info::default();
        session.session_time = Some(t).into();
        session.track = Some("Test Ring".to_owned()).into();
        session.track_length = Some(1000.0).into();
        session.session_type = Some(kind.to_owned()).into();
        session.phase = Some("green".to_owned()).into();
        let mut standing = bono_standing::default();
        standing.session_time = Some(t).into();
        standing.vehicle_id = Some(1).into();
        standing.is_player = Some(true).into();
        standing.driver = Some("Ana Lopes".to_owned()).into();
        standing.laps_completed = Some(laps).into();
        (session, vec![standing])
    }

    /// The player's car `t` seconds into a `kind` session with `laps` laps completed, recorded.
    fn drive(recorder: &Recorder, kind: &str, t: f64, laps: i64) {
        let (session, standings) = scoring(kind, t, laps);
        recorder.push_scoring(session, standings);
        let mut telemetry = bono_telemetry::default();
        telemetry.vehicle_id = Some(1).into();
        telemetry.session_time = Some(t).into();
        telemetry.lap = Some(laps + 1).into();
        telemetry.lap_distance = Some(t * 10.0 % 1000.0).into();
        telemetry.speed = Some(10.0).into();
        if recorder.wants_telemetry(1, t, 10.0) {
            recorder.push_telemetry(&telemetry);
        }
    }

    /// The player's car `t` seconds into the session with `laps` laps completed, going `speed`
    /// m/s, written straight into the recording in one transaction.
    fn append(dir: &tempfile::TempDir, t: f64, laps: i64, speed: f64) {
        let mut conn = super::super::tests::open_recording(dir.path());
        let tx = conn.transaction().unwrap();
        append_rows(&tx, t, laps, speed);
        tx.commit().unwrap();
    }

    /// `append`'s rows, written on `conn`.
    fn append_rows(conn: &Connection, t: f64, laps: i64, speed: f64) {
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, speed) \
             VALUES (1, 1, ?1, ?2, ?3)",
            params![t, laps + 1, speed],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO standings (vehicle_id, is_player, session_time, laps_completed, driver) \
             VALUES (1, 1, ?1, ?2, 'Ana Lopes')",
            params![t, laps],
        )
        .unwrap();
    }

    /// A progress snapshot published now, the tables caught up first. The thread publishes none
    /// of its own after this: a test's snapshots are the ones it asks for.
    async fn tick(engineer: &Engineer) -> Progress {
        engineer.ask(Job::Progress).await.unwrap();
        engineer.progress().expect("a snapshot was just published")
    }

    /// Asks for snapshots until one is `wanted`, while a recorder is still writing.
    async fn tick_until(engineer: &Engineer, wanted: impl Fn(&Progress) -> bool) -> Progress {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if engineer.ask(Job::Progress).await.is_ok()
                && let Some(progress) = engineer.progress()
                && wanted(&progress)
            {
                return progress;
            }
            assert!(Instant::now() < deadline, "{:?}", engineer.progress());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits for the thread to publish a snapshot on its own that's `wanted`.
    async fn published(engineer: &Engineer, wanted: impl Fn(&Progress) -> bool) -> Progress {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(progress) = engineer.progress()
                && wanted(&progress)
            {
                return progress;
            }
            assert!(Instant::now() < deadline, "{:?}", engineer.progress());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publishes_progress_once_caught_up() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        let weekend = recorder.epoch();
        for t in 0..10 {
            drive(&recorder, "practice", t as f64, 2);
        }
        // Another session: another epoch
        for t in 0..=20 {
            drive(&recorder, "race", t as f64, 3);
        }
        let race = recorder.epoch();
        assert_ne!(race, weekend);
        drop(recorder);

        let engineer = reopen(&dir);
        let first = published(&engineer, |_| true).await;
        assert_eq!(first.weekend, Some(weekend));
        assert_eq!(first.epoch, Some(race));
        assert_eq!(first.session_type.as_deref(), Some("race"));
        // Counting starts at the first snapshot, once the tables have caught up: nothing of what
        // was recorded before it
        assert_eq!((first.clock_s, first.laps), (0.0, 0));
        assert!(first.new_epochs.is_empty(), "{first:?}");
        assert!(first.conditions.is_empty());

        // Five seconds and a lap on, as the current-state tables have it
        append(&dir, 25.0, 4, 10.0);
        let next = published(&engineer, |progress| progress.laps > 0).await;
        assert!(next.seq > first.seq);
        assert_eq!(
            number(&engineer, "SELECT session_time_s FROM race_state").await,
            25.0
        );
        assert_eq!(
            number(
                &engineer,
                "SELECT laps_completed FROM cars_now WHERE is_player = 1"
            )
            .await,
            4.0
        );
        assert_eq!((next.clock_s, next.laps), (5.0, 1));
        assert_eq!((next.weekend, next.epoch), (Some(weekend), Some(race)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn weekend_changes_on_clear() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        for t in 0..5 {
            drive(&recorder, "race", t as f64, 0);
        }
        recorder.flush();
        let engineer = reopen(&dir);
        let before = tick_until(&engineer, |progress| {
            progress.session_type.as_deref() == Some("race")
        })
        .await;
        assert_eq!(before.weekend, Some(recorder.epoch()));

        recorder.clear();
        let cleared = recorder.epoch();
        for t in 10..15 {
            drive(&recorder, "race", t as f64, 1);
        }
        recorder.flush();
        // Clearing rotates to a fresh `.live.db` container with the new `cleared` epoch.
        let engineer = reopen(&dir);
        let after = tick_until(&engineer, |progress| {
            progress.weekend.is_some() && progress.weekend != before.weekend
        })
        .await;
        assert_eq!(after.weekend, Some(cleared));
        assert!(after.weekend > before.weekend);
        drop(recorder);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reports_every_new_epoch_reason() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        let (dir, engineer) = race();
        let first = tick(&engineer).await;
        assert!(first.new_epochs.is_empty(), "{first:?}");

        // A session change, then the writer resuming, both before the next snapshot
        let mut conn = super::super::tests::open_recording(dir.path());
        let tx = conn.transaction().unwrap();
        begin_epoch(&tx, i64::MAX - 1, EpochReason::Session).unwrap();
        begin_epoch(&tx, i64::MAX, EpochReason::Resumed).unwrap();
        tx.commit().unwrap();

        let next = tick(&engineer).await;
        assert_eq!(next.seq, first.seq + 1);
        assert_eq!(next.new_epochs, ["session", "resumed"]);
        assert_eq!(next.epoch, Some(i64::MAX));
        assert_eq!(next.weekend, first.weekend);
        let after = tick(&engineer).await;
        assert!(after.new_epochs.is_empty(), "{after:?}");
        assert_eq!(after.epoch, Some(i64::MAX));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unread_snapshots_epochs_carry_over() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        let (dir, engineer) = race();
        let first = tick(&engineer).await;
        let conn = super::super::tests::open_recording(dir.path());
        let epoch = i64::MAX - 10;
        begin_epoch(&conn, epoch, EpochReason::Session).unwrap();

        // Published but never read (a UI hitch, a minimized window), then another epoch
        engineer.ask(Job::Progress).await.unwrap();
        assert_eq!(engineer.progress_seq(), Some(first.seq + 1));
        let unread = engineer.peek_progress().unwrap();
        assert_eq!(unread.new_epochs, ["session"]);
        begin_epoch(&conn, epoch + 1, EpochReason::Resumed).unwrap();

        // The next one read lists every epoch since the last one read
        let next = tick(&engineer).await;
        assert_eq!(next.seq, first.seq + 2);
        assert_eq!(next.new_epochs, ["session", "resumed"]);
        // Read, they aren't carried again
        let after = tick(&engineer).await;
        assert!(after.new_epochs.is_empty(), "{after:?}");

        // One taken unread while the tables catch up is carried too
        begin_epoch(&conn, epoch + 2, EpochReason::Session).unwrap();
        engineer.ask(Job::Progress).await.unwrap();
        assert!(engineer.take_progress().is_some());
        let caught_up = tick(&engineer).await;
        assert_eq!(caught_up.new_epochs, ["session"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_without_epochs_has_no_weekend() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute("DROP TABLE epoch", []).unwrap();
        drop(conn);

        let engineer = reopen(&dir);
        let progress = tick(&engineer).await;
        assert_eq!((progress.weekend, progress.epoch), (None, None));
        assert!(progress.new_epochs.is_empty());
        assert_eq!(progress.session_type.as_deref(), Some("race"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn condition_results_follow_the_data() {
        let (dir, engineer) = race();
        engineer.set_conditions(vec![
            (
                1,
                "SELECT 1 FROM cars_now WHERE is_player = 1 AND speed_kmh > 100".to_owned(),
            ),
            (2, "SELEC 1 FROM cars_now".to_owned()),
        ]);
        // 36 km/h
        append(&dir, 311.0, 3, 10.0);
        let slow = tick(&engineer).await;
        assert_eq!(
            slow.conditions,
            BTreeMap::from([(1, ConditionState::False), (2, ConditionState::Failed)])
        );
        assert_eq!(slow.checked, BTreeSet::from([1, 2]));
        // 180 km/h
        append(&dir, 312.0, 3, 50.0);
        let fast = tick(&engineer).await;
        assert_eq!(
            fast.conditions,
            BTreeMap::from([(1, ConditionState::True), (2, ConditionState::Failed)])
        );

        // One unregistered is gone from the next snapshot, and so is a result of another query
        engineer.set_conditions(vec![(
            1,
            "SELECT 1 FROM cars_now WHERE is_player = 1 AND speed_kmh > 200".to_owned(),
        )]);
        let changed = tick(&engineer).await;
        assert_eq!(
            changed.conditions,
            BTreeMap::from([(1, ConditionState::False)])
        );
        assert_eq!(changed.checked, BTreeSet::from([1]));
        // Run as the model's queries are, and the thread's own writes still work after
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM cars_now").await,
            2.0
        );
    }

    /// A condition stopped at its deadline, every time
    const SLOW: &str = "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n) \
                        SELECT 1 FROM n WHERE x < 0";
    /// The most conditions one snapshot checks, when each takes at least [`CONDITION_TIME`]: it
    /// starts no other once its budget is spent
    const MOST_PER_TICK: usize =
        (CONDITION_BUDGET.as_millis() / CONDITION_TIME.as_millis()) as usize;

    /// The ids of the conditions a snapshot has a result for
    fn results(progress: &Progress) -> BTreeSet<ConditionId> {
        progress.conditions.keys().copied().collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_job_nobody_waits_for_is_not_run() {
        let (_dir, engineer) = race();
        // From here on, the thread publishes only the snapshots asked for
        let seq = tick(&engineer).await.seq;
        // A snapshot asked for by a turn that was dropped before the thread got to it
        let (reply, answer) = tokio::sync::oneshot::channel();
        drop(answer);
        let job = Job::Progress;
        engineer.inner.data.send(Request { job, reply }).unwrap();
        // Answered after it
        query(&engineer, "SELECT 1").await;
        assert_eq!(engineer.progress_seq(), Some(seq));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_stops_once_nobody_waits_for_it() {
        let (_dir, engineer) = race();
        tick(&engineer).await;
        // A dropped turn's lookup, which would run until it's stopped
        let (reply, answer) = tokio::sync::oneshot::channel();
        let job = Job::Sql {
            query: SLOW.into(),
            limit: None,
        };
        engineer.inner.data.send(Request { job, reply }).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let dropped = Instant::now();
        drop(answer);
        // The next query doesn't wait for it
        query(&engineer, "SELECT 1").await;
        let waited = dropped.elapsed();
        assert!(waited < SQL_TIME / 4, "{waited:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn conditions_stay_within_the_tick_budget() {
        const COUNT: u64 = 20;
        let (_dir, engineer) = race();
        tick(&engineer).await;

        engineer.set_conditions((0..COUNT).map(|id| (id, SLOW.to_owned())).collect());
        let mut seen = BTreeSet::new();
        let mut counts = Vec::new();
        for _ in 0..COUNT {
            // The model's query, sent while the snapshot is being worked out
            let (reply, snapshot) = tokio::sync::oneshot::channel();
            engineer
                .inner
                .data
                .send(Request {
                    job: Job::Progress,
                    reply,
                })
                .unwrap();
            let sent = Instant::now();
            let (answered, ticked) = tokio::join!(
                async {
                    query(&engineer, "SELECT 1").await;
                    Instant::now()
                },
                async {
                    snapshot.await.unwrap().unwrap();
                    Instant::now()
                },
            );
            let started = Instant::now();
            query(&engineer, "SELECT 1").await;
            let alone = started.elapsed();
            // It waits for that snapshot and no more: not for conditions run on its account. Each
            // is measured on its own, so the machine's load is what it is for both.
            let (waited, took) = (answered - sent, ticked - sent);
            let bound = took + alone + CONDITION_BUDGET / 2;
            assert!(waited <= bound, "{waited:?} > {bound:?}");

            let progress = engineer.progress().unwrap();
            // Each snapshot checks some, within its budget, and they're the ones it ran
            assert!(!progress.checked.is_empty(), "{progress:?}");
            assert!(progress.checked.len() <= MOST_PER_TICK, "{progress:?}");
            assert!(
                progress
                    .conditions
                    .values()
                    .all(|state| *state == ConditionState::Failed)
            );
            seen.extend(progress.checked.iter().copied());
            assert_eq!(results(&progress), seen);
            counts.push(progress.conditions.len());
            if progress.conditions.len() == COUNT as usize {
                break;
            }
        }
        // The ones a snapshot didn't reach go first in the next, until every one has a result
        assert!(counts.windows(2).all(|w| w[0] < w[1]), "{counts:?}");
        assert_eq!(counts.last(), Some(&(COUNT as usize)), "{counts:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_query_loses_its_old_result() {
        // One more than a snapshot can check
        let count = MOST_PER_TICK as u64 + 1;
        let (_dir, engineer) = race();
        engineer.set_conditions((0..count).map(|id| (id, SLOW.to_owned())).collect());
        let first = tick(&engineer).await;
        assert!(!first.checked.is_empty());

        // The same ids, other statements: the next snapshot can't check them all, and the ones it
        // doesn't have no result rather than the old statements'
        let changed = SLOW.replace("x < 0", "x < -1");
        engineer.set_conditions((0..count).map(|id| (id, changed.clone())).collect());
        let next = tick(&engineer).await;
        assert!(next.checked.len() < count as usize, "{next:?}");
        assert_eq!(results(&next), next.checked);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_epoch_change_clears_condition_results() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        let count = MOST_PER_TICK as u64 + 1;
        let (dir, engineer) = race();
        engineer.set_conditions((0..count).map(|id| (id, SLOW.to_owned())).collect());
        let first = tick(&engineer).await;
        assert!(!first.checked.is_empty());

        let conn = super::super::tests::open_recording(dir.path());
        begin_epoch(&conn, i64::MAX, EpochReason::Resumed).unwrap();
        drop(conn);
        // Only the ones checked since have a result
        let next = tick(&engineer).await;
        assert_eq!(next.epoch, Some(i64::MAX));
        assert!(next.checked.len() < count as usize, "{next:?}");
        assert_eq!(results(&next), next.checked);
    }

    #[test]
    fn a_condition_that_finishes_too_late_fails() {
        use std::cell::RefCell;

        thread_local! {
            /// Holds the test database locked until the reader has waited for it
            static WRITER: RefCell<Option<Connection>> = const { RefCell::new(None) };
        }
        /// Waits past a condition's time limit, then lets the reader in. SQLite is waiting for a
        /// lock meanwhile, not running the statement's instructions.
        fn wait_then_release(_: i32) -> bool {
            std::thread::sleep(CONDITION_TIME * 2);
            WRITER.with(|writer| {
                if let Some(writer) = writer.borrow_mut().take() {
                    writer.execute_batch("COMMIT").unwrap();
                }
            });
            true
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slow.db");
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
        assert!(condition_holds(&reader, "SELECT 1 FROM t").unwrap());

        // Readers wait while another connection holds an exclusive lock (in the default rollback
        // journal mode)
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        WRITER.with(|slot| *slot.borrow_mut() = Some(writer));
        reader.busy_handler(Some(wait_then_release)).unwrap();
        let started = Instant::now();
        let error = condition_holds(&reader, "SELECT 1 FROM t").unwrap_err();
        assert!(started.elapsed() > CONDITION_TIME);
        assert!(format!("{error:#}").contains("too slow"), "{error:#}");
        assert!(WRITER.with(|slot| slot.borrow().is_none()));
    }

    /// What the data thread shares, for `path`, without learning
    fn shared_for(path: PathBuf) -> Shared {
        Shared {
            path,
            calibration: Mutex::new(None),
            progress: Mutex::new(None),
            read: Default::default(),
            conditions: Mutex::new(Vec::new()),
            weather: Mutex::new(None),
            track_now: Mutex::new(None),
            brief: Mutex::new(None),
            mood: Mutex::new(None),
            follows_weather: false,
            learning: None,
            strategy: None,
        }
    }

    /// The data thread's state, on the recording in `dir`, with nothing read yet
    fn data_for(dir: &tempfile::TempDir) -> (Shared, Data) {
        let shared = shared_for(
            bono_sim::recorder::latest_recording(dir.path())
                .unwrap_or_else(|| dir.path().join(DATABASE)),
        );
        let data = Data {
            conn: open(&shared.path).unwrap(),
            stream: Stream::default(),
            watch: Watch::default(),
            detached: false,
            feed: None,
        };
        (shared, data)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn progress_stays_only_while_the_session_is_read_again() {
        let (dir, engineer) = race();
        drop(engineer);
        let (shared, mut data) = data_for(&dir);
        data.sync(&shared).unwrap();
        data.follow_progress(&shared);
        let seq = lock(&shared.progress).as_ref().map(|progress| progress.seq);
        assert!(seq.is_some());

        // Behind the recording's newest rows: none until caught up
        data.stream.behind = true;
        data.follow_progress(&shared);
        assert!(lock(&shared.progress).is_none());
        data.stream.behind = false;
        data.watch.published = None;
        data.follow_progress(&shared);
        let seq = lock(&shared.progress).as_ref().map(|progress| progress.seq);
        assert!(seq.is_some());

        // Reading the session again from its start: the snapshot stays
        data.stream.rewind(&data.conn).unwrap();
        assert!(data.stream.rereading);
        data.follow_progress(&shared);
        assert_eq!(lock(&shared.progress).as_ref().map(|p| p.seq), seq);
        // But not through a failed tick
        data.stream.failed = true;
        data.follow_progress(&shared);
        assert!(lock(&shared.progress).is_none());
        // Nor into another session: its rows haven't caught up yet, even if some are read and
        // rewound before it does
        data.stream
            .start_session(&data.conn, data.stream.session_start)
            .unwrap();
        assert!(!data.stream.rereading);
        data.stream.cursor = data.stream.session_start;
        data.stream.rewind(&data.conn).unwrap();
        assert!(!data.stream.rereading);

        // Back once the tables are
        data.stream.failed = false;
        data.sync(&shared).unwrap();
        assert!(!data.stream.rereading);
        data.watch.published = None;
        data.follow_progress(&shared);
        assert!(lock(&shared.progress).is_some());
    }

    /// Moving to a new session clears the previous session's published state right on `tick` (even
    /// before `follow_progress` runs, as in `catch_up` and `Job::Track`), and a rewind during the
    /// new session's initial catch-up (e.g. `find_braking_zones` on its first chunk) does not
    /// engage `rereading` or keep the previous session's `progress` or `track_now`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_session_drops_the_previous_sessions_live_state_even_if_it_rewinds() {
        use bono_sim::sql::{EpochReason, begin_epoch};

        let (dir, engineer) = race();
        drop(engineer);
        let (shared, mut data) = data_for(&dir);
        data.sync(&shared).unwrap();
        data.follow_progress(&shared);
        let epoch1_progress = lock(&shared.progress).clone().unwrap();
        let epoch1_now = lock(&shared.track_now).clone().unwrap();

        // A second session whose first chunk already contains complete player laps with braking
        // zones, shifted in session time so its rows are distinct from session 1's.
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch("BEGIN").unwrap();
        begin_epoch(&conn, i64::MAX, EpochReason::Session).unwrap();
        conn.execute_batch(
            "CREATE TEMP TABLE s2 AS SELECT * FROM session;
             UPDATE s2 SET id = NULL, session_time = session_time + 1000.0;
             INSERT INTO session SELECT * FROM s2;
             DROP TABLE s2;
             CREATE TEMP TABLE st2 AS SELECT * FROM standings;
             UPDATE st2 SET id = NULL, session_time = session_time + 1000.0;
             INSERT INTO standings SELECT * FROM st2;
             DROP TABLE st2;
             CREATE TEMP TABLE t2 AS SELECT * FROM telemetry;
             UPDATE t2 SET id = NULL, session_time = session_time + 1000.0,
                           lap_start_time = lap_start_time + 1000.0;
             INSERT INTO telemetry SELECT * FROM t2;
             DROP TABLE t2;",
        )
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);

        // First tick of the new epoch: `enter_epoch` resets the session and `find_braking_zones`
        // immediately rewinds on its first chunk. Even before `follow_progress` runs, epoch 1's
        // `progress` and `track_now` must not survive.
        data.stream.tick(&data.conn, &shared).unwrap();
        assert_eq!(data.stream.epoch.id, Some(i64::MAX));
        assert_eq!(
            data.stream.layout.as_ref().map(|layout| layout.source),
            Some("braking zones")
        );
        assert!(data.stream.behind);
        assert!(!data.stream.rereading);
        assert!(lock(&shared.progress).is_none());
        let epoch2_now = lock(&shared.track_now).clone().unwrap();
        assert_ne!(epoch2_now.session_time_s, epoch1_now.session_time_s);
        assert!(epoch2_now.session_time_s >= 1000.0, "{epoch2_now:?}");

        // `follow_progress` keeps `progress` empty until epoch 2 catches up
        data.watch.published = None;
        data.follow_progress(&shared);
        assert!(lock(&shared.progress).is_none());

        // Once caught up, epoch 2 publishes its own progress, and a subsequent same-session rewind
        // keeps it
        data.sync(&shared).unwrap();
        data.watch.published = None;
        data.follow_progress(&shared);
        let epoch2_progress = lock(&shared.progress).clone().unwrap();
        assert_eq!(epoch2_progress.epoch, Some(i64::MAX));
        assert!(epoch2_progress.seq > epoch1_progress.seq);
        data.stream.rewind(&data.conn).unwrap();
        assert!(data.stream.rereading);
        data.follow_progress(&shared);
        assert_eq!(
            lock(&shared.progress).as_ref().map(|p| p.seq),
            Some(epoch2_progress.seq)
        );

        // A fresh stream (startup or reconnect after `detached`) whose first `< CHUNK` tick
        // catches up and immediately rewinds via `find_braking_zones` must still clear stale
        // `progress` and replace stale `track_now` on that reset tick.
        *lock(&shared.track_now) = Some(epoch1_now.clone());
        let mut fresh = Stream::default();
        fresh.tick(&data.conn, &shared).unwrap();
        assert!(fresh.behind && fresh.rereading);
        assert!(lock(&shared.progress).is_none());
        let fresh_now = lock(&shared.track_now).clone().unwrap();
        assert_ne!(fresh_now.session_time_s, epoch1_now.session_time_s);
        assert!(fresh_now.session_time_s >= 1000.0, "{fresh_now:?}");
    }

    /// A new layout has the tables read the session again, more of it than a tick reads: what
    /// the pilot's questions are answered from stays as it was until they've caught up, not
    /// taken away (no tyre wear, no strategy) or wound back to the session's start.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_layout_keeps_the_live_state_while_the_tables_catch_up() {
        let (dir, engineer) = race();
        drop(engineer);
        // Another car's rows, then the player's newest, with the tyres the player's last had
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch("BEGIN").unwrap();
        for _ in 0..CHUNK {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time) VALUES (3, 0, 310.0)",
                [],
            )
            .unwrap();
        }
        let tyres: i64 = conn
            .query_row(
                "SELECT MAX(telemetry_id) FROM telemetry_wheel \
                 WHERE telemetry_id IN (SELECT id FROM telemetry WHERE vehicle_id = 1)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for k in 1..=5 {
            let t = 310.0 + f64::from(k) * 0.5;
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, \
                 lap_start_time, lap_distance, speed) VALUES (1, 1, ?1, 4, 300.0, ?2, 10.0)",
                params![t, t * 10.0 - 3000.0],
            )
            .unwrap();
            conn.execute_batch(&format!(
                "CREATE TEMP TABLE tyres AS SELECT * FROM telemetry_wheel WHERE telemetry_id = {tyres};
                 UPDATE tyres SET telemetry_id = {};
                 INSERT INTO telemetry_wheel SELECT * FROM tyres;
                 DROP TABLE tyres;",
                conn.last_insert_rowid()
            ))
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);

        let (shared, mut data) = data_for(&dir);
        data.sync(&shared).unwrap();
        data.follow_progress(&shared);
        let before = lock(&shared.progress).clone().unwrap();
        assert!(before.tyre_wear.is_some());
        let now = lock(&shared.track_now).clone().unwrap();
        assert_eq!(now.session_time_s, 312.5);

        // A description of the track: a new layout, looked for at the next tick
        std::fs::write(
            dir.path().join(crate::track::TRACK_FILE),
            serde_json::json!({
                "name": "Test Ring",
                "length": 1000.0,
                "source_track": "Test Ring",
                "turn": [{"number": 1, "start": 0.38, "marker": 0.45, "end": 0.5}],
            })
            .to_string(),
        )
        .unwrap();
        data.stream.checked_layout = None;
        data.stream.tick(&data.conn, &shared).unwrap();
        assert!(data.stream.behind);
        data.watch.published = None;
        data.follow_progress(&shared);
        let kept = lock(&shared.progress).clone().unwrap();
        assert_eq!(kept.seq, before.seq);
        // As `quick` answers from them
        assert_eq!(
            format!("{:?}", kept.tyre_wear),
            format!("{:?}", before.tyre_wear)
        );
        assert_eq!(lock(&shared.track_now).as_ref(), Some(&now));

        // Rows recorded meanwhile, the player's newest last: read past where the tables had got
        // to, they're still behind
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch("BEGIN").unwrap();
        for _ in 0..CHUNK {
            conn.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time) VALUES (3, 0, 312.5)",
                [],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, lap_start_time, \
             lap_distance, speed) VALUES (1, 1, 313.0, 4, 300.0, 130.0, 10.0)",
            [],
        )
        .unwrap();
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE tyres AS SELECT * FROM telemetry_wheel WHERE telemetry_id = {tyres};
             UPDATE tyres SET telemetry_id = {};
             INSERT INTO telemetry_wheel SELECT * FROM tyres;
             DROP TABLE tyres;",
            conn.last_insert_rowid()
        ))
        .unwrap();
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);
        data.stream.tick(&data.conn, &shared).unwrap();
        assert!(data.stream.behind && data.stream.rereading);
        data.follow_progress(&shared);
        assert_eq!(
            lock(&shared.progress).as_ref().map(|p| p.seq),
            Some(before.seq)
        );
        assert_eq!(lock(&shared.track_now).as_ref(), Some(&now));

        // A tick failing on the way (the recording gone for a moment): not wound back either
        data.conn.flush_prepared_statement_cache();
        data.conn.execute("DETACH DATABASE recording", []).unwrap();
        assert!(data.stream.tick(&data.conn, &shared).is_err());
        assert!(data.stream.failed && data.stream.rereading);
        assert_eq!(lock(&shared.track_now).as_ref(), Some(&now));
        attach(&data.conn, &shared.path).unwrap();
        data.stream.refreshed = None;
        data.stream.standings_ver = None;

        // Caught up: measured afresh, with the layout
        data.sync(&shared).unwrap();
        data.follow_progress(&shared);
        let after = lock(&shared.progress).clone().unwrap();
        assert!(after.seq > before.seq);
        assert!(after.tyre_wear.is_some());
        // And the track now is the player's newest row again
        let caught_up = lock(&shared.track_now).clone().unwrap();
        assert_eq!(caught_up.session_time_s, 313.0);
    }

    /// A lap lining up no more of the description's turns than the shift in use leaves it, and
    /// the tables as they are; one lining up more moves it, unless it's about where it is, when it
    /// only holds later laps to its turns. A description lined up already is held to them too.
    /// Here every lap lines up all five turns 150 m on.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_lap_lining_up_more_turns_moves_the_description() {
        // The shift in use and the turns it lined up (none: no calibration, the description put
        // where the laps are), then the shift and turns after the laps, and the first turn's apex
        for (applied, (shift, matched, apex)) in [
            // As many: stays 100 m on
            (Some((-100.0, 5, true)), (-100.0, 5, 350.0)),
            // More: moved 150 m on
            (Some((-100.0, 4, true)), (-150.0, 5, 300.0)),
            // More, but less than a move from where it is: stays 140 m on
            (Some((-140.0, 4, true)), (-140.0, 5, 310.0)),
            // Another description of the track's: this one's lined up afresh
            (Some((-100.0, 5, false)), (-150.0, 5, 300.0)),
            (None, (0.0, 5, 300.0)),
        ] {
            let (dir, engineer) = super::super::tests::shifted_ring();
            drop(engineer);
            let (shared, mut data) = data_for(&dir);
            let file = dir.path().join(crate::track::TRACK_FILE);
            let mut track: Json = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            match applied {
                Some((shift, matched, same)) => {
                    let mut described = track.clone();
                    if !same {
                        described["turn"].as_array_mut().unwrap().pop();
                    }
                    *lock(&shared.calibration) = Some(AppliedCalibration {
                        track: track_key(&described),
                        calibration: Calibration {
                            shift,
                            matched,
                            turns: 5,
                            vehicle: 1,
                            lap: 1,
                            player: true,
                        },
                    });
                }
                None => {
                    shift_track(&mut track, -150.0 / 2000.0);
                    std::fs::write(&file, track.to_string()).unwrap();
                }
            }
            data.sync(&shared).unwrap();
            let applied = lock(&shared.calibration).as_ref().unwrap().calibration;
            assert!((applied.shift - shift).abs() <= 5.0, "{applied:?}");
            assert_eq!(applied.matched, matched, "{applied:?}");
            // The corners in use are where that puts them: the first turn's apex is 150 m on in
            // the description, at 300 m on the laps
            let first = data.stream.layout.as_ref().unwrap().corners[0].apex;
            assert!((first - apex).abs() <= 5.0, "{applied:?}: {first}");
        }
    }

    /// `TrackNow.pit_entry_m` moves with the description when `calibrate` shifts it mid-epoch
    /// (after `epoch_track` was already initialized on an earlier tick), and resets if the
    /// description is removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn pit_entry_moves_when_the_description_is_calibrated_mid_epoch() {
        let (dir, engineer) = super::super::tests::shifted_ring();
        drop(engineer);
        let file = dir.path().join(crate::track::TRACK_FILE);
        let mut track: Json = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        track["pitentry"] = serde_json::json!(0.95);
        std::fs::write(&file, track.to_string()).unwrap();

        let (shared, mut data) = data_for(&dir);
        // Hide lap 2+ on the first sync so lap 1 hasn't finished yet, populating `epoch_track`
        // with the unshifted pit entry (0.95 * 2000 = 1900 m) before calibration can run.
        let conn = super::super::tests::open_recording(dir.path());
        let split_id: i64 = conn
            .query_row("SELECT MIN(id) FROM telemetry WHERE lap = 2", [], |r| r.get(0))
            .unwrap();
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE saved_tel AS SELECT * FROM telemetry WHERE id >= {split_id};
             CREATE TEMP TABLE saved_wheel AS SELECT * FROM telemetry_wheel WHERE telemetry_id >= {split_id};
             DELETE FROM telemetry_wheel WHERE telemetry_id >= {split_id};
             DELETE FROM telemetry WHERE id >= {split_id};"
        ))
        .unwrap();
        data.sync(&shared).unwrap();
        let before = lock(&shared.track_now).clone().expect("track_now before calibration");
        assert_eq!(before.pit_entry_m, Some(1900.0));
        assert!(lock(&shared.calibration).is_none());

        // Restore lap 2+ so lap 1 completes and `calibrate` moves the description by -150 m
        conn.execute_batch(
            "INSERT INTO telemetry SELECT * FROM saved_tel;
             INSERT INTO telemetry_wheel SELECT * FROM saved_wheel;
             DROP TABLE saved_wheel;
             DROP TABLE saved_tel;",
        )
        .unwrap();
        drop(conn);
        data.sync(&shared).unwrap();
        let applied = lock(&shared.calibration).as_ref().expect("calibrated").calibration;
        assert!((applied.shift - (-150.0)).abs() <= 5.0, "{applied:?}");
        let expected = ((0.95 + applied.shift / 2000.0).rem_euclid(1.0)) * 2000.0;
        let after = lock(&shared.track_now).clone().expect("track_now after calibration");
        assert!(
            after.pit_entry_m.is_some_and(|p| (p - expected).abs() < 1e-6),
            "expected {expected}, got {:?}",
            after.pit_entry_m
        );

        // Removing the description mid-epoch clears the description's pit entry back to default
        std::fs::remove_file(&file).unwrap();
        data.stream.checked_layout = None;
        data.sync(&shared).unwrap();
        let removed = lock(&shared.track_now).clone().expect("track_now after removal");
        assert_eq!(removed.pit_entry_m, Some(1800.0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_type_comes_from_the_sessions_scoring() {
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(dir.path()).unwrap();
        for t in 0..5 {
            drive(&recorder, "practice", t as f64, 0);
        }
        let practice = recorder.epoch();
        // The race's first scoring row, before any of the player's telemetry in it
        let (session, standings) = scoring("race", 0.0, 0);
        recorder.push_scoring(session, standings);
        let race = recorder.epoch();
        assert_ne!(race, practice);
        drop(recorder);

        let engineer = reopen(&dir);
        let progress = tick(&engineer).await;
        assert_eq!(progress.epoch, Some(race));
        assert_eq!(progress.session_type.as_deref(), Some("race"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn check_condition_runs_once() {
        let (_dir, engineer) = race();
        let check = |query: &str| engineer.check_condition(query.to_owned());
        assert!(
            check("SELECT 1 FROM cars_now WHERE is_player = 1")
                .await
                .unwrap()
        );
        assert!(
            !check("SELECT 1 FROM cars_now WHERE is_player = 1 AND speed_kmh > 100")
                .await
                .unwrap()
        );
        // As the model's own query would be told
        for (sql, expected) in [
            ("DELETE FROM session", "only SELECT"),
            (
                "INSERT INTO cars_now (vehicle_id) VALUES (9)",
                "only SELECT",
            ),
            (
                "WITH x AS (SELECT 1) DELETE FROM lap_stats",
                "not authorized",
            ),
            ("PRAGMA query_only = 1", "not authorized"),
            ("SELEC 1", "only SELECT"),
            ("SELECT 1 FROM nowhere", "no such table"),
            (
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n) \
                 SELECT 1 FROM n WHERE x < 0",
                "took longer",
            ),
        ] {
            let error = check(sql).await.unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{sql}: {error:#}");
        }
        // Nothing was changed, and the thread's own writes still work
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM cars_now").await,
            2.0
        );
    }

    #[test]
    fn format_lap_time_annotates_minutes_with_clean_rollover() {
        assert_eq!(format_lap_time(59.94), "59.94");
        assert_eq!(format_lap_time(59.96), "59.96 (1:00.0)");
        assert_eq!(format_lap_time(60.0), "60 (1:00.0)");
        assert_eq!(format_lap_time(99.284), "99.284 (1:39.3)");
        assert_eq!(format_lap_time(119.96), "119.96 (2:00.0)");
        assert_eq!(format_lap_time(-5.0), "-5");
        assert_eq!(format_lap_time(f64::NAN), "NaN");
        assert_eq!(format_lap_time(f64::INFINITY), "inf");
        assert_eq!(format_lap_time(f64::MAX), real_text(f64::MAX));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_query_annotates_lap_times_by_their_origin() {
        let (_dir, engineer) = race();
        // Whatever the query calls it, also through a join, a subquery or a CTE; not a computed
        // value, nor another column by the same name
        let rows = query(
            &engineer,
            "SELECT l.time_s, l.official_time_s AS t, s.avg_lap_s, r.session_time_s, \
                    time_s + 0.0 AS time_s, MIN(l.time_s) AS best_lap_s, 99.5 AS last_lap_s \
             FROM lap_stats l \
             JOIN stints s ON s.stint_id = l.stint_id \
             CROSS JOIN race_state r \
             WHERE l.vehicle_id = 2 AND l.lap = 1",
        )
        .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0][..3],
            ["100 (1:40.0)", "99.8 (1:39.8)", "100 (1:40.0)"]
        );
        assert!(rows[0][3].parse::<f64>().unwrap() >= 60.0, "{rows:?}");
        assert_eq!(rows[0][4..], ["100", "100", "99.5"]);
        assert_eq!(
            query(
                &engineer,
                "WITH laps AS (SELECT lap, time_s AS t FROM lap_stats WHERE vehicle_id = 2) \
                 SELECT t FROM (SELECT * FROM laps) WHERE lap = 1",
            )
            .await,
            [["100 (1:40.0)"]]
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT 'lap' AS k, time_s AS v FROM lap_stats WHERE vehicle_id = 2 AND lap = 1 \
                 UNION ALL SELECT 'speed', 182.5",
            )
            .await,
            [["\"lap\"", "100"], ["\"speed\"", "182.5"]]
        );

        // Underlying SQL column remains numeric for arithmetic and sorting
        assert_eq!(
            number(
                &engineer,
                "SELECT time_s - 10.0 FROM lap_stats WHERE vehicle_id = 1 AND lap = 1"
            )
            .await,
            90.0
        );
    }

    /// Runs `sql` on the recording in `dir`.
    fn edit_recording(dir: &tempfile::TempDir, sql: &str) {
        let conn = super::super::tests::open_recording(dir.path());
        conn.execute_batch(sql).unwrap();
    }

    #[test]
    fn expected_laps_follows_the_finish() {
        let laps = |finish, laps, extra_lap| {
            expected_laps(finish, Some(4320.0), laps, Some(112.0), extra_lap)
        };
        assert_eq!(laps("time", None, false), Some(39.0));
        assert_eq!(laps("time_then_laps", Some(2), false), Some(41.0));
        assert_eq!(laps("first_of_time_and_laps", Some(30), false), Some(30.0));
        assert_eq!(laps("time", None, true), Some(40.0));
        assert_eq!(laps("laps", Some(30), false), Some(30.0));
        assert_eq!(laps("unknown", Some(30), false), None);
        // A missing input
        assert_eq!(expected_laps("time", Some(4320.0), None, None, false), None);
        assert_eq!(laps("time_then_laps", None, false), None);
    }

    /// The race in `race()` as race 1 of an event of practice 1, qualifying 1 and race 1.
    const EVENT: &str = "
        UPDATE session SET session_number = 1;
        INSERT INTO event_session (generation, event_order, session_type, session_number, name,
            length_time, finish, start_time_of_day, track_rubber)
        VALUES (1, 0, 'practice', 1, 'Practice 1', 3600.0, 'time', 52200.0, 'Green'),
            (1, 1, 'qualifying', 1, 'Qualifying', 900.0, 'time', NULL, NULL),
            (1, 2, 'race', 1, 'Race', 6000.0, 'time', 54000.0, NULL);
        INSERT INTO event_rule (generation, name, value) VALUES (1, 'fuel_use_multiplier', 'x2');
    ";

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_now_lists_the_event() {
        let (dir, engineer) = race();
        edit_recording(&dir, EVENT);
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, session_number, status, length_min, finish, \
                 start_time_of_day, track_rubber, time_left_min IS NOT NULL, expected_laps \
                 FROM sessions_now ORDER BY rowid",
            )
            .await,
            [
                [
                    "\"practice\"",
                    "1",
                    "\"done\"",
                    "60",
                    "\"time\"",
                    "\"14:30\"",
                    "\"Green\"",
                    "0",
                    "NULL"
                ],
                [
                    "\"qualifying\"",
                    "1",
                    "\"done\"",
                    "15",
                    "\"time\"",
                    "NULL",
                    "NULL",
                    "0",
                    "NULL"
                ],
                [
                    "\"race\"",
                    "1",
                    "\"current\"",
                    "100",
                    "\"time\"",
                    "\"15:00\"",
                    "NULL",
                    "1",
                    "NULL"
                ],
            ]
        );
        assert_eq!(
            query(&engineer, "SELECT name, session_type, value FROM rules_now").await,
            [["\"fuel_use_multiplier\"", "NULL", "\"x2\""]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_now_uses_the_newest_set() {
        let (dir, engineer) = race();
        edit_recording(
            &dir,
            &format!(
                "{EVENT}
                INSERT INTO event_session (generation, event_order, session_type, session_number)
                VALUES (2, 0, 'race', 1);"
            ),
        );
        assert_eq!(
            query(&engineer, "SELECT session_type, status FROM sessions_now").await,
            [["\"race\"", "\"current\""]]
        );
        // The newest set has no rules
        assert!(query(&engineer, "SELECT * FROM rules_now").await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_warmup_without_a_number_is_current() {
        let (dir, engineer) = race();
        edit_recording(
            &dir,
            "UPDATE session SET session_type = 'warmup', session_number = NULL;
            INSERT INTO event_session (generation, event_order, session_type, session_number)
            VALUES (1, 0, 'qualifying', 1), (1, 1, 'warmup', NULL), (1, 2, 'race', 1);",
        );
        assert_eq!(
            query(&engineer, "SELECT status FROM sessions_now ORDER BY rowid").await,
            [["\"done\""], ["\"current\""], ["\"upcoming\""]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn practice_without_its_row_sees_every_race_upcoming() {
        let (dir, engineer) = race();
        edit_recording(
            &dir,
            "UPDATE session SET session_type = 'practice', session_number = 1;
            INSERT INTO event_session (generation, event_order, session_type, session_number)
            VALUES (1, 0, 'race', 1);",
        );
        assert_eq!(
            query(&engineer, "SELECT status, time_left_min FROM sessions_now").await,
            [["\"upcoming\"", "NULL"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_recording_without_event_tables_still_answers() {
        let (dir, engineer) = race();
        edit_recording(&dir, "DROP TABLE event_session; DROP TABLE event_rule;");
        let out = run(
            &engineer,
            serde_json::json!({"command": "sql", "query":
                "SELECT (SELECT COUNT(*) FROM stints), (SELECT COUNT(*) FROM cars_now), \
                 (SELECT COUNT(*) FROM sessions_now), (SELECT COUNT(*) FROM rules_now)"}),
        )
        .await;
        assert!(!out.contains("incomplete"), "{out}");
        let counts = out.lines().nth(2).unwrap_or_else(|| panic!("{out}"));
        let counts = counts.split(" | ").collect::<Vec<_>>();
        assert!(counts[0] != "0" && counts[1] != "0", "{out}");
        assert_eq!(counts[2..], ["0", "0"], "{out}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_phase_after_the_players_laps_takes_no_length_from_the_schedule() {
        let (dir, engineer) = race();
        drop(engineer);
        // Three laps done, and a formation lap given again (after a red flag, say), without the
        // clock or the laps: the race isn't still to start (`a_race_on_a_real_grid_...` is)
        edit_recording(
            &dir,
            &format!(
                "{EVENT}
                UPDATE session SET phase = 'formation_lap', session_end_time = NULL, max_laps = 0,
                    time_remaining = NULL;"
            ),
        );
        let engineer = reopen(&dir);
        let row = query(
            &engineer,
            "SELECT s.laps_needed, s.laps_needed_source \
             FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id WHERE c.is_player = 1",
        )
        .await;
        assert_eq!(row, [["NULL", "\"unknown\""]], "{row:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_phase_goes_by_each_cars_own_laps() {
        let (dir, engineer) = race();
        drop(engineer);
        // A formation lap given again without the clock or the laps, the standings giving the
        // player no laps and the other car its three: only the player's race is still to start
        edit_recording(
            &dir,
            &format!(
                "{EVENT}
                UPDATE session SET phase = 'formation_lap', session_end_time = NULL, max_laps = 0,
                    time_remaining = NULL;
                UPDATE standings SET laps_completed = 0 WHERE vehicle_id = 1;"
            ),
        );
        let engineer = reopen(&dir);
        let rows = query(
            &engineer,
            "SELECT c.vehicle_id, s.laps_needed_source FROM stints s JOIN cars_now c \
             ON c.current_stint_id = s.stint_id AND c.vehicle_id = s.vehicle_id ORDER BY 1",
        )
        .await;
        assert_eq!(
            rows,
            [
                ["1", "\"race length from the event schedule\""],
                ["2", "\"unknown\""]
            ],
            "{rows:?}"
        );
    }

    /// The race in `race()` as practice 1, on a damp track at 30 C, the player in an Oreca on
    /// mediums.
    const PRACTICE: &str = "
        UPDATE session SET session_type = 'practice', session_number = 1, track_temperature = 30.0,
            track_wetness_average = 0.25;
        UPDATE standings SET front_tire_compound_name = 'Medium', vehicle = 'Oreca 07'
            WHERE vehicle_id = 1;
    ";

    /// A `kind` session numbered 1, the player's car on its first lap 10 s in.
    fn session_rows(conn: &Connection, kind: &str) {
        conn.execute(
            "INSERT INTO session (session_time, session_type, session_number, track, \
             track_length, phase) VALUES (10.0, ?1, 1, 'Test Ring', 1000.0, 'green')",
            [kind],
        )
        .unwrap();
        append_rows(conn, 10.0, 0, 10.0);
    }

    /// Starts epoch `id` in the recording in `dir` with a `kind` session's first rows, in one
    /// transaction as the recorder writes them.
    fn next_epoch(
        dir: &tempfile::TempDir,
        id: i64,
        reason: bono_sim::sql::EpochReason,
        kind: &str,
    ) {
        let mut conn = super::super::tests::open_recording(dir.path());
        let tx = conn.transaction().unwrap();
        bono_sim::sql::begin_epoch(&tx, id, reason).unwrap();
        session_rows(&tx, kind);
        tx.commit().unwrap();
    }

    /// The player's complete laps the stream has read in the current session.
    async fn complete_laps(engineer: &Engineer) -> f64 {
        number(
            engineer,
            "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1 AND complete = 1",
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_laps_keep_the_practice_laps() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);

        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        let practice = |lap: &'static str| {
            [
                "\"practice\"",
                "1",
                "0",
                "\"Oreca 07\"",
                lap,
                "100",
                "1",
                "25",
                "30",
                "\"Medium\"",
            ]
        };
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, session_number, this_session, car, lap, time_s, complete, \
                 wetness_avg_pct, track_c, compound FROM earlier_laps ORDER BY rowid",
            )
            .await,
            [practice("1"), practice("2"), practice("3")]
        );
        // `lap_stats` is qualifying's alone
        assert_eq!(complete_laps(&engineer).await, 0.0);
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 2"
            )
            .await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_laps_are_read_again_after_a_restart_mid_weekend() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        drop(engineer);
        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        // Bono started again in qualifying: practice was never followed
        let engineer = reopen(&dir);
        let practice = |lap: &'static str| {
            [
                "\"practice\"",
                "1",
                "0",
                "\"Oreca 07\"",
                lap,
                "100",
                "1",
                "25",
                "30",
                "\"Medium\"",
            ]
        };
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, session_number, this_session, car, lap, time_s, complete, \
                 wetness_avg_pct, track_c, compound FROM earlier_laps ORDER BY rowid",
            )
            .await,
            [practice("1"), practice("2"), practice("3")]
        );
        // What building them wrote is undone: `lap_stats` is qualifying's alone
        assert_eq!(complete_laps(&engineer).await, 0.0);
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 2").await,
            0.0
        );
    }

    /// The player's race laps `laps` at `speed` m/s, braking at 300-350 m and back on the power
    /// at 400 m, then the next lap's first row: in one transaction, carrying on from the row at 0 m
    /// of the first lap.
    fn race_laps(dir: &tempfile::TempDir, laps: std::ops::RangeInclusive<i64>, speed: f64) {
        let mut conn = super::super::tests::open_recording(dir.path());
        let tx = conn.transaction().unwrap();
        let lap_time = 1000.0 / speed;
        let start = |lap: i64| 10.0 + (lap - 1) as f64 * lap_time;
        let row = |lap: i64, d: f64| {
            let brake = if (300.0..350.0).contains(&d) { 1.0 } else { 0.0 };
            let throttle = if (300.0..400.0).contains(&d) { 0.0 } else { 1.0 };
            tx.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, \
                 lap_start_time, lap_distance, speed, brake, throttle) \
                 VALUES (1, 1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![start(lap) + d / speed, lap, start(lap), d, speed, brake, throttle],
            )
            .unwrap();
        };
        for lap in laps.clone() {
            let mut d = match lap == *laps.start() {
                true => speed / 2.0,
                false => 0.0,
            };
            while d < 1000.0 {
                row(lap, d);
                d += speed / 2.0;
            }
        }
        let next = laps.end() + 1;
        row(next, 0.0);
        tx.execute(
            "INSERT INTO standings (vehicle_id, is_player, session_time, laps_completed, driver, \
             vehicle) VALUES (1, 1, ?1, ?2, 'Ana Lopes', 'Oreca 07')",
            params![start(next), laps.end()],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn derived_publishes_track_now_and_carries_windows_across_weekend_sessions() {
        // Practice on the Test Ring in the Oreca: braking at 400-450 m, back on the power at 500 m,
        // 10 m/s; the player's newest row on lap 4 at 100 m
        let (dir, engineer) = race();
        drop(engineer);
        edit_recording(&dir, PRACTICE);
        let engineer = reopen(&dir);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        let practice = engineer.track_now().unwrap();
        assert!(practice.has_windows, "{practice:?}");
        assert_eq!((practice.lap, practice.lap_distance_m), (4, 100.0));
        // 300 m to the braking point at 10 m/s, less the buffer
        let left = practice.time_to_next_brake_s.unwrap();
        assert!((left - 28.5).abs() < 0.2, "{practice:?}");
        // No description of the track: pit entry at the end of the lap
        assert_eq!(practice.pit_entry_m, Some(900.0));

        // The race, in the same car on the same track: its first row, 10 s in on the line
        {
            let mut conn = super::super::tests::open_recording(dir.path());
            let tx = conn.transaction().unwrap();
            bono_sim::sql::begin_epoch(&tx, i64::MAX, bono_sim::sql::EpochReason::Session)
                .unwrap();
            tx.execute(
                "INSERT INTO session (session_time, session_type, session_number, track, \
                 track_length, phase) VALUES (10.0, 'race', 1, 'Test Ring', 1000.0, 'green')",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, \
                 lap_start_time, lap_distance, speed) VALUES (1, 1, 10.0, 1, 10.0, 0.0, 8.0)",
                [],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO standings (vehicle_id, is_player, session_time, laps_completed, \
                 driver, vehicle) VALUES (1, 1, 10.0, 0, 'Ana Lopes', 'Oreca 07')",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(complete_laps(&engineer).await, 0.0);
        let first = engineer.track_now().unwrap();
        assert_eq!((first.epoch, first.lap), (i64::MAX, 1));
        // Practice's windows, before a race lap is done: 400 m to its braking point at its 10 m/s
        assert!(first.has_windows, "{first:?}");
        let left = first.time_to_next_brake_s.unwrap();
        assert!((left - 38.5).abs() < 0.2, "{first:?}");

        // A slower wet lap braking earlier, 8 m/s, from the grid: not a lap to time calls by
        race_laps(&dir, 1..=1, 8.0);
        assert_eq!(complete_laps(&engineer).await, 1.0);
        let opening = engineer.track_now().unwrap();
        assert_eq!((opening.lap, opening.lap_distance_m), (2, 0.0));
        // 400 m to practice's braking point at its 10 m/s, less the buffer
        let left = opening.time_to_next_brake_s.unwrap();
        assert!((left - 38.5).abs() < 0.2, "{opening:?}");
        // Another: the windows are the newest clean lap's
        race_laps(&dir, 2..=2, 8.0);
        assert_eq!(complete_laps(&engineer).await, 2.0);
        let wet = engineer.track_now().unwrap();
        assert_eq!((wet.lap, wet.lap_distance_m), (3, 0.0));
        // 300 m to the braking point at 8 m/s, less the buffer
        let left = wet.time_to_next_brake_s.unwrap();
        assert!((left - 36.0).abs() < 0.2, "{wet:?}");
    }

    /// What the commentary follows comes with every snapshot, outside races too, and the track now
    /// knows a flying lap in qualifying from the laps around it
    #[tokio::test(flavor = "multi_thread")]
    async fn commentary_follows_every_session_and_flying_laps_are_qualifyings() {
        for (session, invalidated, flying) in [
            ("qualifying", false, true),
            ("qualifying", true, false),
            ("practice", false, false),
        ] {
            let (dir, engineer) = race();
            drop(engineer);
            edit_recording(
                &dir,
                &format!("UPDATE session SET session_type = '{session}'; UPDATE telemetry \
                 SET delta_best = 0.2, lap_invalidated = {} WHERE is_player",
                i64::from(invalidated)),
            );
            let engineer = reopen(&dir);
            let pulse = tick(&engineer).await.pulse.expect("in every session");
            assert_eq!(pulse.session_type.as_deref(), Some(session));
            assert_eq!(pulse.last_lap.map(|lap| lap.lap + 1), Some(pulse.lap));
            assert!(!pulse.player_finished);
            assert_eq!(pulse.in_quali_hot_lap, flying, "{session} {invalidated}");
            // The thread's next tick has it from the snapshot
            let deadline = Instant::now() + Duration::from_secs(10);
            while engineer.track_now().unwrap().in_quali_hot_lap != flying {
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_laps_weigh_the_wetness_and_take_the_tyres_before_the_line() {
        // As practice 1: the track 50% wet from 150 s, halfway through lap 2, and the player's
        // wets given first by the standings row that ends lap 2
        let (dir, engineer) = changing_race();
        edit_recording(
            &dir,
            "UPDATE session SET session_type = 'practice', session_number = 1;
             UPDATE standings SET vehicle = 'Oreca 07',
                 front_tire_compound_name = CASE WHEN session_time >= 200 THEN 'Wet'
                     ELSE 'Medium' END,
                 rear_tire_compound_name = CASE WHEN session_time >= 200 THEN 'Wet'
                     ELSE 'Medium' END
                 WHERE vehicle_id = 1;",
        );
        assert_eq!(complete_laps(&engineer).await, 3.0);
        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        // Lap 2's rows are 0% at 100 s and 50% at 150 s and 200 s: 25% for as long as each held
        // (a plain average of them is 33%). Lap 2 was driven on mediums, lap 3 on wets
        assert_eq!(
            query(
                &engineer,
                "SELECT lap, wetness_avg_pct, compound FROM earlier_laps ORDER BY rowid",
            )
            .await,
            [
                ["1", "0", "\"Medium\""],
                ["2", "25", "\"Medium\""],
                ["3", "50", "\"Wet\""]
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_marks_the_laps_of_this_session() {
        let (dir, engineer) = race();
        edit_recording(&dir, "UPDATE session SET session_number = 1;");
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // The same race, its clock gone back: the epoch first, its scoring after
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::begin_epoch(&conn, i64::MAX, bono_sim::sql::EpochReason::ClockRollback)
            .unwrap();
        let laps = "SELECT session_type, session_number, this_session, COUNT(*) FROM earlier_laps \
                    GROUP BY 1, 2, 3";
        // After the header: the note that the other tables are incomplete comes first
        assert_eq!(
            query(&engineer, laps).await[1..],
            [["\"race\"", "1", "0", "3"]]
        );
        session_rows(&conn, "race");
        assert_eq!(query(&engineer, laps).await, [["\"race\"", "1", "1", "3"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_skipped_epoch_isnt_the_one_left() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // Qualifying on softs and then the race, both before the stream reads on
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::begin_epoch(&conn, i64::MAX - 1, bono_sim::sql::EpochReason::Session)
            .unwrap();
        session_rows(&conn, "qualifying");
        conn.execute(
            "UPDATE standings SET front_tire_compound_name = 'Soft' WHERE id >= \
             (SELECT standings_from FROM epoch WHERE id = ?)",
            [i64::MAX - 1],
        )
        .unwrap();
        bono_sim::sql::begin_epoch(&conn, i64::MAX, bono_sim::sql::EpochReason::Session).unwrap();
        session_rows(&conn, "race");
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, compound, COUNT(*) FROM earlier_laps GROUP BY 1, 2",
            )
            .await,
            [["\"practice\"", "\"Medium\"", "3"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_event_forgets_the_earlier_laps() {
        use bono_sim::sql::{EpochReason, clear_tables};
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        next_epoch(&dir, i64::MAX - 1, EpochReason::Session, "qualifying");
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM earlier_laps").await,
            3.0
        );

        // The recording cleared for another event: a newer epoch, the oldest one left
        let conn = super::super::tests::open_recording(dir.path());
        clear_tables(&conn, Some(i64::MAX)).unwrap();
        session_rows(&conn, "practice");
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM earlier_laps").await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_clear_carries_none_of_the_last_events_laps() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // Cleared straight after the practice's laps: they're the last event's
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::clear_tables(&conn, Some(i64::MAX)).unwrap();
        session_rows(&conn, "practice");
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM earlier_laps").await,
            0.0
        );
    }

    /// The player's per-wheel lap stats of complete laps as `table` has them, in one comparable
    /// projection.
    async fn wheel_stats_of(engineer: &Engineer, table: &str) -> Vec<Vec<String>> {
        let player = if table == "lap_wheel_stats" {
            "WHERE vehicle_id = 1 AND lap IN (SELECT lap FROM lap_stats WHERE vehicle_id = 1 \
             AND complete = 1)"
        } else {
            ""
        };
        query(
            engineer,
            &format!(
                "SELECT lap, wheel, wheel_name, ROUND(life_start_pct, 3), ROUND(life_end_pct, 3), \
                 ROUND(surface_avg_c, 3), ROUND(surface_peak_c, 3), ROUND(inner_avg_c, 3), \
                 ROUND(middle_avg_c, 3), ROUND(outer_avg_c, 3), ROUND(carcass_avg_c, 3), \
                 ROUND(optimal_c, 3), ROUND(pressure_avg_kpa, 3), ROUND(brake_avg_c, 3), \
                 ROUND(brake_peak_c, 3), ROUND(grip_force_avg_n, 3) FROM {table} {player} \
                 ORDER BY lap, wheel"
            ),
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_lap_wheel_stats_keep_the_players_tyres_of_the_laps_left() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        let before = wheel_stats_of(&engineer, "lap_wheel_stats").await;
        assert_eq!(before.len(), 12, "{before:?}");
        // The lap in progress has tyre rows too, and the rival's laps are there: both left out
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_wheel_stats WHERE vehicle_id = 1 AND lap = 4"
            )
            .await,
            4.0
        );
        assert_ne!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_wheel_stats WHERE vehicle_id <> 1"
            )
            .await,
            0.0
        );

        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        // The same figures, kept for the epoch left; the session's own are empty again
        assert_eq!(wheel_stats_of(&engineer, "earlier_lap_wheel_stats").await, before);
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM lap_wheel_stats").await,
            0.0
        );
        // Each row is of one of `earlier_laps`' complete laps, whose identity it shares
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, session_number, this_session, car, COUNT(*), \
                 COUNT(DISTINCT lap) FROM earlier_lap_wheel_stats GROUP BY 1, 2, 3, 4",
            )
            .await,
            [["\"practice\"", "1", "0", "\"Oreca 07\"", "12", "3"]]
        );
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM earlier_lap_wheel_stats w WHERE NOT EXISTS (SELECT 1 \
                 FROM earlier_laps l WHERE l.complete = 1 AND (l.session_type, l.session_number, \
                 l.this_session, l.car, l.lap) = (w.session_type, w.session_number, \
                 w.this_session, w.car, w.lap))"
            )
            .await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_lap_wheel_stats_are_read_again_after_a_restart_mid_weekend() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        let practice = wheel_stats_of(&engineer, "lap_wheel_stats").await;
        drop(engineer);
        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        // Bono started again in qualifying: practice was never followed
        let engineer = reopen(&dir);
        assert_eq!(
            wheel_stats_of(&engineer, "earlier_lap_wheel_stats").await,
            practice
        );
        // What building them wrote is undone: the stream tables are qualifying's alone
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM lap_wheel_stats").await,
            0.0
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_event_forgets_the_earlier_lap_wheel_stats() {
        use bono_sim::sql::{EpochReason, clear_tables};
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        next_epoch(&dir, i64::MAX - 1, EpochReason::Session, "qualifying");
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM earlier_lap_wheel_stats").await,
            12.0
        );

        let conn = super::super::tests::open_recording(dir.path());
        clear_tables(&conn, Some(i64::MAX)).unwrap();
        session_rows(&conn, "practice");
        assert_eq!(
            number(&engineer, "SELECT COUNT(*) FROM earlier_lap_wheel_stats").await,
            0.0
        );
    }

    #[test]
    fn stops_for_matches_the_projection() {
        assert_eq!(stops_for(Some(-7.97), Some(31.03)), Some(1));
        assert_eq!(stops_for(Some(0.5), Some(31.0)), Some(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_session_borrows_the_earlier_baseline() {
        let (dir, engineer) = race();
        drop(engineer);
        // Practice at 2.9 L a lap
        edit_recording(
            &dir,
            &format!("{PRACTICE} UPDATE telemetry SET fuel = 60.0 - session_time * 0.029;"),
        );
        let engineer = reopen(&dir);
        assert_eq!(complete_laps(&engineer).await, 3.0);

        next_epoch(
            &dir,
            i64::MAX,
            bono_sim::sql::EpochReason::Session,
            "qualifying",
        );
        // A lap of qualifying, and the rival out too
        let conn = super::super::tests::open_recording(dir.path());
        append_rows(&conn, 110.0, 1, 10.0);
        conn.execute_batch(
            "INSERT INTO telemetry (vehicle_id, is_player, session_time, lap, speed) \
             VALUES (2, 0, 110.0, 1, 10.0);
             INSERT INTO standings (vehicle_id, is_player, session_time, laps_completed, driver) \
             VALUES (2, 0, 110.0, 0, 'Lena Fischer');",
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            number(
                &engineer,
                "SELECT COUNT(*) FROM lap_stats WHERE vehicle_id = 1 AND complete AND green",
            )
            .await,
            1.0
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT s.vehicle_id, s.baseline_source, s.baseline_session, \
                 ROUND(s.fuel_per_lap_l, 3) \
                 FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id \
                 ORDER BY s.vehicle_id",
            )
            .await,
            [
                ["1", "\"earlier session\"", "\"practice 1\"", "2.9"],
                ["2", "NULL", "NULL", "NULL"]
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_race_on_a_real_grid_plans_from_earlier_laps() {
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // On the grid: the player's car, none of its laps done, and no clock or laps yet
        next_epoch(&dir, i64::MAX, bono_sim::sql::EpochReason::Session, "race");
        edit_recording(
            &dir,
            &format!(
                "{EVENT}
                UPDATE session SET phase = 'grid_walk', session_end_time = NULL, max_laps = 0,
                    time_remaining = NULL WHERE session_type = 'race';"
            ),
        );
        assert_eq!(complete_laps(&engineer).await, 0.0);
        // 6000 s at practice's 100 s a lap
        assert_eq!(
            query(
                &engineer,
                "SELECT s.laps_needed, s.laps_needed_source, s.baseline_source \
                 FROM stints s JOIN cars_now c ON c.current_stint_id = s.stint_id \
                 WHERE c.is_player = 1",
            )
            .await,
            [[
                "60",
                "\"race length from the event schedule\"",
                "\"earlier session\""
            ]]
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT expected_laps, plan_source FROM sessions_now WHERE status = 'current'",
            )
            .await,
            [["60", "\"practice 1, 3 green laps\""]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plan_from_earlier_laps_takes_their_tank_without_the_cars() {
        let (dir, engineer) = race();
        // Practice on a 90 L tank
        edit_recording(
            &dir,
            &format!(
                "{PRACTICE}
                INSERT INTO car_state (telemetry_id, vehicle_id, session_time, fuel_capacity)
                SELECT MIN(id), 1, MIN(session_time), 90.0 FROM telemetry WHERE is_player = 1;"
            ),
        );
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // On the grid, the car's tank not given
        next_epoch(&dir, i64::MAX, bono_sim::sql::EpochReason::Session, "race");
        edit_recording(
            &dir,
            &format!(
                "{EVENT}
                UPDATE session SET phase = 'grid_walk', session_end_time = NULL, max_laps = 0,
                    time_remaining = NULL WHERE session_type = 'race';
                INSERT INTO car_state (telemetry_id, vehicle_id, session_time, fuel_capacity)
                SELECT MAX(id), 1, MAX(session_time), NULL FROM telemetry WHERE is_player = 1;"
            ),
        );
        assert_eq!(
            query(
                &engineer,
                "SELECT tank_capacity_l, plan_source FROM sessions_now WHERE status = 'current'",
            )
            .await,
            [["90", "\"practice 1, 3 green laps\""]]
        );
    }

    /// The player's first `count` laps of practice 1, each `time` s, `fuel` L and `energy` %, of
    /// the first epoch carried over.
    fn practice_laps(count: i64, time: f64, fuel: f64, energy: f64) -> Vec<EarlierLap> {
        (1..=count)
            .map(|lap| EarlierLap {
                session_type: Some("practice".into()),
                session_number: Some(1),
                car: None,
                lap: Lap {
                    lap,
                    time: Some(time),
                    fuel_used: Some(fuel),
                    energy_start: Some(0.9),
                    energy_used: Some(energy / 100.0),
                    ..lap_with(false, false, (1.0, 1.0))
                },
                wetness_avg_pct: None,
                track_c: None,
                compound: None,
                tank_l: None,
                run: 1,
                wheels: Vec::new(),
            })
            .collect()
    }

    /// `sessions_now` as written in `session` (its columns), of an event of `event` (each row's
    /// columns), the plan from `stint` and a 90 L tank.
    fn plan(session: &str, event: &[&str], stint: &Stint) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        let sc = Scoring {
            session: Some(columns(&conn, session)),
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::new(),
            player: None,
            event: event.iter().map(|r| columns(&conn, r)).collect(),
            rules: Vec::new(),
        };
        write_sessions(&conn, &sc, Some(100.0), Some(stint), Some(90.0), false).unwrap();
        conn
    }

    const QUALIFYING: &str = "'qualifying' AS session_type, 1 AS session_number, 'green' AS phase";
    const QUALIFYING_ROW: &str = "0 AS event_order, 'qualifying' AS session_type, \
        1 AS session_number, 900.0 AS length_time, 'time' AS finish";
    const RACE_ROW: &str = "1 AS event_order, 'race' AS session_type, 1 AS session_number, \
        4320.0 AS length_time, 'time' AS finish";

    /// Whether every number of the race's plan is NULL, and its source.
    fn race_plan_numbers(conn: &Connection) -> (bool, Option<String>) {
        conn.query_row(
            "SELECT COALESCE(expected_laps, pace_s, fuel_per_lap_l, energy_per_lap_pct, \
             fuel_to_finish_l, energy_to_finish_pct, tank_capacity_l, stops_needed) IS NULL, \
             plan_source FROM sessions_now WHERE session_type = 'race'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    #[test]
    fn the_race_plan_uses_practice_laps() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let conn = plan(
            QUALIFYING,
            &[QUALIFYING_ROW, RACE_ROW],
            &Stint::earlier(&fallback),
        );
        let race = row(
            &conn,
            "SELECT * FROM sessions_now WHERE session_type = 'race'",
            [],
        )
        .unwrap()
        .unwrap();
        assert_eq!(race.f("expected_laps"), Some(39.0));
        let close = |column: &str, value: f64, within: f64| {
            let got = race.f(column);
            assert!(
                got.is_some_and(|got| (got - value).abs() < within),
                "{column}: {got:?}"
            );
        };
        close("fuel_to_finish_l", 113.1, 0.05);
        close("energy_to_finish_pct", 97.5, 1e-6);
        assert_eq!(race.i("stops_needed"), Some(1));
        let source = race.text("plan_source").unwrap_or_default();
        assert!(source.starts_with("practice 1"), "{source}");
        // Qualifying, under way and no race, has none
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT plan_source FROM sessions_now WHERE session_type = 'qualifying'",
                [],
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn no_plan_without_a_length() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let conn = plan(
            QUALIFYING,
            &[
                QUALIFYING_ROW,
                "1 AS event_order, 'race' AS session_type, 1 AS session_number, \
                 'unknown' AS finish",
            ],
            &Stint::earlier(&fallback),
        );
        assert_eq!(
            race_plan_numbers(&conn),
            (true, Some("race length unknown".into()))
        );
    }

    #[test]
    fn no_plan_once_the_race_is_green() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let conn = plan(
            "'race' AS session_type, 1 AS session_number, 'green' AS phase",
            &[QUALIFYING_ROW, RACE_ROW],
            &Stint::earlier(&fallback),
        );
        assert_eq!(race_plan_numbers(&conn), (true, None));
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM sessions_now WHERE plan_source IS NOT NULL",
                [],
            )
            .unwrap(),
            Some(0)
        );
    }

    #[test]
    fn sessions_line_tells_the_race_ahead() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.4);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let conn = plan(
            QUALIFYING,
            &[
                QUALIFYING_ROW,
                "1 AS event_order, 'warmup' AS session_type, 1 AS session_number, \
                 600.0 AS length_time, 'time' AS finish",
                "2 AS event_order, 'race' AS session_type, 1 AS session_number, \
                 4320.0 AS length_time, 'time' AS finish",
                "3 AS event_order, 'race' AS session_type, 2 AS session_number, \
                 1 AS length_laps, 'laps' AS finish",
            ],
            &Stint::earlier(&fallback),
        );
        conn.execute_batch(
            "INSERT INTO rules_now VALUES ('fuel_use_multiplier', NULL, '×2'), \
             ('tire_wear_multiplier', NULL, '×2'), ('damage_multiplier', NULL, '×1');",
        )
        .unwrap();
        assert_eq!(
            sessions_line(&conn).unwrap().as_deref(),
            Some(
                "race 1 in 2 sessions: 72 min (time), fuel ×2, tyres ×2; plan ~39 laps, 113 L, \
                 VE 94%, 1 stop (from practice 1, 4 green laps) | race 2 in 3 sessions: 1 lap, \
                 fuel ×2, tyres ×2; plan ~1 lap, 3 L, VE 2%, 0 stops (from practice 1, 4 green laps)"
            )
        );
    }

    #[test]
    fn no_sessions_line_without_a_race_ahead() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        // Qualifying only
        let conn = plan(QUALIFYING, &[QUALIFYING_ROW], &Stint::earlier(&fallback));
        assert_eq!(sessions_line(&conn).unwrap(), None);
        // The race under way
        let conn = plan(
            "'race' AS session_type, 1 AS session_number, 'green' AS phase",
            &[QUALIFYING_ROW, RACE_ROW],
            &Stint::earlier(&fallback),
        );
        assert_eq!(sessions_line(&conn).unwrap(), None);
    }

    #[test]
    fn the_fallback_is_the_newest_session_with_two_green_laps() {
        let mut earlier = practice_laps(7, 112.0, 2.9, 2.5);
        // Qualifying after it, with only one green lap
        earlier.extend(
            practice_laps(2, 100.0, 2.0, 2.0)
                .into_iter()
                .map(|mut lap| {
                    lap.session_type = Some("qualifying".into());
                    lap.lap.green = lap.lap.lap == 1;
                    lap
                }),
        );
        let practice = fallback(&earlier, 1, None, None).unwrap();
        assert_eq!(practice.label, "practice 1, 5 green laps");
        let used = practice.laps.iter().map(|lap| lap.lap).collect::<Vec<_>>();
        assert_eq!(used, [3, 4, 5, 6, 7]);
        assert_eq!(
            Stint::earlier(&practice).baseline_session.as_deref(),
            Some("practice 1")
        );
        // Then laps of the race, which has no number, before it was restarted
        let mut restarted = practice_laps(2, 100.0, 2.0, 2.0);
        for lap in &mut restarted {
            lap.session_type = Some("race".into());
            lap.session_number = None;
        }
        earlier.extend(restarted);
        let conn = Connection::open_in_memory().unwrap();
        let race = columns(&conn, "'race' AS session_type, NULL AS session_number");
        assert_eq!(
            fallback(&earlier, 1, Some(&race), None).unwrap().label,
            "race, earlier in this session, 2 green laps"
        );
        assert_eq!(
            fallback(&earlier, 1, None, None).unwrap().label,
            "race, 2 green laps"
        );
        assert!(fallback(&[], 1, None, None).is_none());
    }

    #[test]
    fn without_two_green_laps_the_fallback_is_the_newest_single_one() {
        // Practice with one green lap, then qualifying with one
        let mut earlier = practice_laps(2, 112.0, 2.9, 2.5);
        earlier[1].lap.green = false;
        earlier.extend(practice_laps(2, 100.0, 2.0, 2.0).into_iter().map(|mut lap| {
            lap.session_type = Some("qualifying".into());
            lap.run = 2;
            lap.lap.green = lap.lap.lap == 2;
            lap
        }));
        let qualifying = fallback(&earlier, 2, None, None).unwrap();
        assert_eq!(qualifying.label, "qualifying 1, 1 green lap");
        assert_eq!(qualifying.laps.len(), 1);
        let stint = Stint::earlier(&qualifying);
        assert_eq!(stint.baseline_session.as_deref(), Some("qualifying 1"));
        assert_eq!(stint.avg_time, Some(100.0));
        // A rough plan from it, saying so
        let conn = plan(QUALIFYING, &[QUALIFYING_ROW, RACE_ROW], &stint);
        let race = row(&conn, "SELECT * FROM sessions_now WHERE session_type = 'race'", [])
            .unwrap()
            .unwrap();
        assert_eq!(race.f("expected_laps"), Some(44.0));
        assert_eq!(race.f("fuel_per_lap_l"), Some(2.0));
        assert_eq!(
            race.text("plan_source"),
            Some("qualifying 1, 1 green lap")
        );
        // A run of two after it is still preferred
        earlier.extend(practice_laps(2, 105.0, 2.0, 2.0).into_iter().map(|mut lap| {
            lap.session_type = Some("warmup".into());
            lap.run = 3;
            lap
        }));
        assert_eq!(
            fallback(&earlier, 3, None, None).unwrap().label,
            "warmup 1, 2 green laps"
        );
        // No green lap at all: no plan
        for lap in &mut earlier {
            lap.lap.green = false;
        }
        assert!(fallback(&earlier, 3, None, None).is_none());
    }

    #[test]
    fn a_race_paused_before_its_start_is_planned() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let paused = "'race' AS session_type, 1 AS session_number, 'paused' AS phase";
        let conn = plan(paused, &[QUALIFYING_ROW, RACE_ROW], &Stint::earlier(&fallback));
        assert_eq!(
            race_plan_numbers(&conn),
            (false, Some("practice 1, 4 green laps".into()))
        );
        assert_eq!(
            sessions_line(&conn).unwrap().as_deref(),
            Some(
                "race 1 (not started): 72 min (time); plan ~39 laps, 113 L, VE 98%, 1 stop \
                 (from practice 1, 4 green laps)"
            )
        );
        // Paused once the car has started: mid-race, no plan
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        let sc = Scoring {
            session: Some(columns(&conn, paused)),
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::new(),
            player: None,
            event: [QUALIFYING_ROW, RACE_ROW]
                .iter()
                .map(|r| columns(&conn, r))
                .collect(),
            rules: Vec::new(),
        };
        let stint = Stint::earlier(&fallback);
        write_sessions(&conn, &sc, Some(100.0), Some(&stint), Some(90.0), true).unwrap();
        assert_eq!(race_plan_numbers(&conn), (true, None));
    }

    #[test]
    fn the_fallback_keeps_to_the_players_car() {
        let mut earlier = practice_laps(3, 112.0, 2.9, 2.5);
        for lap in &mut earlier {
            lap.car = Some("Oreca 07".into());
        }
        // Qualifying in another car
        earlier.extend(
            practice_laps(2, 100.0, 2.0, 2.0)
                .into_iter()
                .map(|mut lap| {
                    lap.session_type = Some("qualifying".into());
                    lap.car = Some("Ferrari 499P".into());
                    lap
                }),
        );
        let label = |car| fallback(&earlier, 1, None, car).unwrap().label;
        assert_eq!(label(Some("Oreca 07")), "practice 1, 3 green laps");
        assert_eq!(label(Some("Ferrari 499P")), "qualifying 1, 2 green laps");
        // Not known: any
        assert_eq!(label(None), "qualifying 1, 2 green laps");
        assert!(fallback(&earlier, 1, None, Some("Porsche 963")).is_none());
    }

    #[test]
    fn a_race_the_event_doesnt_list_plans_nothing() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        // Race 2 on the grid, of an event listing only race 1
        let conn = plan(
            "'race' AS session_type, 2 AS session_number, 'before_start' AS phase",
            &[QUALIFYING_ROW, RACE_ROW],
            &Stint::earlier(&fallback),
        );
        assert_eq!(
            scalar::<String>(&conn, "SELECT group_concat(status) FROM sessions_now", []).unwrap(),
            Some("unknown,unknown".into())
        );
        assert_eq!(race_plan_numbers(&conn), (true, None));
        assert_eq!(sessions_line(&conn).unwrap(), None);
    }

    #[test]
    fn a_session_numbered_otherwise_than_the_events_plans_nothing() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        // Practice 2, of an event listing only practice 1 and the race
        let conn = plan(
            "'practice' AS session_type, 2 AS session_number, 'green' AS phase",
            &[
                "0 AS event_order, 'practice' AS session_type, 1 AS session_number, \
                 3600.0 AS length_time, 'time' AS finish",
                RACE_ROW,
            ],
            &Stint::earlier(&fallback),
        );
        assert_eq!(
            scalar::<String>(&conn, "SELECT group_concat(status) FROM sessions_now", []).unwrap(),
            Some("unknown,unknown".into())
        );
        assert_eq!(race_plan_numbers(&conn), (true, None));
        assert_eq!(sessions_line(&conn).unwrap(), None);
    }

    #[test]
    fn a_session_not_known_yet_plans_nothing() {
        let earlier = practice_laps(4, 112.0, 2.9, 2.5);
        let fallback = fallback(&earlier, 1, None, None).unwrap();
        let stint = Stint::earlier(&fallback);
        let statuses = |conn: &Connection| {
            scalar::<String>(conn, "SELECT group_concat(status) FROM sessions_now", []).unwrap()
        };
        // Its row without a type
        let conn = plan("'green' AS phase", &[QUALIFYING_ROW, RACE_ROW], &stint);
        assert_eq!(statuses(&conn), Some("unknown,unknown".into()));
        assert_eq!(race_plan_numbers(&conn), (true, None));
        // No row yet
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        let sc = Scoring {
            session: None,
            yellow_sectors: Vec::new(),
            sector_yellows: false,
            cars: BTreeMap::new(),
            player: None,
            event: [QUALIFYING_ROW, RACE_ROW]
                .iter()
                .map(|r| columns(&conn, r))
                .collect(),
            rules: Vec::new(),
        };
        write_sessions(&conn, &sc, None, Some(&stint), Some(90.0), false).unwrap();
        assert_eq!(statuses(&conn), Some("unknown,unknown".into()));
        assert_eq!(race_plan_numbers(&conn), (true, None));
    }

    #[test]
    fn strategy_line_says_when_the_use_is_an_earlier_sessions() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, lap) \
             VALUES (1, 1, 1, 2);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, fuel_per_lap_l, \
                 fuel_laps_left, fuel_runs_out_lap, baseline_source, baseline_session) \
             VALUES (1, 1, 1, 2.9, 20.0, 22.0, 'earlier session', 'practice 1');",
        )
        .unwrap();
        let (_, line) = strategy_line(&conn, false).unwrap().unwrap();
        assert!(line.contains(" | use from practice 1"), "{line}");
    }

    #[test]
    fn strategy_line_says_how_long_a_full_refill_lasts() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        // 75 L at 2.5 L a lap is 30 laps, 100% at 4% a lap 25: 25 laps of 96 s
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, lap) \
             VALUES (1, 1, 1, 2);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, fuel_per_lap_l, \
                 fuel_laps_left, fuel_runs_out_lap, energy_per_lap_pct, energy_laps_left, \
                 energy_runs_out_lap, tank_capacity_l, avg_lap_s, laps_needed, margin_laps, \
                 stops_needed) \
             VALUES (1, 1, 1, 2.5, 20.0, 22.0, 4.0, 15.0, 17.0, 75.0, 96.0, 40.0, -25.0, 1);",
        )
        .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(
            line.contains(
                " | a full refill lasts 40 min at today's use (longer with slower laps) | "
            ),
            "{line}"
        );
        assert!(line.contains(", 1 stop needed at today's pace and use"), "{line}");
        // On fuel alone: 30 laps
        conn.execute("UPDATE stints SET energy_per_lap_pct = NULL", [])
            .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(line.contains("a full refill lasts 48 min"), "{line}");
        conn.execute("UPDATE stints SET avg_lap_s = NULL", []).unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(!line.contains("full refill"), "{line}");
    }

    #[test]
    fn strategy_line_gives_the_exit_level_for_boxing_this_lap() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        // 55.3% to the flag at 4% a lap, 16% into lap 11: 55.3 - 0.84 * 4 = 51.94%, and a lap's
        // margin: 55.94% on leaving
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, lap) \
             VALUES (1, 1, 1, 11);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, fuel_per_lap_l, \
                 fuel_laps_left, fuel_runs_out_lap, energy_per_lap_pct, energy_laps_left, \
                 energy_runs_out_lap, tank_capacity_l, lap_fraction, laps_needed, margin_laps, \
                 stops_needed, fuel_to_finish_l, energy_to_finish_pct) \
             VALUES (1, 1, 1, 2.5, 20.0, 31.0, 4.0, 5.0, 16.0, 30.0, 0.16, 13.8, -8.8, 1, \
                 34.5, 55.3);",
        )
        .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        // 34.5 - 0.84 * 2.5 + 2.5 = 34.9 L, more than the tank holds
        assert!(
            line.ends_with(", boxing at the end of this lap leave with 30.0 L, 55.9% VE"),
            "{line}"
        );
        // Fuel only
        conn.execute(
            "UPDATE stints SET energy_per_lap_pct = NULL, energy_to_finish_pct = NULL, \
             tank_capacity_l = 90.0",
            [],
        )
        .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(line.ends_with("leave with 34.9 L"), "{line}");
        // At the line: the whole lap is still to come
        conn.execute("UPDATE stints SET lap_fraction = 0.0", [])
            .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(line.ends_with("leave with 34.5 L"), "{line}");
        // Not with more than one stop left, nor without the lap's progress
        conn.execute("UPDATE stints SET stops_needed = 2", []).unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(!line.contains("leave with"), "{line}");
        conn.execute("UPDATE stints SET stops_needed = 1, lap_fraction = NULL", [])
            .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(!line.contains("leave with"), "{line}");
    }

    #[test]
    fn leave_to_finish_keeps_a_lap_in_hand() {
        let leave = |need, done, cap| leave_to_finish(need, 4.0, done, cap);
        // 10 laps to go from the line, 9 after this one: 36%, and a lap
        assert_eq!(leave(40.0, 0.0, 100.0), 40.0);
        // At the lap's end, all 10 are still to run
        assert_eq!(leave(40.0, 1.0, 100.0), 44.0);
        // As much of the lap as the tank holds, and no more than it
        assert_eq!(leave(98.0, 1.0, 100.0), 100.0);
        assert_eq!(leave(180.0, 1.0, 100.0), 100.0);
        // The race ends on this lap: nothing to fill for
        assert_eq!(leave(4.0, 0.0, 100.0), 0.0);
        assert_eq!(leave(1.0, 0.5, 100.0), 0.0);
        // Nor for what rounding leaves: 50 laps less 49.3 is a hair over 0.7
        let rounded = (50.0 - 49.3) * 4.0;
        assert!(rounded > 0.7 * 4.0);
        assert!(leave(rounded, 0.3, 100.0) < 1e-9);
        // No tank size known
        assert_eq!(leave(40.0, 1.0, f64::INFINITY), 44.0);
    }

    #[test]
    fn the_fill_margin_leaves_the_range_as_it_is() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, lap) \
             VALUES (1, 1, 1, 11);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, fuel_per_lap_l, \
                 fuel_laps_left, fuel_runs_out_lap, tank_capacity_l, lap_fraction, laps_needed, \
                 margin_laps, stops_needed, fuel_to_finish_l) \
             VALUES (1, 1, 1, 2.5, 10.3, 21.3, 75.0, 0.0, 10.0, 0.3, 0, 25.0);",
        )
        .unwrap();
        let (_, line) = strategy_line(&conn, true).unwrap().unwrap();
        assert!(
            line.ends_with("to the flag 10.0 laps, 25.0 L: enough, 0.3 laps spare"),
            "{line}"
        );
    }

    #[test]
    fn to_finish_is_the_strategy_lines_exit_level_for_a_prepared_stop() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        assert_eq!(to_finish(&conn).unwrap(), ToFinish::default());
        // As in `strategy_line_gives_the_exit_level_for_boxing_this_lap`
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, lap) \
             VALUES (1, 1, 1, 11);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, fuel_per_lap_l, \
                 energy_per_lap_pct, tank_capacity_l, lap_fraction, stops_needed, \
                 fuel_to_finish_l, energy_to_finish_pct) \
             VALUES (1, 1, 1, 2.5, 4.0, 30.0, 0.16, 1, 34.5, 55.3);",
        )
        .unwrap();
        let to = to_finish(&conn).unwrap();
        // Capped at the tank
        assert_eq!(to.fuel_l.map(|f| (f.leave, f.per_lap)), Some((30.0, 2.5)));
        let energy = to.energy_pct.unwrap();
        assert!((energy.leave - 55.94).abs() < 1e-9 && energy.per_lap == 4.0, "{energy:?}");
        // More than one stop left: a full refill, the most that can be taken
        conn.execute("UPDATE stints SET energy_to_finish_pct = 180.0", []).unwrap();
        assert_eq!(to_finish(&conn).unwrap().energy_pct.unwrap().leave, 100.0);
    }

    /// The derived tables `now` seconds into a session, with the recording's session rows from
    /// `weather`: (time, wetness, rain), as fractions, from id 1 on. The player is vehicle 1, an
    /// Oreca 07 in Hypercar on mediums, in stint 1.
    fn conditions_db(now: f64, weather: &[(f64, Option<f64>, Option<f64>)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "ATTACH DATABASE ':memory:' AS recording;
             CREATE TABLE recording.session (id INTEGER PRIMARY KEY, session_time REAL, \
                 track_wetness_average REAL, rain REAL);
             INSERT INTO cars_now (vehicle_id, is_player, current_stint_id, vehicle, \
                 vehicle_class, front_compound) VALUES (1, 1, 1, 'Oreca 07', 'Hypercar', 'Medium');",
        )
        .unwrap();
        conn.execute("INSERT INTO race_state (session_time_s) VALUES (?)", [now])
            .unwrap();
        for (t, wetness, rain) in weather {
            conn.execute(
                "INSERT INTO recording.session (session_time, track_wetness_average, rain) \
                 VALUES (?, ?, ?)",
                params![t, wetness, rain],
            )
            .unwrap();
        }
        conn
    }

    /// A car in `class` on `compound` now (added if it's new), and its green laps on it, one
    /// started at each of `starts` with the time given.
    fn class_laps(
        conn: &Connection,
        vehicle: i64,
        class: &str,
        compound: Option<&str>,
        laps: &[(f64, f64)],
    ) {
        conn.execute(
            "INSERT OR IGNORE INTO cars_now (vehicle_id, is_player, vehicle_class, front_compound) \
             VALUES (?, 0, ?, ?)",
            params![vehicle, class, compound],
        )
        .unwrap();
        for (start, time) in laps {
            conn.execute(
                "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, green, pit, \
                 front_compound) \
                 VALUES (?1, (SELECT COUNT(*) + 1 FROM lap_stats WHERE vehicle_id = ?1), ?2, ?3, \
                 1, 1, 0, ?4)",
                params![vehicle, start, time, compound],
            )
            .unwrap();
        }
    }

    /// Raining lightly, the track 40% wet and steady: always changing
    const RAINING: [(f64, Option<f64>, Option<f64>); 1] = [(0.0, Some(0.4), Some(0.05))];

    fn conditions(conn: &Connection) -> Option<String> {
        conditions_line(conn, 1).unwrap().map(|(_, line)| line)
    }

    #[test]
    fn conditions_line_is_absent_on_a_steady_dry_track() {
        let conn = conditions_db(
            1000.0,
            &[(0.0, Some(0.0), Some(0.0)), (400.0, Some(0.0), Some(0.0))],
        );
        class_laps(&conn, 1, "Hypercar", Some("Medium"), &[(800.0, 112.0)]);
        // Two dry compounds in the class: a dry race can run several
        class_laps(&conn, 2, "Hypercar", Some("Hard"), &[(800.0, 112.5)]);
        assert_eq!(conditions(&conn), None);
    }

    #[test]
    fn conditions_line_shows_the_trend_when_it_rains() {
        // 12% wet 5 min ago, 40% now
        let conn = conditions_db(
            1000.0,
            &[
                (0.0, Some(0.12), Some(0.05)),
                (800.0, Some(0.4), Some(0.05)),
            ],
        );
        let line = conditions(&conn).unwrap();
        assert!(
            line.starts_with("wetness 40%, from 12% 5 min ago, rising"),
            "{line}"
        );
        // Drying: 40% to 20%; and steady within 5 points
        let conn = conditions_db(
            1000.0,
            &[(0.0, Some(0.4), Some(0.05)), (800.0, Some(0.2), Some(0.05))],
        );
        let line = conditions(&conn).unwrap();
        assert!(
            line.starts_with("wetness 20%, from 40% 5 min ago, falling"),
            "{line}"
        );
        let conn = conditions_db(
            1000.0,
            &[(0.0, Some(0.4), Some(0.0)), (800.0, Some(0.43), Some(0.0))],
        );
        assert_eq!(conditions(&conn), None);
        let conn = conditions_db(
            1000.0,
            &[
                (0.0, Some(0.4), Some(0.05)),
                (800.0, Some(0.43), Some(0.05)),
            ],
        );
        let line = conditions(&conn).unwrap();
        assert!(
            line.starts_with("wetness 43%, from 40% 5 min ago, steady"),
            "{line}"
        );
        // The track drying with the rain stopped still shows
        let conn = conditions_db(
            1000.0,
            &[(0.0, Some(0.4), Some(0.0)), (800.0, Some(0.2), Some(0.0))],
        );
        let line = conditions(&conn).unwrap();
        assert!(
            line.starts_with("wetness 20%, from 40% 5 min ago, falling"),
            "{line}"
        );
        // A session younger than the trend: nothing to compare with
        let conn = conditions_db(
            200.0,
            &[
                (0.0, Some(0.12), Some(0.05)),
                (150.0, Some(0.4), Some(0.05)),
            ],
        );
        assert_eq!(
            conditions(&conn).as_deref(),
            Some("wetness 40% | class now: Medium 1")
        );
    }

    #[test]
    fn conditions_line_groups_class_laps_by_compound() {
        let conn = conditions_db(1000.0, &RAINING);
        // Medium averages 112.0 s over 4 cars, us among them; Wet 107.2 s over 3
        class_laps(
            &conn,
            1,
            "Hypercar",
            Some("Medium"),
            &[(500.0, 130.0), (800.0, 111.5)],
        );
        class_laps(&conn, 3, "Hypercar", Some("Medium"), &[(800.0, 112.0)]);
        class_laps(&conn, 4, "Hypercar", Some("Medium"), &[(800.0, 112.5)]);
        class_laps(&conn, 5, "Hypercar", Some("Medium"), &[(800.0, 112.0)]);
        class_laps(&conn, 6, "Hypercar", Some("Wet"), &[(800.0, 107.0)]);
        class_laps(&conn, 7, "Hypercar", Some("Wet"), &[(800.0, 107.2)]);
        class_laps(&conn, 8, "Hypercar", Some("Wet"), &[(800.0, 107.4)]);
        // Another class's, and a pit lap
        class_laps(&conn, 9, "LMP2", Some("Inter"), &[(800.0, 115.0)]);
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, green, pit, \
             front_compound) VALUES (3, 9, 900.0, 150.0, 1, 0, 1, 'Medium')",
            [],
        )
        .unwrap();
        let line = conditions(&conn).unwrap();
        assert!(line.contains(" | class now: Medium 4, Wet 3 | "), "{line}");
        assert!(
            line.contains(
                " | clean laps last 5 min: Wet 107.2 s (3 cars, 3 laps), \
                 Medium 112.0 s (4 cars, 4 laps), us Medium 111.5 s (1 lap)"
            ),
            "{line}"
        );
        assert!(!line.contains("Inter"), "{line}");
    }

    #[test]
    fn conditions_line_gives_each_groups_wetness() {
        // The track getting wetter: the mediums' laps early in the window and nearly dry, the
        // wets' late and wet. The mediums look quicker than they'd be now
        let conn = conditions_db(1000.0, &RAINING);
        class_laps(&conn, 1, "Hypercar", Some("Medium"), &[(710.0, 104.0)]);
        class_laps(
            &conn,
            3,
            "Hypercar",
            Some("Medium"),
            &[(710.0, 105.0), (810.0, 106.0)],
        );
        class_laps(&conn, 4, "Hypercar", Some("Wet"), &[(950.0, 108.0)]);
        class_laps(&conn, 5, "Hypercar", Some("Wet"), &[(950.0, 108.4)]);
        for (start, wetness) in [(710.0, 2.0), (810.0, 8.0), (950.0, 45.0)] {
            conn.execute(
                "UPDATE lap_stats SET wetness_avg_pct = ? WHERE start_s = ?",
                params![wetness, start],
            )
            .unwrap();
        }
        let line = conditions(&conn).unwrap();
        // Medium: 104, 105 and 106 s at 2%, 2% and 8%
        assert!(
            line.contains(
                " | clean laps last 5 min: Medium 105.0 s (2 cars, 3 laps, 4% wet), \
                 Wet 108.2 s (2 cars, 2 laps, 45% wet), us Medium 104.0 s (1 lap, 2% wet)"
            ),
            "{line}"
        );
    }

    #[test]
    fn conditions_line_leaves_out_unnamed_compounds() {
        let conn = conditions_db(1000.0, &RAINING);
        class_laps(&conn, 1, "Hypercar", Some("Medium"), &[(800.0, 111.5)]);
        // No name, or an empty one, on track and in our earlier laps
        class_laps(&conn, 3, "Hypercar", None, &[(800.0, 110.0)]);
        class_laps(&conn, 4, "Hypercar", Some(""), &[(800.0, 109.0)]);
        for _ in 0..2 {
            conn.execute(
                "INSERT INTO earlier_laps (car, time_s, complete, green, pit, wetness_avg_pct, \
                 compound) VALUES ('Oreca 07', 108.0, 1, 1, 0, 40.0, '')",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            conditions(&conn).as_deref(),
            Some(
                "wetness 40%, from 40% 5 min ago, steady | class now: Medium 1 | \
                 clean laps last 5 min: Medium 111.5 s (1 car, 1 lap), us Medium 111.5 s (1 lap)"
            )
        );
        // The track wet lately, steady and the rain stopped: a car with no compound name isn't a
        // second compound
        let conn = conditions_db(1000.0, &[(0.0, Some(0.2), Some(0.0))]);
        class_laps(&conn, 3, "Hypercar", None, &[]);
        class_laps(&conn, 4, "Hypercar", Some(""), &[]);
        assert_eq!(conditions(&conn), None);
        // One that has a name is
        conn.execute(
            "UPDATE cars_now SET front_compound = 'Wet' WHERE vehicle_id = 3",
            [],
        )
        .unwrap();
        assert_eq!(
            conditions(&conn).as_deref(),
            Some("wetness 20%, from 20% 5 min ago, steady | class now: Medium 1, Wet 1")
        );
    }

    #[test]
    fn conditions_line_leaves_us_out_without_a_clean_lap() {
        let conn = conditions_db(1000.0, &RAINING);
        // Our only lap of the last 5 min was into the pits
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, start_s, time_s, complete, green, pit, \
             front_compound) VALUES (1, 1, 800.0, 140.0, 1, 0, 1, 'Medium')",
            [],
        )
        .unwrap();
        class_laps(&conn, 3, "Hypercar", Some("Medium"), &[(800.0, 112.0)]);
        let line = conditions(&conn).unwrap();
        assert!(
            line.ends_with(" | clean laps last 5 min: Medium 112.0 s (1 car, 1 lap)"),
            "{line}"
        );
        assert!(!line.contains(" us "), "{line}");
    }

    #[test]
    fn conditions_line_says_when_everyone_is_on_one_compound() {
        let conn = conditions_db(1000.0, &RAINING);
        class_laps(&conn, 1, "Hypercar", Some("Medium"), &[(800.0, 111.5)]);
        for (vehicle, time) in [
            (3, 112.0),
            (4, 112.5),
            (5, 112.0),
            (6, 112.0),
            (7, 112.0),
            (8, 112.0),
        ] {
            class_laps(&conn, vehicle, "Hypercar", Some("Medium"), &[(800.0, time)]);
        }
        let line = conditions(&conn).unwrap();
        assert!(
            line.ends_with(
                " | class now: Medium 7 | clean laps last 5 min: Medium 112.0 s (7 cars, 7 laps), \
                 us Medium 111.5 s (1 lap)"
            ),
            "{line}"
        );
        // One just in on wets, without a clean lap on them yet
        conn.execute(
            "UPDATE cars_now SET front_compound = 'Wet' WHERE vehicle_id = 8",
            [],
        )
        .unwrap();
        let line = conditions(&conn).unwrap();
        assert!(
            line.contains(
                " | class now: Medium 6, Wet 1 | clean laps last 5 min: Medium 112.0 s (7 cars, \
                 7 laps), "
            ),
            "{line}"
        );
    }

    #[test]
    fn conditions_line_gives_earlier_laps_at_similar_wetness() {
        let conn = conditions_db(1000.0, &RAINING);
        let earlier = |car: &str, compound: &str, wetness: f64, time: f64, green: bool| {
            conn.execute(
                "INSERT INTO earlier_laps (session_type, session_number, car, time_s, complete, \
                 green, pit, wetness_avg_pct, compound) VALUES ('practice', 1, ?, ?, 1, ?, ?, ?, ?)",
                params![car, time, green, !green, wetness, compound],
            )
            .unwrap();
        };
        // On wets at 35% against 40% now: 108.0 s over 6 laps
        for time in [107.0, 108.0, 109.0, 107.0, 108.0, 109.0] {
            earlier("Oreca 07", "Wet", 35.0, time, true);
        }
        // Not counted: a pit lap, another car's laps, and laps on the compound we're on now
        earlier("Oreca 07", "Wet", 35.0, 140.0, false);
        earlier("Ferrari 499P", "Wet", 40.0, 100.0, true);
        earlier("Oreca 07", "Medium", 40.0, 115.0, true);
        // Nor a compound with a single lap
        earlier("Oreca 07", "Inter", 40.0, 104.0, true);
        let line = conditions(&conn).unwrap();
        assert!(
            line.ends_with(" | earlier laps: us on Wet 108.0 s (6 laps, 35% wet)"),
            "{line}"
        );
        // At 70%, not similar
        conn.execute("UPDATE earlier_laps SET wetness_avg_pct = 70.0", [])
            .unwrap();
        let line = conditions(&conn).unwrap();
        assert!(!line.contains("earlier laps"), "{line}");
    }

    #[test]
    fn conditions_line_ignores_an_earlier_sessions_rows() {
        // An earlier session's wet track (ids 1 and 2), then this one's dry from id 3; the class
        // on two compounds, so a wet track lately would show the line
        let weather = [
            (0.0, Some(0.8), Some(0.5)),
            (50.0, Some(0.9), Some(0.5)),
            (100.0, Some(0.0), Some(0.0)),
            (300.0, Some(0.0), Some(0.0)),
        ];
        let conn = conditions_db(400.0, &weather);
        class_laps(&conn, 2, "Hypercar", Some("Wet"), &[]);
        assert_eq!(conditions_line(&conn, 3).unwrap(), None);
        assert!(conditions_line(&conn, 1).unwrap().is_some());
        // In a recording without epochs, the clock going back tells the sessions apart
        let weather = [
            (500.0, Some(0.8), Some(0.5)),
            (900.0, Some(0.9), Some(0.5)),
            (100.0, Some(0.0), Some(0.0)),
            (300.0, Some(0.0), Some(0.0)),
        ];
        let conn = conditions_db(400.0, &weather);
        class_laps(&conn, 2, "Hypercar", Some("Wet"), &[]);
        assert_eq!(conditions(&conn), None);
    }

    #[test]
    fn conditions_line_needs_weather_or_a_change() {
        // A simulator that reports neither rain nor wetness
        let conn = conditions_db(1000.0, &[(0.0, None, None), (800.0, None, None)]);
        class_laps(&conn, 1, "Hypercar", Some("Medium"), &[(800.0, 111.5)]);
        assert_eq!(conditions(&conn), None);
        // Nor with the class on two compounds: nothing says the track was wet
        class_laps(&conn, 2, "Hypercar", Some("Wet"), &[(800.0, 110.0)]);
        assert_eq!(conditions(&conn), None);
    }

    #[test]
    fn the_fallback_plans_on_its_cars_tank() {
        let mut earlier = practice_laps(3, 112.0, 2.9, 2.5);
        for lap in &mut earlier {
            lap.car = Some("Oreca 07".into());
            lap.tank_l = Some(90.0);
        }
        // Qualifying in another car, its tank not known on the last lap
        earlier.extend(
            practice_laps(3, 100.0, 2.0, 2.0)
                .into_iter()
                .map(|mut lap| {
                    lap.session_type = Some("qualifying".into());
                    lap.car = Some("Ferrari 499P".into());
                    lap.tank_l = (lap.lap.lap < 3).then_some(100.0);
                    lap
                }),
        );
        let tank = |car| fallback(&earlier, 1, None, Some(car)).unwrap().tank;
        assert_eq!(tank("Oreca 07"), Some(90.0));
        assert_eq!(tank("Ferrari 499P"), Some(100.0));
    }

    #[test]
    fn only_the_last_run_of_laps_is_earlier_in_this_session() {
        // Practice 1, qualifying with one green lap, and practice 1 given again
        let mut earlier = practice_laps(3, 112.0, 2.9, 2.5);
        let practice_only = practice_laps(3, 112.0, 2.9, 2.5);
        earlier.extend(practice_laps(1, 100.0, 2.0, 2.0).into_iter().map(|mut lap| {
            lap.session_type = Some("qualifying".into());
            lap.run = 2;
            lap
        }));
        let conn = Connection::open_in_memory().unwrap();
        let practice = columns(&conn, "'practice' AS session_type, 1 AS session_number");
        assert_eq!(
            fallback(&earlier, 2, Some(&practice), None).unwrap().label,
            "practice 1, 3 green laps"
        );
        // Qualifying without a complete lap: its epoch, the last carried over, ends practice 1 too
        let label = |last_run| {
            fallback(&practice_only, last_run, Some(&practice), None)
                .unwrap()
                .label
        };
        assert_eq!(label(2), "practice 1, 3 green laps");
        assert_eq!(label(1), "practice 1, earlier in this session, 3 green laps");

        // Practice 1 restarted: only the restarted run's laps, and they're of this session
        let mut restarted = practice_laps(3, 112.0, 2.9, 2.5);
        restarted.extend(practice_laps(2, 110.0, 2.8, 2.4).into_iter().map(|mut lap| {
            lap.run = 2;
            lap
        }));
        let restart = fallback(&restarted, 2, Some(&practice), None).unwrap();
        assert_eq!(restart.label, "practice 1, earlier in this session, 2 green laps");
        assert!(restart.laps.iter().all(|lap| lap.time == Some(110.0)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_without_laps_between_ends_the_earlier_one() {
        use bono_sim::sql::EpochReason;
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        // Qualifying without a complete lap, then practice 1 again
        next_epoch(&dir, i64::MAX - 1, EpochReason::Session, "qualifying");
        assert_eq!(complete_laps(&engineer).await, 0.0);
        next_epoch(&dir, i64::MAX, EpochReason::Session, "practice");
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, this_session, COUNT(*) FROM earlier_laps GROUP BY 1, 2",
            )
            .await,
            [["\"practice\"", "0", "3"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_given_again_isnt_the_earlier_one() {
        use bono_sim::sql::EpochReason;
        let (dir, engineer) = race();
        edit_recording(&dir, PRACTICE);
        assert_eq!(complete_laps(&engineer).await, 3.0);
        // A lap of qualifying, then practice 1 again
        next_epoch(&dir, i64::MAX - 1, EpochReason::Session, "qualifying");
        append(&dir, 110.0, 1, 10.0);
        assert_eq!(complete_laps(&engineer).await, 1.0);
        next_epoch(&dir, i64::MAX, EpochReason::Session, "practice");
        assert_eq!(
            query(
                &engineer,
                "SELECT session_type, this_session, COUNT(*) FROM earlier_laps GROUP BY 1, 2 \
                 ORDER BY MIN(rowid)",
            )
            .await,
            [["\"practice\"", "0", "3"], ["\"qualifying\"", "0", "1"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_phase_mid_race_plans_nothing() {
        let (dir, engineer) = race();
        drop(engineer);
        // Three laps done, and a formation lap given again (after a red flag, say)
        edit_recording(
            &dir,
            &format!("{EVENT} UPDATE session SET phase = 'formation_lap';"),
        );
        let engineer = reopen(&dir);
        assert_eq!(
            query(
                &engineer,
                "SELECT status, expected_laps, plan_source FROM sessions_now \
                 WHERE session_type = 'race'",
            )
            .await,
            [["\"current\"", "NULL", "NULL"]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_now_is_written_before_the_player_drives() {
        let (dir, engineer) = race();
        // Practice on a 90 L tank
        edit_recording(
            &dir,
            &format!(
                "{PRACTICE}
                INSERT INTO car_state (telemetry_id, vehicle_id, session_time, fuel_capacity)
                SELECT MIN(id), 1, MIN(session_time), 90.0 FROM telemetry WHERE is_player = 1;"
            ),
        );
        assert_eq!(complete_laps(&engineer).await, 3.0);

        // Qualifying under way, the player still in the garage: scored, but no telemetry
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::begin_epoch(&conn, i64::MAX, bono_sim::sql::EpochReason::Session).unwrap();
        conn.execute_batch(
            "INSERT INTO session (session_time, session_type, session_number, track, \
             track_length, phase) VALUES (10.0, 'qualifying', 1, 'Test Ring', 1000.0, 'green');
             INSERT INTO standings (vehicle_id, is_player, session_time, laps_completed, driver) \
             VALUES (1, 1, 10.0, 0, 'Ana Lopes');",
        )
        .unwrap();
        edit_recording(&dir, EVENT);
        // After the result's header: a note that the other tables are incomplete comes first
        let rows = query(
            &engineer,
            "SELECT session_type, status, expected_laps, tank_capacity_l, plan_source \
             FROM sessions_now ORDER BY rowid",
        )
        .await;
        assert_eq!(
            rows[1..],
            [
                ["\"practice\"", "\"done\"", "NULL", "NULL", "NULL"],
                ["\"qualifying\"", "\"current\"", "NULL", "NULL", "NULL"],
                [
                    "\"race\"",
                    "\"upcoming\"",
                    "60",
                    "90",
                    "\"practice 1, 3 green laps\""
                ],
            ]
        );
        let counts = query(
            &engineer,
            "SELECT (SELECT COUNT(*) FROM rules_now), (SELECT COUNT(*) FROM earlier_laps)",
        )
        .await;
        assert_eq!(counts[1..], [["1", "3"]]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forecast_now_is_written_before_the_player_drives() {
        let (dir, engineer) = race();
        // Qualifying under way, the player still in the garage: scored, but no telemetry
        let conn = super::super::tests::open_recording(dir.path());
        bono_sim::sql::begin_epoch(&conn, i64::MAX, bono_sim::sql::EpochReason::Session).unwrap();
        conn.execute_batch(
            "INSERT INTO session (session_time, session_type, session_end_time, phase) \
             VALUES (600.0, 'qualifying', 1200.0, 'green');
             INSERT INTO forecast (generation, session_time, session_type, session_fraction) \
             VALUES (1, 600.0, 'qualifying', 1.0), (1, 600.0, 'race', 0.5);",
        )
        .unwrap();
        // After the result's header: a note that the other tables are incomplete comes first
        let rows = query(
            &engineer,
            "SELECT session_type, is_current_session, minutes_from_now FROM forecast_now \
             ORDER BY rowid",
        )
        .await;
        assert_eq!(
            rows[1..],
            [["\"qualifying\"", "1", "10"], ["\"race\"", "0", "NULL"]]
        );
    }

    /// Throttled opponent wheels (absent on a lap's first/last row and on the latest telemetry row)
    /// still populate both `lap_wheel_stats` wear bounds and `wheels_now`.
    #[tokio::test(flavor = "multi_thread")]
    async fn throttled_opponent_wheels_still_populate_lap_wear_and_wheels_now() {
        let (dir, engineer) = race();
        drop(engineer);
        let conn = super::super::tests::open_recording(dir.path());
        let rival: i64 = conn
            .query_row(
                "SELECT vehicle_id FROM telemetry WHERE is_player = 0 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        // Keep only every 3rd telemetry row's wheels for the rival, and explicitly drop the
        // first/last row of each lap plus the newest row overall.
        conn.execute(
            "DELETE FROM telemetry_wheel WHERE telemetry_id IN (
                 SELECT id FROM telemetry WHERE vehicle_id = ?1 AND (
                     id IN (SELECT MIN(id) FROM telemetry WHERE vehicle_id = ?1 GROUP BY lap)
                     OR id IN (SELECT MAX(id) FROM telemetry WHERE vehicle_id = ?1 GROUP BY lap)
                     OR id = (SELECT MAX(id) FROM telemetry WHERE vehicle_id = ?1)
                     OR id % 3 != 0
                 )
             )",
            [rival],
        )
        .unwrap();
        drop(conn);
        let engineer = reopen(&dir);
        let now_rows = query(
            &engineer,
            &format!(
                "SELECT wheel_name, life_left_pct IS NOT NULL, stint_wear_pct_per_lap IS NOT NULL \
                 FROM wheels_now WHERE vehicle_id = {rival} ORDER BY wheel"
            ),
        )
        .await;
        assert_eq!(now_rows.len(), 4, "{now_rows:?}");
        for row in &now_rows {
            assert_eq!(&row[1..], ["1", "1"], "{row:?}");
        }
        let lap_rows = query(
            &engineer,
            &format!(
                "SELECT COUNT(*), COUNT(life_start_pct), COUNT(life_end_pct) \
                 FROM lap_wheel_stats WHERE vehicle_id = {rival}"
            ),
        )
        .await;
        assert_eq!(lap_rows.len(), 1);
        assert_ne!(lap_rows[0][0], "0");
        assert_eq!(lap_rows[0][1], lap_rows[0][0], "{lap_rows:?}");
        assert_eq!(lap_rows[0][2], lap_rows[0][0], "{lap_rows:?}");
    }

    #[test]
    fn multiclass_traffic_columns_handle_lmu_trail_rrre_fallback_pit_filter_and_crossings() {
        // 2000 m circuit with two corners (T1 at 500 m, T2 at 1500 m).
        // Car 1: LMP2 (50 m/s -> 40 s lap), player.
        // Car 2: GT3 (40 m/s -> 50 s lap), lapped by Car 1 on Lap 2 around T1 (min gap ~0.5 s).
        // Car 3: GT3 in pit lane (`in_pit = true`) right beside Car 1 -> ignored by Trail lookup.
        // Car 4: GT3 stopped/spun (`speed = 0`) -> trail cleared, leaves `traffic_class` NULL.
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let turn = |name: &str, apex: f64| Turn {
            label: name.into(),
            direction: None,
            scale: None,
            start: apex - 50.0,
            apex,
            end: apex + 50.0,
        };
        let layout = layout(vec![turn("T1", 500.0), turn("T2", 1500.0)], 2000.0, TRACK_DATA);
        let mut stream = Stream {
            layout: Some(layout),
            classes: HashMap::from([
                (1, "LMP2".into()),
                (2, "GT3".into()),
                (3, "GT3".into()),
                (4, "GT3".into()),
            ]),
            ..Stream::default()
        };

        // Helper: drive a 1-second-stepbed / 0.25-second-stepped telemetry sequence
        let mut samples = Vec::new();
        let mut id = 1i64;
        // Lap 1 (baseline to establish class paces: LMP2 40 s, GT3 50 s) + Lap 2 (LMP2 laps GT3)
        // LMP2: lap 1 [0..40], lap 2 [40..80], lap 3 starts at 80
        // GT3 #2: lap 1 [0..50] -> started lap 1 at 0 (< 40), finishes at 50? Wait: on lap 2 of LMP2
        // [40..80], let GT3 #2 run lap 1 [0..38]? No, start GT3 #2 at t=38 (lap 2: [38..88])!
        // Wait: give GT3 #2 lap 1 [-12..38] (50 s) and lap 2 [38..88] (50 s) — shift all times +20 s:
        // LMP2 #1: lap 1 [20..60] (40 s), lap 2 [60..100] (40 s), lap 3 starts 100
        // GT3  #2: lap 1 [8..58]  (50 s), lap 2 [58..108] (50 s), lap 3 starts 108
        // On LMP2 lap 2 [60..100], GT3 #2 is at d = 40*(t-58), LMP2 #1 is at d = 50*(t-60):
        // At t=68, LMP2 is at 400 m and GT3 #2 is at 400 m (overtakes right before T1 apex 500 m!).
        // At t=67, LMP2 is at 350 m, GT3 #2 is at 360 m (0.25 s ahead!).
        for step in 0..=440 {
            let t = 8.0 + step as f64 * 0.25;
            // Car 2 (GT3): lap 1 [8..58], lap 2 [58..108], lap 3 [108..]
            let gt3_lap = if t < 58.0 {
                (1, 8.0)
            } else if t < 108.0 {
                (2, 58.0)
            } else {
                (3, 108.0)
            };
            let gt3_d = ((t - gt3_lap.1) * 40.0).min(1999.0);
            samples.push(Sample {
                id,
                vehicle: 2,
                session_time: Some(t),
                lap: Some(gt3_lap.0),
                lap_start: Some(gt3_lap.1),
                lap_distance: Some(gt3_d),
                speed: Some(40.0),
                has_car_gap: true,
                ..Sample::default()
            });
            id += 1;

            // Car 3 (GT3 in pit lane) stays right ahead of Car 1 around T2 (1500 m) on lap 2,
            // moving at 20 m/s with `in_pit = true`: must never be matched as on-track traffic.
            if (60.0..=105.0).contains(&t) {
                samples.push(Sample {
                    id,
                    vehicle: 3,
                    session_time: Some(t),
                    lap: Some(2),
                    lap_start: Some(60.0),
                    lap_distance: Some((((t - 60.0) * 50.0) + 15.0).rem_euclid(2000.0)),
                    in_pit: true,
                    speed: Some(20.0),
                    has_car_gap: true,
                    ..Sample::default()
                });
                id += 1;
            }

            // Car 4 (GT3 stopped on track): speed = 0 clears its trail
            if (60.0..=105.0).contains(&t) {
                samples.push(Sample {
                    id,
                    vehicle: 4,
                    session_time: Some(t),
                    lap: Some(2),
                    lap_start: Some(60.0),
                    lap_distance: Some(1500.0),
                    speed: Some(0.0),
                    has_car_gap: true,
                    ..Sample::default()
                });
                id += 1;
            }

            // Car 1 (LMP2, player): lap 1 [20..60], lap 2 [60..100], lap 3 [100..104]
            if t >= 20.0 && t <= 104.0 {
                let lmp_lap = if t < 60.0 {
                    (1, 20.0)
                } else if t < 100.0 {
                    (2, 60.0)
                } else {
                    (3, 100.0)
                };
                let lmp_d = ((t - lmp_lap.1) * 50.0).min(1999.0);
                // LMU-style signed gap_to_car_ahead (car_ahead_id = None):
                // Around T1 on lap 2 (d in 100..450), gap to Car 2 closes from 1.5 s down to 0.25 s;
                // around T2 on lap 2 (d in 1400..1600), report 0.4 s gap to stopped Car 4 (no moving
                // trail matches, and Car 3 is in_pit -> traffic_class must stay NULL!).
                let raw_gap = if lmp_lap.0 == 2 && (100.0..=450.0).contains(&lmp_d) {
                    let ahead_m = gt3_d - lmp_d;
                    if ahead_m > 0.0 {
                        Some(ahead_m / 40.0)
                    } else {
                        None
                    }
                } else if lmp_lap.0 == 2 && (1450.0..=1550.0).contains(&lmp_d) {
                    Some(0.4)
                } else {
                    None
                };
                samples.push(Sample {
                    id,
                    vehicle: 1,
                    is_player: true,
                    session_time: Some(t),
                    lap: Some(lmp_lap.0),
                    lap_start: Some(lmp_lap.1),
                    lap_distance: Some(lmp_d),
                    speed: Some(50.0),
                    has_car_gap: true,
                    car_gap_ahead: raw_gap,
                    ..Sample::default()
                });
                id += 1;
            }
        }
        stream.apply_telemetry(&conn, &samples).unwrap();

        // T1 on Lap 2: matched Car 2's moving non-pit trail -> traffic_class = 'GT3'
        let (t1_min, t1_share, t1_class): (Option<f64>, Option<f64>, Option<String>) = conn
            .query_row(
                "SELECT min_gap_ahead_s, traffic_share, traffic_class FROM corner_passes \
                 WHERE vehicle_id = 1 AND lap = 2 AND turn_index = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(t1_min.is_some_and(|g| g < 0.5), "t1_min {t1_min:?}");
        assert!(t1_share.is_some_and(|s| s > 0.2), "t1_share {t1_share:?}");
        assert_eq!(t1_class.as_deref(), Some("GT3"));

        // T2 on Lap 2: Car 3 is in_pit, Car 4 is stopped -> traffic_class stays NULL
        let (t2_min, t2_class): (Option<f64>, Option<String>) = conn
            .query_row(
                "SELECT min_gap_ahead_s, traffic_class FROM corner_passes \
                 WHERE vehicle_id = 1 AND lap = 2 AND turn_index = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(t2_min, Some(0.4));
        assert_eq!(t2_class, None, "pit-lane and stopped cars must not match");

        // S/F crossings: Car 1 lapped 1 slower car on Lap 2; Car 2 was passed by 1 faster car on Lap 2
        let (lmp_slower, lmp_faster, lmp_same): (i64, i64, i64) = conn
            .query_row(
                "SELECT slower_cars_lapped, faster_cars_passed_by, same_class_close \
                 FROM lap_stats WHERE vehicle_id = 1 AND lap = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((lmp_slower, lmp_faster, lmp_same), (1, 0, 0));
        let (gt3_slower, gt3_faster): (i64, i64) = conn
            .query_row(
                "SELECT slower_cars_lapped, faster_cars_passed_by \
                 FROM lap_stats WHERE vehicle_id = 2 AND lap = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((gt3_slower, gt3_faster), (0, 1));
    }

    #[test]
    fn raceroom_trail_fallback_and_pit_lane_filter_populate_corner_and_lap_traffic() {
        // RaceRoom: `gap_to_car_ahead` is NULL (`has_car_gap = false`), `car_ahead_id = Some(2)`.
        // Car 2 runs 0.5 s ahead of Car 1 at 50 m/s around T1 (500 m); Car 1 enters pit lane for T2.
        let conn = Connection::open_in_memory().unwrap();
        bono_sim::sql::create_tables(&conn).unwrap();
        conn.execute_batch(TABLES).unwrap();
        let turn = |name: &str, apex: f64| Turn {
            label: name.into(),
            direction: None,
            scale: None,
            start: apex - 50.0,
            apex,
            end: apex + 50.0,
        };
        let layout = layout(vec![turn("T1", 500.0), turn("T2", 1500.0)], 2000.0, TRACK_DATA);
        let mut stream = Stream {
            layout: Some(layout),
            classes: HashMap::from([(1, "GT3".into()), (2, "GT3".into())]),
            ..Stream::default()
        };
        let mut samples = Vec::new();
        let mut id = 1i64;
        // Pre-roll Car 2 across d = 0 before Car 1 starts lap 1 at t = 1.0, keeping 0.5 s gap
        for step in 0..=174 {
            let t = step as f64 * 0.25;
            let raw2 = (t - 0.5) * 50.0;
            let d2 = raw2.rem_euclid(2000.0);
            let lap2 = (raw2 / 2000.0).floor() as i64 + 1;
            samples.push(Sample {
                id,
                vehicle: 2,
                session_time: Some(t),
                lap: Some(lap2),
                lap_start: Some((lap2 - 1) as f64 * 40.0 + 0.5),
                lap_distance: Some(d2),
                speed: Some(50.0),
                ..Sample::default()
            });
            id += 1;

            if t < 1.0 {
                continue;
            }
            let raw1 = (t - 1.0) * 50.0;
            let d1 = raw1.rem_euclid(2000.0);
            let lap1 = (raw1 / 2000.0).floor() as i64 + 1;
            let in_pit = lap1 == 1 && d1 >= 1000.0;
            samples.push(Sample {
                id,
                vehicle: 1,
                is_player: true,
                session_time: Some(t),
                lap: Some(lap1),
                lap_start: Some((lap1 - 1) as f64 * 40.0 + 1.0),
                lap_distance: Some(d1),
                in_pit,
                speed: Some(50.0),
                car_ahead_id: Some(2),
                ..Sample::default()
            });
            id += 1;
        }
        stream.apply_telemetry(&conn, &samples).unwrap();

        // T1 (non-pit): Trail fallback measures ~0.5 s gap, 100% traffic share, class = 'GT3'
        let (t1_min, t1_share, t1_class): (Option<f64>, Option<f64>, Option<String>) = conn
            .query_row(
                "SELECT min_gap_ahead_s, traffic_share, traffic_class FROM corner_passes \
                 WHERE vehicle_id = 1 AND lap = 1 AND turn_index = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(t1_min.is_some_and(|g| (g - 0.5).abs() < 0.15), "{t1_min:?}");
        assert_eq!(t1_share, Some(1.0));
        assert_eq!(t1_class.as_deref(), Some("GT3"));

        // T2 (all samples in pit lane): non-pit sample count is 0 -> traffic columns are NULL
        let (t2_min, t2_share, t2_class): (Option<f64>, Option<f64>, Option<String>) = conn
            .query_row(
                "SELECT min_gap_ahead_s, traffic_share, traffic_class FROM corner_passes \
                 WHERE vehicle_id = 1 AND lap = 1 AND turn_index = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((t2_min, t2_share, t2_class), (None, None, None));

        // Lap 1 rolls up the Trail fallback from non-pit T1 onto `lap_stats`
        let (lap_min, lap_share, same_close): (Option<f64>, Option<f64>, i64) = conn
            .query_row(
                "SELECT min_gap_ahead_s, close_ahead_share, same_class_close \
                 FROM lap_stats WHERE vehicle_id = 1 AND lap = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(lap_min.is_some_and(|g| (g - 0.5).abs() < 0.15), "{lap_min:?}");
        assert_eq!(lap_share, Some(1.0));
        assert_eq!(same_close, 1);
    }

    #[test]
    fn finish_waiting_preserves_detached_current_during_multiclass_reconcile() {
        // Slower car S finishes an earlier waiting lap while its new `current` lap (which started
        // before faster car F's lap `[102, 192]` and already reached `seen_at = 195`) is detached
        // from `cars[&S].current`. Reconciling overlapping laps must keep F's `slower_cars_lapped
        // == 1` instead of flickering it down to 0.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "CREATE TABLE car_state (id INTEGER PRIMARY KEY, telemetry_id INTEGER, \
                 vehicle_id INTEGER, last_impact_time REAL);
             CREATE TABLE telemetry_wheel (telemetry_id INTEGER, wheel INTEGER, tire_wear REAL, \
                 tire_surface_temperature_center REAL, tire_inner_temperature_center REAL, \
                 tire_carcass_temperature REAL, brake_temperature REAL, tire_pressure REAL, \
                 lateral_force REAL, longitudinal_force REAL, surface_type INTEGER, \
                 tire_flat INTEGER, wheel_detached INTEGER);
             CREATE TABLE telemetry (id INTEGER PRIMARY KEY, vehicle_id INTEGER, session_time REAL, \
                 lap_distance REAL, speed REAL, in_pit_lane INTEGER, fuel REAL, virtual_energy REAL);",
        )
        .unwrap();

        let mut stream = Stream::default();
        stream.classes.insert(1, "LMP2".into());
        stream.classes.insert(2, "GT3".into());

        let mut cars: BTreeMap<i64, Car> = BTreeMap::new();
        let make_lap = |lap: i64, start: f64, end: f64| Lap {
            lap,
            first_id: lap * 10,
            last_id: lap * 10 + 9,
            start: Some(start),
            end: Some(end),
            time: Some(end - start),
            complete: true,
            invalid: false,
            pit: false,
            refuelled: false,
            contact: false,
            green: true,
            impact: None,
            track_limit_steps: None,
            top_speed: None,
            fuel_start: None,
            fuel_end: None,
            fuel_used: None,
            energy_start: None,
            energy_end: None,
            energy_used: None,
            gap_ahead_end: None,
            gap_behind_end: None,
            min_gap_ahead: None,
            close_ahead_share: None,
            slower_cars_lapped: 0,
            faster_cars_passed_by: 0,
            same_class_close: false,
            corner_same_class_close: false,
            wear_start: [None; 4],
            wear_end: [None; 4],
            pit_span: None,
        };
        let mut lmp2 = Car::default();
        lmp2.finished.push(make_lap(1, 0.0, 90.0));
        let mut lmp2_lap2 = make_lap(2, 111.0, 201.0);
        lmp2_lap2.slower_cars_lapped = 1;
        lmp2.finished.push(lmp2_lap2);
        conn.execute(
            "INSERT INTO lap_stats (vehicle_id, lap, complete, green, slower_cars_lapped, \
             faster_cars_passed_by, same_class_close) VALUES (1, 2, 1, 1, 1, 0, 0)",
            [],
        )
        .unwrap();
        cars.insert(1, lmp2);

        let mut gt3 = Car::default();
        gt3.finished.push(make_lap(1, 0.0, 110.0));
        // GT3 Lap 2 is detached from `gt3.current` (which is None during `finish_waiting`)!
        let sample = Sample {
            id: 100,
            vehicle: 2,
            session_time: Some(205.0),
            lap: Some(2),
            lap_start: Some(110.0),
            lap_distance: Some(1700.0),
            ..Sample::default()
        };
        let mut gt3_lap2_detached = LapBuild::new(&sample, 2, None);
        gt3_lap2_detached.start = Some(110.0);
        gt3_lap2_detached.seen_at = Some(205.0);
        gt3_lap2_detached.length = Some(2000.0);
        cars.insert(2, gt3);

        let paces = class_paces(&cars, &stream.classes);
        reconcile_overlapping_laps(
            &conn,
            &mut cars,
            &stream.classes,
            &paces,
            2,
            0.0,
            110.0,
            Some((2, &gt3_lap2_detached)),
        )
        .unwrap();
        // LMP2 Lap 2 [111..201] is covered by GT3's detached Lap 2 [110..205+], so it must STAY 1
        assert_eq!(cars[&1].finished[1].slower_cars_lapped, 1);
        let db_slower: i64 = conn
            .query_row(
                "SELECT slower_cars_lapped FROM lap_stats WHERE vehicle_id = 1 AND lap = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(db_slower, 1);
    }

    #[test]
    fn wheel_rows_tolerates_older_schema() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE telemetry_wheel (
                telemetry_id INTEGER NOT NULL,
                wheel INTEGER NOT NULL,
                tire_wear REAL,
                tire_carcass_temperature REAL
            );
            INSERT INTO telemetry_wheel VALUES (10, 0, 0.92, 84.5);",
        )
        .unwrap();
        let rows = wheel_rows(&conn, 1, 20).unwrap();
        let fl = rows.get(&10).unwrap()[0];
        assert_eq!(fl.wear, Some(0.92));
        assert_eq!(fl.carcass, Some(84.5));
        assert_eq!(fl.grip_force, None);
    }

    /// Times the data thread's hot paths on a real recording (`BONO_BENCH_DB`).
    /// Set `BONO_BENCH_WINDOW` (default `100000`) to stream the last N telemetry rows of the
    /// active epoch, or `0` to stream the entire active epoch from its start.
    #[test]
    #[ignore = "benchmark on BONO_BENCH_DB, for release builds"]
    fn bench_derived_on_recording() {
        fn timed<T>(what: &str, run: impl FnOnce() -> T) -> T {
            let started = Instant::now();
            let result = run();
            println!("{what}: {:.2} ms", started.elapsed().as_secs_f64() * 1000.0);
            result
        }
        let path = PathBuf::from(std::env::var("BONO_BENCH_DB").expect("BONO_BENCH_DB isn't set"));
        let window: i64 = std::env::var("BONO_BENCH_WINDOW")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100_000);
        let shared = shared_for(path.clone());
        let mut data = Data {
            conn: timed("open", || open(&path).unwrap()),
            stream: Stream::default(),
            watch: Watch::default(),
            detached: false,
            feed: None,
        };

        let epoch = active_epoch(&data.conn).unwrap();
        let max_id = scalar::<i64>(&data.conn, "SELECT MAX(id) FROM telemetry", [])
            .unwrap()
            .unwrap_or(0);
        if window > 0 {
            // Measure session_start separately, then stream the last `window` rows of the epoch
            let _ = timed("session_start", || {
                session_start(&data.conn, epoch).unwrap()
            });
            let tail_start = (max_id - window).max(epoch.telemetry_from);
            data.stream.started = true;
            data.stream.epoch = epoch;
            data.stream.session_start = tail_start;
            data.stream.cursor = tail_start - 1;
            data.stream.session_cursor = epoch.session_from - 1;
            data.stream.standings_cursor = epoch.standings_from - 1;
            data.stream.weather = live_weather(&shared);
        }

        let started = Instant::now();
        let mut told = Instant::now();
        loop {
            data.stream.tick(&data.conn, &shared).unwrap();
            if !data.stream.behind {
                break;
            }
            if told.elapsed() > Duration::from_secs(15) {
                told = Instant::now();
                println!(
                    "  row {} / {} after {:.0} s",
                    data.stream.cursor,
                    max_id,
                    started.elapsed().as_secs_f64()
                );
            }
        }
        println!(
            "catch_up (window={window}): {:.2} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );

        data.stream.session_start = epoch.telemetry_from;
        let track = timed("Job::Track, first", || {
            track_json(&data.conn, &shared, &data.stream).unwrap()
        });
        let _ = timed("Job::Track, again", || {
            track_json(&data.conn, &shared, &data.stream).unwrap()
        });
        let refresh = |data: &mut Data| data.stream.refresh_now(&data.conn, &shared).unwrap();
        timed("refresh_now, first", || refresh(&mut data));
        timed("refresh_now, again", || refresh(&mut data));
        let query = "SELECT turn_index, turn_name, COUNT(*) AS n, ROUND(AVG(total_s), 3) AS avg_s \
                     FROM corner_passes GROUP BY turn_index, turn_name ORDER BY turn_index";
        let sql_out = timed("Job::Sql (fresh)", || {
            data.sql(&shared, query, None, || false).unwrap()
        });
        data.stream.refreshed_at = None;
        let _ = timed("Job::Sql (stale)", || {
            data.sql(&shared, query, None, || false).unwrap()
        });
        let _ = timed("Job::AnalystSql", || {
            data.analyst_sql(&shared, query, 50, || false).unwrap()
        });
        let _ = timed("refresh_now after AnalystSql", || refresh(&mut data));

        // On its own connection, as from the pool
        let quick = bono_sim::recorder::open_read_only(&path).unwrap();
        quick.busy_timeout(Duration::from_secs(1)).unwrap();
        quick
            .execute_batch("PRAGMA cache_size = -16384; PRAGMA temp_store = MEMORY;")
            .unwrap();
        for what in ["quick, first", "quick, again"] {
            timed(what, || {
                let _snap = quick.unchecked_transaction().unwrap();
                let mut out = String::new();
                let epoch = active_epoch(&quick).unwrap();
                match player_telemetry(&quick, epoch).unwrap() {
                    Some(row_) => {
                        cmd_quick(&Ctx::from_player(&quick, &shared, epoch, row_).unwrap(), &mut out)
                            .unwrap();
                    }
                    None => {
                        if cmd_quick_off_track_in(&quick, &shared, epoch, &mut out)
                            .unwrap()
                            .is_none()
                        {
                            cmd_quick(&Ctx::new(&quick, &shared).unwrap(), &mut out).unwrap();
                        }
                    }
                }
            });
        }

        let cars = data.stream.cars.len();
        let finished_laps: usize = data.stream.cars.values().map(|c| c.finished.len()).sum();
        let passes: i64 = data
            .conn
            .query_row("SELECT COUNT(*) FROM corner_passes", [], |r| r.get(0))
            .unwrap();
        println!(
            "stats: max_id={max_id} cars={cars} finished_laps={finished_laps} corner_passes={passes} track_len={} sql_len={}",
            track.len(),
            sql_out.len()
        );
    }
}
