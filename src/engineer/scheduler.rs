//! When the engineer speaks (`ENGINEER_V2_PROACTIVE.md` §3–4): the player's quiet windows on
//! track, read from their latest clean lap, and the track now, published by the data thread every
//! 100 ms for the engineer to time its calls by.

use crate::engineer::analyst::brief::BriefCheckState;

/// Seconds kept clear before each braking point: the pilot's headspace before the board
pub const BRAKE_BUFFER_S: f64 = 1.5;
/// Brake pedal that counts as braking
const BRAKE_ON: f64 = 0.10;
/// Throttle that counts as back on after a corner
const THROTTLE_ON: f64 = 0.90;
/// m/s above a corner's slowest speed that count as accelerating out of it: on a wet lap the
/// throttle can stay short of `THROTTLE_ON` all the way down the straight
const SPEED_RISE: f64 = 3.0;
/// Metres between the points kept of a quiet stretch
const STEP_M: f64 = 30.0;
/// Where pit entry is taken to be, as a fraction of the lap, when nothing says
const PIT_ENTRY_DEFAULT: f64 = 0.90;

/// Pit entry (m): `known` (the track description's, or where the player was seen entering), else
/// the conservative end of the lap
pub fn pit_entry_m(length: f64, known: Option<f64>) -> f64 {
    known.unwrap_or(length * PIT_ENTRY_DEFAULT)
}

/// The quiet stretches of the player's lap: from where they're back on the power out of a corner
/// to where they brake for the next
#[derive(Clone, Debug, PartialEq)]
pub struct TrackWindows {
    length: f64,
    stretches: Vec<Stretch>,
    /// The index of the longest stretch, if there's one
    longest: Option<usize>,
}

/// One quiet stretch: (distance, driven seconds) at points along it, the distance going past the
/// lap's length when it runs across the line. It ends at the next braking point.
#[derive(Clone, Debug, PartialEq)]
struct Stretch {
    points: Vec<(f64, f64)>,
}

impl Stretch {
    fn start(&self) -> (f64, f64) {
        self.points[0]
    }

    fn end(&self) -> (f64, f64) {
        *self.points.last().unwrap()
    }

    fn duration(&self) -> f64 {
        self.end().1 - self.start().1
    }

    /// Driven seconds at `d`, which must be on the stretch
    fn time_at(&self, d: f64) -> f64 {
        let i = self.points.partition_point(|(x, _)| *x < d).max(1);
        let ((d0, t0), (d1, t1)) = (self.points[i - 1], self.points[i]);
        match d1 > d0 {
            true => t0 + (t1 - t0) * (d - d0) / (d1 - d0),
            false => t0,
        }
    }
}

/// Where the car is among the quiet windows
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowSample {
    /// Driven seconds to the next braking point less [`BRAKE_BUFFER_S`]: none in a busy zone or
    /// past the buffer
    pub time_to_next_brake_s: Option<f64>,
    /// The longest usable quiet stretch on the lap (s)
    pub max_quiet_window_s: f64,
    /// In the opening part of the lap's longest stretch: where a call longer than every stretch
    /// starts
    pub at_longest_window_entry: bool,
}

impl TrackWindows {
    /// The quiet windows of one lap of `length` m: its points' distances `d` (from 0, rising),
    /// session times `t`, pedals and speeds, with its braking zones as `(braking point, apex)`
    /// sorted by braking point. None for a lap that can't give any.
    pub fn from_trace(
        length: f64,
        d: &[f64],
        t: &[f64],
        brake: &[Option<f64>],
        throttle: &[Option<f64>],
        v: &[Option<f64>],
        braking_zones: &[(f64, f64)],
    ) -> Option<Self> {
        let n = d.len();
        if n < 2 || [t.len(), brake.len(), throttle.len(), v.len()] != [n; 4] || length <= 0.0 {
            return None;
        }
        let lap_time = t[n - 1] - t[0];
        if braking_zones.is_empty() || lap_time <= 0.0 {
            return None;
        }
        // Seconds from the lap's start to `x` m, past the line into the next lap for `x` > length
        let time_at = |x: f64| {
            let (lap, x) = match x > length {
                true => (lap_time, (x - length).min(length)),
                false => (0.0, x.max(0.0)),
            };
            let i = d.partition_point(|d| *d < x).clamp(1, n - 1);
            let (d0, d1) = (d[i - 1], d[i]);
            let part = if d1 > d0 {
                ((x - d0) / (d1 - d0)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            lap + t[i - 1] + (t[i] - t[i - 1]) * part - t[0]
        };
        // The lap's points from `from` to `to` m, round the line once
        let along = |from: f64, to: f64| {
            let first = d.partition_point(|d| *d < from);
            (first..n)
                .map(|i| (i, d[i]))
                .chain((0..n).map(|i| (i, d[i] + length)))
                .take_while(move |(_, x)| *x < to)
        };

        let mut stretches = Vec::new();
        for (k, &(start, apex)) in braking_zones.iter().enumerate() {
            let next = match braking_zones.get(k + 1) {
                Some(&(next, _)) => next,
                None => braking_zones[0].0 + length,
            };
            // Back on the power, or speeding up on a part throttle, off the brakes: never past the
            // next braking point
            let mut slowest = f64::INFINITY;
            let exit = along(apex.max(start), next)
                .find(|&(i, _)| {
                    let speed = v[i].unwrap_or(f64::NAN);
                    slowest = slowest.min(speed);
                    brake[i].unwrap_or(0.0) < BRAKE_ON
                        && (throttle[i].unwrap_or(0.0) >= THROTTLE_ON
                            || speed >= slowest + SPEED_RISE)
                })
                .map_or(next, |(_, x)| x);
            // Too short to say anything in: one busy zone with the next (a chicane)
            if time_at(next) - time_at(exit) < BRAKE_BUFFER_S {
                continue;
            }
            // Starting past the line: counted from it
            let shift = if exit >= length { length } else { 0.0 };
            let mut points = Vec::new();
            let mut x = exit;
            while x < next {
                points.push((x - shift, time_at(x)));
                x += STEP_M;
            }
            points.push((next - shift, time_at(next)));
            stretches.push(Stretch { points });
        }
        let longest = (0..stretches.len())
            .max_by(|&a, &b| stretches[a].duration().total_cmp(&stretches[b].duration()));
        Some(Self {
            length,
            stretches,
            longest,
        })
    }

    /// The windows at `lap_distance_m`
    pub fn query(&self, lap_distance_m: f64) -> WindowSample {
        let max_quiet_window_s = self.longest.map_or(0.0, |k| {
            (self.stretches[k].duration() - BRAKE_BUFFER_S).max(0.0)
        });
        let mut sample = WindowSample {
            time_to_next_brake_s: None,
            max_quiet_window_s,
            at_longest_window_entry: false,
        };
        let x = lap_distance_m.rem_euclid(self.length);
        for (k, stretch) in self.stretches.iter().enumerate() {
            // On it this lap, or on the part of it past the line
            let Some(x) = [x, x + self.length]
                .into_iter()
                .find(|x| (stretch.start().0..=stretch.end().0).contains(x))
            else {
                continue;
            };
            let now = stretch.time_at(x);
            let left = stretch.end().1 - now - BRAKE_BUFFER_S;
            sample.time_to_next_brake_s = (left > 0.0).then_some(left);
            let entry = BRAKE_BUFFER_S.min(stretch.duration() * 0.25);
            sample.at_longest_window_entry =
                self.longest == Some(k) && now - stretch.start().1 <= entry;
            break;
        }
        sample
    }
}

/// The track now, for the scheduler: what the data thread last read of the player's car, with
/// their quiet windows there
#[derive(Clone, Debug, PartialEq)]
pub struct TrackNow {
    pub epoch: i64,
    pub session_time_s: f64,
    pub lap: u32,
    pub lap_distance_m: f64,
    pub track_length_m: f64,
    pub braking: bool,
    pub in_pit_lane: bool,
    pub under_fcy: bool,
    pub pit_stops: u32,
    pub wetness_step: u8,
    pub rain_level: u8,
    /// True once `TrackWindows` has been built from a completed lap on this track
    pub has_windows: bool,
    /// Driven seconds from current `lap_distance_m` to `(next_brake_start - BRAKE_BUFFER_S)`,
    /// or `None` when inside a busy zone, past the buffer, or `!has_windows`.
    pub time_to_next_brake_s: Option<f64>,
    /// Longest usable quiet stretch on the lap (s), 0.0 when `!has_windows`
    pub max_quiet_window_s: f64,
    /// True when the car is in the opening portion of the lap's longest quiet stretch
    /// (for calls longer than `max_quiet_window_s`)
    pub at_longest_window_entry: bool,
    /// Lap distance (m) of pit entry for `PitEntryThisLap`
    pub pit_entry_m: Option<f64>,
}

impl TrackNow {
    /// The parts of the race a call's invalidation tags are checked against
    pub fn check_state(&self) -> BriefCheckState {
        BriefCheckState {
            lap: self.lap,
            under_fcy: self.under_fcy,
            pit_stops: self.pit_stops,
            wetness_step: self.wetness_step,
            rain_level: self.rain_level,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lap driven every `step` m at `speed(d)` m/s with `brake(d)` and `throttle(d)`: its
    /// points' distances, session times (from 1000 s), pedals and speeds
    struct Lap {
        length: f64,
        d: Vec<f64>,
        t: Vec<f64>,
        brake: Vec<Option<f64>>,
        throttle: Vec<Option<f64>>,
        v: Vec<Option<f64>>,
    }

    fn drive(
        length: f64,
        speed: impl Fn(f64) -> f64,
        brake: impl Fn(f64) -> f64,
        throttle: impl Fn(f64) -> f64,
    ) -> Lap {
        let step = 5.0;
        let mut lap = Lap {
            length,
            d: Vec::new(),
            t: Vec::new(),
            brake: Vec::new(),
            throttle: Vec::new(),
            v: Vec::new(),
        };
        let mut t = 1000.0;
        let mut d = 0.0;
        while d <= length {
            if d > 0.0 {
                // The mean of the speeds at either end of the step
                t += step / ((speed(d - step) + speed(d)) / 2.0);
            }
            lap.d.push(d);
            lap.t.push(t);
            lap.brake.push(Some(brake(d)));
            lap.throttle.push(Some(throttle(d)));
            lap.v.push(Some(speed(d)));
            d += step;
        }
        lap
    }

    impl Lap {
        fn windows(&self, zones: &[(f64, f64)]) -> TrackWindows {
            TrackWindows::from_trace(
                self.length,
                &self.d,
                &self.t,
                &self.brake,
                &self.throttle,
                &self.v,
                zones,
            )
            .unwrap()
        }

        /// Session time at `x` m, read off the points
        fn time_at(&self, x: f64) -> f64 {
            let i = self.d.partition_point(|d| *d < x);
            let (d0, d1) = (self.d[i - 1], self.d[i]);
            self.t[i - 1] + (self.t[i] - self.t[i - 1]) * (x - d0) / (d1 - d0)
        }
    }

    /// From `a` m/s at `from` m to `b` at `to`, in a straight line
    fn ramp(d: f64, (from, a): (f64, f64), (to, b): (f64, f64)) -> f64 {
        a + (b - a) * (d - from) / (to - from)
    }

    fn within(range: std::ops::Range<f64>, d: f64) -> f64 {
        if range.contains(&d) { 1.0 } else { 0.0 }
    }

    fn close(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{actual} isn't {expected} (±{tolerance})"
        );
    }

    #[test]
    fn track_windows_computes_driven_time_minus_buffer_on_straight() {
        // Slow out of turn 1 at 1000 m, flat out by 2000 m, turn 2 at 3100 m
        let speed = |d: f64| match d {
            d if d < 900.0 => 80.0,
            d if d < 1000.0 => ramp(d, (900.0, 80.0), (1000.0, 20.0)),
            d if d < 2000.0 => ramp(d, (1000.0, 20.0), (2000.0, 80.0)),
            d if d < 3000.0 => 80.0,
            d if d < 3100.0 => ramp(d, (3000.0, 80.0), (3100.0, 30.0)),
            d if d < 3500.0 => ramp(d, (3100.0, 30.0), (3500.0, 80.0)),
            _ => 80.0,
        };
        let brake = |d| within(900.0..1000.0, d) + within(3000.0..3100.0, d);
        let lap = drive(4000.0, speed, brake, |d| 1.0 - brake(d));
        let windows = lap.windows(&[(900.0, 1000.0), (3000.0, 3100.0)]);

        let left = windows.query(1100.0).time_to_next_brake_s.unwrap();
        close(left, lap.time_at(3000.0) - lap.time_at(1100.0) - 1.5, 0.05);
        // Not the distance at the speed it's doing now, slow out of the corner
        let naive = (3000.0 - 1100.0) / speed(1100.0) - 1.5;
        assert!(left < naive - 10.0, "{left} vs {naive}");

        // Braking, or within the buffer of the next braking point: nothing
        assert_eq!(windows.query(950.0).time_to_next_brake_s, None);
        assert_eq!(windows.query(2950.0).time_to_next_brake_s, None);
    }

    #[test]
    fn track_windows_wraps_main_straight_across_start_finish_line() {
        // The final turn's exit at 4700 m, T1's braking point at 700 m: 1000 m at 50 m/s
        let brake = |d| within(700.0..800.0, d) + within(4500.0..4600.0, d);
        let lift = |d| within(700.0..850.0, d) + within(4500.0..4700.0, d);
        let lap = drive(5000.0, |_| 50.0, brake, |d| 1.0 - lift(d));
        let windows = lap.windows(&[(700.0, 800.0), (4500.0, 4600.0)]);

        // From 4800 m over the line to 700 m: 900 m, 18 s
        close(
            windows.query(4800.0).time_to_next_brake_s.unwrap(),
            16.5,
            0.05,
        );
        // And on the part past the line
        close(
            windows.query(100.0).time_to_next_brake_s.unwrap(),
            10.5,
            0.05,
        );
        // The back straight, 850 -> 4500 m, is the longest: 73 s
        close(windows.query(4800.0).max_quiet_window_s, 71.5, 0.05);
    }

    #[test]
    fn track_windows_handles_wet_partial_throttle_without_collapsing_lap() {
        // A wet lap: never more than 75% throttle, the car speeding up out of each corner
        let speed = |d: f64| match d {
            d if d < 1000.0 => 60.0,
            d if d < 1100.0 => ramp(d, (1000.0, 60.0), (1100.0, 25.0)),
            d if d < 1600.0 => ramp(d, (1100.0, 25.0), (1600.0, 60.0)),
            d if d < 2500.0 => 60.0,
            d if d < 2600.0 => ramp(d, (2500.0, 60.0), (2600.0, 25.0)),
            _ => ramp(d, (2600.0, 25.0), (3000.0, 60.0)),
        };
        let brake = |d| within(1000.0..1100.0, d) + within(2500.0..2600.0, d);
        let lap = drive(3000.0, speed, brake, |d| 0.75 * (1.0 - brake(d)));
        let windows = lap.windows(&[(1000.0, 1100.0), (2500.0, 2600.0)]);

        // Quiet soon after the apex, not only at the next braking point
        let left = windows.query(1250.0).time_to_next_brake_s.unwrap();
        close(left, lap.time_at(2500.0) - lap.time_at(1250.0) - 1.5, 0.05);
        assert!(windows.query(1250.0).max_quiet_window_s > 15.0);
    }

    #[test]
    fn track_windows_merges_tight_chicane_and_flags_longest_window_entry() {
        // A chicane at 1000 m and 1100 m, 1 s apart at 50 m/s, and a turn at 2500 m
        let brake =
            |d| within(1000.0..1050.0, d) + within(1100.0..1150.0, d) + within(2500.0..2550.0, d);
        let lap = drive(4000.0, |_| 50.0, brake, |d| 1.0 - brake(d));
        let windows = lap.windows(&[(1000.0, 1050.0), (1100.0, 1150.0), (2500.0, 2550.0)]);

        let between = windows.query(1075.0);
        assert_eq!(between.time_to_next_brake_s, None);
        assert!(!between.at_longest_window_entry);
        // The longest: 2550 m over the line to 1000 m, 49 s
        close(between.max_quiet_window_s, 47.5, 0.05);
        assert!(windows.query(2560.0).at_longest_window_entry);
        assert!(!windows.query(3500.0).at_longest_window_entry);
        // On the other stretch, 1150 -> 2500 m
        let other = windows.query(1160.0);
        assert!(other.time_to_next_brake_s.is_some());
        assert!(!other.at_longest_window_entry);
    }

    #[test]
    fn track_windows_pit_entry_defaults_to_90_percent_when_missing() {
        assert_eq!(pit_entry_m(5000.0, None), 4500.0);
        assert_eq!(pit_entry_m(5000.0, Some(4600.0)), 4600.0);
    }

    #[test]
    fn track_now_checks_its_race_state() {
        let now = TrackNow {
            epoch: 3,
            session_time_s: 600.0,
            lap: 7,
            lap_distance_m: 1200.0,
            track_length_m: 5000.0,
            braking: false,
            in_pit_lane: false,
            under_fcy: true,
            pit_stops: 1,
            wetness_step: 2,
            rain_level: 1,
            has_windows: true,
            time_to_next_brake_s: Some(4.0),
            max_quiet_window_s: 12.0,
            at_longest_window_entry: false,
            pit_entry_m: Some(4600.0),
        };
        assert_eq!(
            now.check_state(),
            BriefCheckState {
                lap: 7,
                under_fcy: true,
                pit_stops: 1,
                wetness_step: 2,
                rain_level: 1,
            }
        );
    }
}
