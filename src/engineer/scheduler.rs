//! When the engineer speaks (`ENGINEER_V2_PROACTIVE.md` §3–4): the player's quiet windows on
//! track, read from their latest clean lap, and the track now, published by the data thread every
//! 100 ms for the engineer to time its calls by.

use crate::engineer::{
    analyst::brief::BriefCheckState,
    commentary::QueuedCommentary,
    proactive::{CallDeadline, CallOutcome, CallPriority, CallStatus, MAX_CALL_AGE_S, QueuedCall},
    tool::call_boxes_now,
};
use std::time::Instant;

/// The oldest a commentary remark may be when it's said (s): what it's about is past by then. The
/// straights that fit one of the length Easy is told (some 7 s) can be 40 s apart on a twisty lap.
const MAX_COMMENTARY_AGE_S: f64 = 45.0;
/// The same for a warning (fuel, tyres, track limits), as true a lap later: about a lap, so it gets
/// the longest straight whatever its length. No more than the commentary waits for an outcome
/// (`CommentaryThresholds::outcome_within_s`), or a newer remark would replace it.
const MAX_WARNING_AGE_S: f64 = 90.0;
/// Seconds kept clear before each braking point: the pilot's headspace before the board
pub const BRAKE_BUFFER_S: f64 = 1.5;
/// Speed below which the car counts as stopped (m/s), free to talk to even inside a braking zone
pub const STOPPED_SPEED_MPS: f64 = 1.0;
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
    pub stopped: bool,
    pub in_pit_lane: bool,
    /// On a flying lap in qualifying: nothing that can wait disturbs it
    pub in_quali_hot_lap: bool,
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
    /// Whether the car is at pit entry or past it on this lap, where that's known
    pub fn past_pit_entry(&self) -> bool {
        (self.pit_entry_m).is_some_and(|entry| self.lap_distance_m >= entry)
    }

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

// --------------------------------------------------------------------------- the speech scheduler

/// Speech synthesized and ready to play, and how long it speaks for
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyAudio<P> {
    pub payload: P,
    pub duration_s: f64,
}

/// What the engineer knows this frame, for the scheduler
#[derive(Clone, Copy, Debug)]
pub struct SchedulerContext<'a> {
    pub now_wall: Instant,
    /// None off track (garage, menus) or without live telemetry: nothing to wait for
    pub track: Option<&'a TrackNow>,
    /// The strategy engine's leading call (`call_text`), if it has one
    pub strategy_top_move: Option<&'a str>,
    /// The spotter is speaking or has a call queued
    pub spotter_busy: bool,
    /// The pilot is talking, or the talk beep is playing
    pub held: bool,
    /// The engineer has speech on the line or coming in
    pub line_busy: bool,
    /// What's on the line is a pilot turn waiting silently on its answer: a complete call can
    /// slide in ahead of it (`Engineer::fill_gap`)
    pub can_fill_gap: bool,
    /// A pilot turn is being answered
    pub turn_active: bool,
    /// The recording crossed into another epoch (a session, the clock going back, a replay)
    pub epoch_crossed: bool,
    /// The leader has finished: the race analyst's calls are over
    pub race_over: bool,
    /// Session time when the player's car last developed a flat/detached tyre, detached parts, or
    /// an overheating engine: commentary raised before it is stale
    pub car_trouble_since_s: Option<f64>,
    /// Session time of the player's latest impact: the commentary written before it is stale
    pub last_impact_s: Option<f64>,
    /// The player has finished: so is the commentary, but for what it says about that
    pub player_finished: bool,
    /// The player's place in class: a remark about a pass or a battle is untrue in another
    pub class_position: Option<i64>,
    /// Session time of the pilot's latest question in this session: a normal proactive call
    /// written before it is stale (see [`asked_since`])
    pub pilot_asked_s: Option<f64>,
}

/// Speech the scheduler lets go onto the line
#[derive(Debug, PartialEq)]
pub enum Release<S, P> {
    /// `enqueued`: when the call reached the scheduler, for its wall-clock age. `urgent_gap`: an
    /// urgent call going into a pilot turn's silent gap.
    Proactive {
        call: QueuedCall,
        enqueued: Instant,
        audio: P,
        urgent_gap: bool,
    },
    Scheduled {
        answer: S,
        audio: P,
    },
    Commentary {
        remark: QueuedCommentary,
        enqueued: Instant,
        audio: P,
    },
}

/// What a step let go and what it dropped
#[derive(Debug, PartialEq)]
pub struct StepOutput<S, P> {
    pub release: Option<Release<S, P>>,
    pub proactive_dropped: Vec<CallOutcome>,
    pub scheduled_dropped: Vec<S>,
    /// The moment of the commentary remark dropped
    pub commentary_dropped: Option<u64>,
}

/// Whether `call`, waiting since `enqueued_wall`, is no longer worth saying: past its deadline,
/// a tag of it fired, the strategy engine no longer leads with the move it follows, too old, or
/// the session it was for is over. Without `track`, only what doesn't need it is checked.
pub fn is_proactive_stale(
    call: &QueuedCall,
    enqueued_wall: Instant,
    track: Option<&TrackNow>,
    strategy_top_move: Option<&str>,
    now_wall: Instant,
    epoch_crossed: bool,
    race_over: bool,
) -> bool {
    // Wall-clock too, for a sim paused with its clock frozen
    let too_old = now_wall
        .saturating_duration_since(enqueued_wall)
        .as_secs_f64()
        >= MAX_CALL_AGE_S;
    let flipped_back = call
        .strategy_move_id
        .as_deref()
        .zip(strategy_top_move)
        .is_some_and(|(followed, top)| {
            followed != top && !(call_boxes_now(followed) && call_boxes_now(top))
        });
    if epoch_crossed || race_over || too_old || flipped_back {
        return true;
    }
    let Some(now) = track else {
        return false;
    };
    let base = &call.baseline;
    let past_deadline = match call.candidate.deadline {
        CallDeadline::PitEntryThisLap => {
            now.lap > base.lap
                || now.in_pit_lane
                || (now.lap == base.lap && now.past_pit_entry())
        }
        CallDeadline::EndOfLap => now.lap > base.lap,
        CallDeadline::AfterLaps(laps) => now.lap >= base.lap + laps,
        CallDeadline::AfterSeconds(s) => now.session_time_s >= call.baseline_session_time_s + s,
    };
    let state = now.check_state();
    now.epoch != call.epoch
        || past_deadline
        || now.session_time_s >= call.baseline_session_time_s + MAX_CALL_AGE_S
        || (call.candidate.invalidate_when.iter()).any(|tag| tag.fired(base, &state))
}

/// Whether the pilot asked the engineer something after the normal `call` was written: the
/// engineer answered from fresher data, and the call, written without knowing what it said, would
/// only repeat or contradict it. An urgent call, for the pilot to act on this lap, still stands.
pub fn asked_since(call: &QueuedCall, pilot_asked_s: Option<f64>) -> bool {
    call.candidate.priority == CallPriority::Normal
        && pilot_asked_s.is_some_and(|asked| asked > call.baseline_session_time_s)
}

/// What [`is_commentary_stale`] checks a commentary remark against
#[derive(Clone, Copy, Debug)]
pub struct CommentaryCheck<'a> {
    pub now_wall: Instant,
    pub track: Option<&'a TrackNow>,
    pub epoch_crossed: bool,
    pub car_trouble_since_s: Option<f64>,
    pub last_impact_s: Option<f64>,
    pub player_finished: bool,
    pub class_position: Option<i64>,
}

impl<'a> SchedulerContext<'a> {
    fn commentary_check(&self) -> CommentaryCheck<'a> {
        CommentaryCheck {
            now_wall: self.now_wall,
            track: self.track,
            epoch_crossed: self.epoch_crossed,
            car_trouble_since_s: self.car_trouble_since_s,
            last_impact_s: self.last_impact_s,
            player_finished: self.player_finished,
            class_position: self.class_position,
        }
    }
}

/// Whether the commentary `remark`, waiting since `enqueued_wall`, is no longer worth saying: too
/// old, the player in another place than the one it's about, the car in trouble or hit since it was
/// written, or its session or the player's part in it is over
pub fn is_commentary_stale(
    remark: &QueuedCommentary,
    enqueued_wall: Instant,
    check: &CommentaryCheck<'_>,
) -> bool {
    let max_age_s = match remark.warning {
        true => MAX_WARNING_AGE_S,
        false => MAX_COMMENTARY_AGE_S,
    };
    // Wall-clock too, for a sim paused with its clock frozen
    let waited = check.now_wall.saturating_duration_since(enqueued_wall);
    let elsewhere = check.track.is_some_and(|track| {
        track.epoch != remark.epoch
            || track.session_time_s >= remark.baseline_session_time_s + max_age_s
    });
    let moved = (remark.place.zip(check.class_position)).is_some_and(|(about, now)| about != now);
    let troubled = [check.car_trouble_since_s, check.last_impact_s]
        .into_iter()
        .flatten()
        .any(|at| at > remark.baseline_session_time_s);
    check.epoch_crossed
        || elsewhere
        || moved
        || waited.as_secs_f64() >= max_age_s
        || (!remark.allow_after_finish && (check.player_finished || troubled))
}

/// Whether speech of `duration_s` can start now without running into a braking zone
fn fits(track: Option<&TrackNow>, duration_s: f64) -> bool {
    let Some(track) = track else {
        return true;
    };
    // No racing braking zones under caution, in the pit lane, or while stopped; before any lap's
    // windows, only braking itself is known
    track.under_fcy
        || track.in_pit_lane
        || track.stopped
        || (!track.has_windows && !track.braking)
        || track.time_to_next_brake_s.is_some_and(|left| left >= duration_s)
        // Longer than every stretch of the lap: at the start of the longest
        || (track.has_windows
            && duration_s > track.max_quiet_window_s
            && track.at_longest_window_entry)
}

/// The proactive call waiting
struct ParkedCall<P> {
    call: QueuedCall,
    enqueued: Instant,
    audio: Option<ReadyAudio<P>>,
}

/// A pilot's scheduled turn waiting
struct ParkedAnswer<S, P> {
    id: u64,
    answer: S,
    audio: Option<ReadyAudio<P>>,
}

/// The commentary remark waiting
struct ParkedCommentary<P> {
    remark: QueuedCommentary,
    enqueued: Instant,
    audio: Option<ReadyAudio<P>>,
}

/// Holds the engineer's unprompted speech (a proactive call, the pilot's scheduled turns, the
/// commentary) until it can be said: after the spotter and the pilot, and for all but urgent calls
/// on a straight long enough for it. Pure: the engineer synthesizes, plays and reports.
pub struct SpeechScheduler<S, P> {
    /// One at a time: a newer call replaces it
    proactive: Option<ParkedCall<P>>,
    /// Oldest first
    scheduled: Vec<ParkedAnswer<S, P>>,
    /// One at a time, after everything else: a newer remark replaces it
    commentary: Option<ParkedCommentary<P>>,
}

impl<S, P> Default for SpeechScheduler<S, P> {
    fn default() -> Self {
        Self {
            proactive: None,
            scheduled: Vec::new(),
            commentary: None,
        }
    }
}

impl<S, P> SpeechScheduler<S, P> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether any proactive call, scheduled answer, or commentary remark is parked waiting to speak.
    pub fn has_pending(&self) -> bool {
        self.proactive.is_some() || !self.scheduled.is_empty() || self.commentary.is_some()
    }

    /// Parks `call` until its audio is ready and it can be said, replacing the call waiting: that
    /// one's dropped
    pub fn enqueue_proactive(
        &mut self,
        call: QueuedCall,
        now_wall: Instant,
    ) -> Option<CallOutcome> {
        let replaced = self.drop_proactive();
        self.proactive = Some(ParkedCall {
            call,
            enqueued: now_wall,
            audio: None,
        });
        replaced
    }

    /// The waiting call `id`'s audio: false if it's no longer waiting
    pub fn set_proactive_ready(&mut self, id: u64, audio: ReadyAudio<P>) -> bool {
        match &mut self.proactive {
            Some(parked) if parked.call.id == id => {
                parked.audio = Some(audio);
                true
            }
            _ => false,
        }
    }

    /// The waiting call `id` couldn't be synthesized: dropped
    pub fn fail_proactive(&mut self, id: u64) -> Option<CallOutcome> {
        match &self.proactive {
            Some(parked) if parked.call.id == id => self.drop_proactive(),
            _ => None,
        }
    }

    /// Whether the waiting call follows the strategy engine's leading call (its `strategy_move_id`),
    /// so stepping needs that call
    pub fn follows_strategy(&self) -> bool {
        (self.proactive.as_ref()).is_some_and(|parked| parked.call.strategy_move_id.is_some())
    }

    pub fn enqueue_scheduled(&mut self, id: u64, answer: S) {
        self.scheduled.push(ParkedAnswer {
            id,
            answer,
            audio: None,
        });
    }

    /// The scheduled turn `id`'s audio: false if it's no longer waiting
    pub fn set_scheduled_ready(&mut self, id: u64, audio: ReadyAudio<P>) -> bool {
        match self.scheduled.iter_mut().find(|parked| parked.id == id) {
            Some(parked) => {
                parked.audio = Some(audio);
                true
            }
            None => false,
        }
    }

    /// The scheduled turn `id` couldn't be synthesized: dropped
    pub fn fail_scheduled(&mut self, id: u64) -> Option<S> {
        let i = self.scheduled.iter().position(|parked| parked.id == id)?;
        Some(self.scheduled.remove(i).answer)
    }

    /// Drops the scheduled turns `pred` picks
    pub fn drop_scheduled_where(&mut self, pred: impl Fn(&S) -> bool) -> Vec<S> {
        let (dropped, kept) = std::mem::take(&mut self.scheduled)
            .into_iter()
            .partition::<Vec<_>, _>(|parked| pred(&parked.answer));
        self.scheduled = kept;
        dropped.into_iter().map(|parked| parked.answer).collect()
    }

    /// The scheduled turns waiting, and whether each one's audio is ready
    #[cfg(test)]
    pub fn scheduled_waiting(&self) -> impl Iterator<Item = (&S, bool)> {
        (self.scheduled.iter()).map(|parked| (&parked.answer, parked.audio.is_some()))
    }

    /// Drops the waiting call: a newer brief replaced the one it came with, or the game stopped
    pub fn drop_proactive(&mut self) -> Option<CallOutcome> {
        self.proactive.take().map(|parked| CallOutcome {
            id: parked.call.id,
            status: CallStatus::Dropped,
        })
    }

    /// Whether a proactive call waits
    pub fn has_proactive(&self) -> bool {
        self.proactive.is_some()
    }

    /// Parks the commentary `remark` until its audio is ready and nothing else is to be said.
    /// The moment of the one it replaces, which is dropped.
    pub fn enqueue_commentary(
        &mut self,
        remark: QueuedCommentary,
        now_wall: Instant,
    ) -> Option<u64> {
        let replaced = self.drop_commentary();
        self.commentary = Some(ParkedCommentary {
            remark,
            enqueued: now_wall,
            audio: None,
        });
        replaced
    }

    /// The waiting remark's audio
    pub fn set_commentary_ready(&mut self, audio: ReadyAudio<P>) {
        if let Some(parked) = &mut self.commentary {
            parked.audio = Some(audio);
        }
    }

    /// Drops the waiting remark: the moment it was about
    pub fn drop_commentary(&mut self) -> Option<u64> {
        self.commentary.take().map(|parked| parked.remark.id)
    }

    /// Drops what's no longer worth saying, then lets go at most one thing that can be said now:
    /// an urgent call anywhere on track (into a pilot turn's silent gap if need be), else, with
    /// the line quiet, a normal call, then the oldest scheduled turn, then the commentary, if it
    /// fits before the next braking zone. The commentary doesn't wait behind a proactive call:
    /// it's dropped.
    pub fn step(
        &mut self,
        ctx: &SchedulerContext<'_>,
        is_scheduled_stale: impl Fn(&S) -> bool,
    ) -> StepOutput<S, P> {
        // Dropped first, even while something else is speaking
        let stale = self.proactive.as_ref().is_some_and(|parked| {
            is_proactive_stale(
                &parked.call,
                parked.enqueued,
                ctx.track,
                ctx.strategy_top_move,
                ctx.now_wall,
                ctx.epoch_crossed,
                ctx.race_over,
            ) || asked_since(&parked.call, ctx.pilot_asked_s)
        });
        let mut out = StepOutput {
            release: None,
            proactive_dropped: match stale {
                true => self.drop_proactive().into_iter().collect(),
                false => Vec::new(),
            },
            scheduled_dropped: self.drop_scheduled_where(&is_scheduled_stale),
            commentary_dropped: None,
        };
        let commentary_check = ctx.commentary_check();
        if self.proactive.is_some()
            || (self.commentary.as_ref()).is_some_and(|parked| {
                is_commentary_stale(&parked.remark, parked.enqueued, &commentary_check)
            })
        {
            out.commentary_dropped = self.drop_commentary();
        }
        if ctx.spotter_busy || ctx.held {
            return out;
        }

        let quiet = !ctx.line_busy && !ctx.turn_active;
        let call = (self.proactive.as_ref())
            .and_then(|parked| Some((parked.call.candidate.priority, parked.audio.as_ref()?)));
        let proactive = match call {
            Some((CallPriority::Urgent, _)) => !ctx.line_busy || ctx.can_fill_gap,
            Some((CallPriority::Normal, audio)) => quiet && fits(ctx.track, audio.duration_s),
            None => false,
        };
        if proactive && let Some(parked) = self.proactive.take() {
            out.release = Some(Release::Proactive {
                call: parked.call,
                enqueued: parked.enqueued,
                audio: parked.audio.unwrap().payload,
                urgent_gap: ctx.line_busy,
            });
            return out;
        }
        let scheduled = self
            .scheduled
            .first()
            .and_then(|parked| parked.audio.as_ref());
        if quiet && scheduled.is_some_and(|audio| fits(ctx.track, audio.duration_s)) {
            let parked = self.scheduled.remove(0);
            out.release = Some(Release::Scheduled {
                answer: parked.answer,
                audio: parked.audio.unwrap().payload,
            });
            return out;
        }
        let flying = ctx.track.is_some_and(|track| track.in_quali_hot_lap);
        let commentary = (self.commentary.as_ref()).and_then(|parked| parked.audio.as_ref());
        if quiet
            && !flying
            && self.scheduled.is_empty()
            && commentary.is_some_and(|audio| fits(ctx.track, audio.duration_s))
            && let Some(parked) = self.commentary.take()
        {
            out.release = Some(Release::Commentary {
                remark: parked.remark,
                enqueued: parked.enqueued,
                audio: parked.audio.unwrap().payload,
            });
        }
        out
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
            stopped: false,
            in_quali_hot_lap: false,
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

    // ----------------------------------------------------------------------- the speech scheduler

    use crate::engineer::{
        analyst::brief::InvalidateTag,
        proactive::{CallDeadline, CallPriority, ProactiveCallCandidate},
    };
    use std::time::Duration;

    /// Lap 5, 100 s into session 1, green and dry
    fn baseline() -> BriefCheckState {
        BriefCheckState {
            lap: 5,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
        }
    }

    fn call(id: u64, priority: CallPriority, deadline: CallDeadline) -> QueuedCall {
        QueuedCall {
            id,
            candidate: ProactiveCallCandidate {
                text: "Box this lap for wets.".into(),
                lang: "en".into(),
                priority,
                deadline,
                invalidate_when: Vec::new(),
            },
            baseline: baseline(),
            baseline_session_time_s: 100.0,
            strategy_move_id: None,
            epoch: 1,
        }
    }

    /// The baseline's lap at 1000 m of 5000, 10 s from the next braking point
    fn track() -> TrackNow {
        TrackNow {
            epoch: 1,
            session_time_s: 100.0,
            lap: 5,
            lap_distance_m: 1000.0,
            track_length_m: 5000.0,
            braking: false,
            stopped: false,
            in_pit_lane: false,
            in_quali_hot_lap: false,
            under_fcy: false,
            pit_stops: 0,
            wetness_step: 0,
            rain_level: 0,
            has_windows: true,
            time_to_next_brake_s: Some(10.0),
            max_quiet_window_s: 20.0,
            at_longest_window_entry: false,
            pit_entry_m: Some(4500.0),
        }
    }

    /// Nothing else speaking, on `track`
    fn ctx(now_wall: Instant, track: Option<&TrackNow>) -> SchedulerContext<'_> {
        SchedulerContext {
            now_wall,
            track,
            strategy_top_move: None,
            spotter_busy: false,
            held: false,
            line_busy: false,
            can_fill_gap: false,
            turn_active: false,
            epoch_crossed: false,
            race_over: false,
            car_trouble_since_s: None,
            last_impact_s: None,
            player_finished: false,
            class_position: None,
            pilot_asked_s: None,
        }
    }

    /// A remark about a moment at 100 s, ready and 3 s long
    fn commentary(now: Instant) -> SpeechScheduler<&'static str, ()> {
        let mut scheduler = SpeechScheduler::new();
        assert_eq!(scheduler.enqueue_commentary(remark(1), now), None);
        scheduler.set_commentary_ready(audio(3.0));
        scheduler
    }

    fn remark(id: u64) -> QueuedCommentary {
        QueuedCommentary {
            id,
            text: "Good lap.".into(),
            lang: crate::arrstr!("en"),
            epoch: 1,
            baseline_session_time_s: 100.0,
            allow_after_finish: false,
            warning: false,
            place: None,
        }
    }

    /// The remark a step let go of
    fn remarked(out: &StepOutput<&'static str, ()>) -> Option<u64> {
        match &out.release {
            Some(Release::Commentary { remark, .. }) => Some(remark.id),
            _ => None,
        }
    }

    #[test]
    fn commentary_yields_to_spotter_proactive_and_scheduled_and_is_dropped_by_proactive() {
        let now = Instant::now();
        let track = track();
        let quiet = ctx(now, Some(&track));
        assert_eq!(remarked(&commentary(now).step(&quiet, never)), Some(1));

        // It waits, kept, while anything else is heard or the car brakes
        let braking = TrackNow {
            braking: true,
            time_to_next_brake_s: None,
            ..track.clone()
        };
        for busy in [
            SchedulerContext { spotter_busy: true, ..quiet },
            SchedulerContext { held: true, ..quiet },
            SchedulerContext { line_busy: true, ..quiet },
            SchedulerContext { line_busy: true, can_fill_gap: true, ..quiet },
            SchedulerContext { turn_active: true, ..quiet },
            ctx(now, Some(&braking)),
        ] {
            let mut scheduler = commentary(now);
            let out = scheduler.step(&busy, never);
            assert_eq!((remarked(&out), out.commentary_dropped), (None, None));
            assert_eq!(remarked(&scheduler.step(&quiet, never)), Some(1));
        }

        // The pilot's scheduled turn goes first, even while it's still being synthesized
        let mut scheduler = commentary(now);
        scheduler.enqueue_scheduled(7, "gap behind");
        assert_eq!(scheduler.step(&quiet, never).release, None);
        assert!(scheduler.set_scheduled_ready(7, audio(2.0)));
        let out = scheduler.step(&quiet, never);
        assert!(matches!(out.release, Some(Release::Scheduled { .. })));
        assert_eq!(remarked(&scheduler.step(&quiet, never)), Some(1));

        // The analyst's call never has it trailing behind
        let mut scheduler = commentary(now);
        scheduler.enqueue_proactive(call(2, CallPriority::Normal, CallDeadline::EndOfLap), now);
        let out = scheduler.step(&quiet, never);
        assert_eq!((out.release, out.commentary_dropped), (None, Some(1)));

        // Nor a newer remark
        let mut scheduler = commentary(now);
        assert_eq!(scheduler.enqueue_commentary(remark(2), now), Some(1));
        // Whose audio isn't ready
        assert_eq!(scheduler.step(&quiet, never).release, None);
    }

    #[test]
    fn commentary_drops_on_wall_clock_ttl_and_epoch_cross() {
        let now = Instant::now();
        let dropped = |ctx: &SchedulerContext<'_>| {
            // Even while something else is heard
            let busy = SchedulerContext { spotter_busy: true, ..*ctx };
            commentary(now).step(&busy, never).commentary_dropped == Some(1)
        };
        let track = track();
        // The sim is paused, its clock frozen
        let later = |s| now + Duration::from_secs(s);
        assert!(!dropped(&ctx(later(44), Some(&track))));
        assert!(dropped(&ctx(later(45), Some(&track))));
        assert!(dropped(&ctx(later(45), None)));
        // Replayed fast: the session's clock
        let at = |session_time_s, epoch| TrackNow {
            session_time_s,
            epoch,
            ..track.clone()
        };
        assert!(!dropped(&ctx(now, Some(&at(144.0, 1)))));
        assert!(dropped(&ctx(now, Some(&at(145.0, 1)))));
        // Another session
        assert!(dropped(&ctx(now, Some(&at(100.0, 2)))));
        let crossed = SchedulerContext {
            epoch_crossed: true,
            ..ctx(now, Some(&track))
        };
        assert!(dropped(&crossed));
    }

    #[test]
    fn a_warning_waits_90s_while_other_commentary_ages_out_in_45s() {
        let now = Instant::now();
        let track = track();
        let dropped = |warning: bool, ctx: &SchedulerContext<'_>| {
            let mut scheduler = SpeechScheduler::<&'static str, ()>::new();
            scheduler.enqueue_commentary(QueuedCommentary { warning, ..remark(1) }, now);
            scheduler.set_commentary_ready(audio(3.0));
            // Even while something else is heard
            let busy = SchedulerContext { spotter_busy: true, ..*ctx };
            scheduler.step(&busy, never).commentary_dropped == Some(1)
        };
        // Waited out in the scheduler
        let later = |s| now + Duration::from_secs(s);
        assert!(!dropped(false, &ctx(later(44), Some(&track))));
        assert!(dropped(false, &ctx(later(45), Some(&track))));
        assert!(!dropped(true, &ctx(later(89), Some(&track))));
        assert!(dropped(true, &ctx(later(90), Some(&track))));
        // Or gone by on the session's clock
        let at = |session_time_s| TrackNow { session_time_s, ..track.clone() };
        assert!(dropped(false, &ctx(now, Some(&at(145.0)))));
        assert!(!dropped(true, &ctx(now, Some(&at(189.0)))));
        assert!(dropped(true, &ctx(now, Some(&at(190.0)))));
    }

    #[test]
    fn commentary_about_a_place_drops_once_the_player_is_in_another() {
        let now = Instant::now();
        let track = track();
        let said = |place, class_position| {
            let mut scheduler = SpeechScheduler::<&'static str, ()>::new();
            scheduler.enqueue_commentary(QueuedCommentary { place, ..remark(1) }, now);
            scheduler.set_commentary_ready(audio(3.0));
            let ctx = SchedulerContext { class_position, ..ctx(now, Some(&track)) };
            let out = scheduler.step(&ctx, never);
            assert_eq!(remarked(&out).is_none(), out.commentary_dropped == Some(1));
            remarked(&out).is_some()
        };
        assert!(said(Some(4), Some(4)));
        assert!(!said(Some(4), Some(5)), "the place was lost again");
        // Not known, or not about a place
        assert!(said(Some(4), None));
        assert!(said(None, Some(5)));
    }

    /// Where a remark raised `from` s into a 95 s lap and ready 3 s later is said, if it is:
    /// the seconds it waited, and the quiet ones left there. The lap has the quiet windows of one
    /// driven at Watkins Glen: 20 s after the first corner, then none over 8 s for a minute.
    fn said_on_a_twisty_lap(from: f64, duration_s: f64, warning: bool) -> Option<(f64, f64)> {
        const SPEED: f64 = 50.0;
        const LAP_S: f64 = 95.0;
        // Braking from, back on the power at (s)
        let zones = [
            (2.6, 6.2),
            (27.3, 35.9),
            (41.1, 44.3),
            (50.7, 55.1),
            (64.1, 68.0),
            (72.0, 76.4),
            (85.9, 88.3),
        ]
        .map(|(brake, power)| (brake * SPEED, power * SPEED));
        let brake = |d: f64| zones.iter().map(|&(from, to)| within(from..to, d)).sum::<f64>();
        let windows = drive(LAP_S * SPEED, |_| SPEED, brake, |d| 1.0 - brake(d)).windows(&zones);

        let start = Instant::now();
        let mut scheduler = SpeechScheduler::<&'static str, ()>::new();
        scheduler.enqueue_commentary(QueuedCommentary { warning, ..remark(1) }, start);
        scheduler.set_commentary_ready(audio(duration_s));
        (0..).find_map(|tick| {
            let waited = 3.0 + f64::from(tick) * 0.1;
            let lap_distance_m = ((from + waited) % LAP_S) * SPEED;
            let sample = windows.query(lap_distance_m);
            let track = TrackNow {
                session_time_s: 100.0 + waited,
                lap_distance_m,
                braking: brake(lap_distance_m) > 0.0,
                time_to_next_brake_s: sample.time_to_next_brake_s,
                max_quiet_window_s: sample.max_quiet_window_s,
                at_longest_window_entry: sample.at_longest_window_entry,
                ..track()
            };
            let now = start + Duration::from_secs_f64(waited);
            let out = scheduler.step(&ctx(now, Some(&track)), never);
            match (remarked(&out), out.commentary_dropped) {
                (Some(_), _) => Some(Some((waited, sample.time_to_next_brake_s.unwrap()))),
                (None, Some(_)) => Some(None),
                (None, None) => None,
            }
        })?
    }

    #[test]
    fn a_twisty_lap_drops_no_short_remark_or_long_warning_and_none_runs_into_braking() {
        for from in (0..95).map(f64::from) {
            // A remark of the length Easy is told, wherever on the lap it's raised
            let (_, left) = said_on_a_twisty_lap(from, 7.0, false)
                .unwrap_or_else(|| panic!("dropped from {from} s"));
            assert!(left >= 7.0, "{left} s left from {from} s");
            // The fuel's tight, at length: only the longest straight takes it
            let (_, left) = said_on_a_twisty_lap(from, 10.0, true)
                .unwrap_or_else(|| panic!("the warning dropped from {from} s"));
            assert!(left >= 10.0, "{left} s left from {from} s");
        }
        // Raised just too late for that straight: the warning waits for it a lap, where a routine
        // remark as long is dropped
        assert_eq!(said_on_a_twisty_lap(20.0, 10.0, false), None);
        let (waited, _) = said_on_a_twisty_lap(20.0, 10.0, true).unwrap();
        close(waited, 95.0 - 20.0 + 6.2, 0.3);
    }

    #[test]
    fn commentary_drops_at_once_on_car_trouble_or_a_newer_impact_but_not_the_flag() {
        let now = Instant::now();
        let track = track();
        let quiet = ctx(now, Some(&track));
        let hit = |at| SchedulerContext { last_impact_s: Some(at), ..quiet };
        let trouble = |at| SchedulerContext { car_trouble_since_s: Some(at), ..quiet };
        let flag = |ctx: &SchedulerContext<'_>| {
            let mut scheduler = SpeechScheduler::<&'static str, ()>::new();
            let flag = QueuedCommentary { allow_after_finish: true, ..remark(2) };
            scheduler.enqueue_commentary(flag, now);
            scheduler.set_commentary_ready(audio(3.0));
            remarked(&scheduler.step(ctx, never))
        };

        // A flat, a part off or an engine too hot after the moment (at 100 s): the waiting remark
        // is dropped, spotter or not; ongoing trouble that started before the remark does not drop
        // new commentary for the rest of the race
        for ctx in [trouble(100.5), SchedulerContext { spotter_busy: true, ..trouble(100.5) }] {
            let out = commentary(now).step(&ctx, never);
            assert_eq!((remarked(&out), out.commentary_dropped), (None, Some(1)));
        }
        assert_eq!(remarked(&commentary(now).step(&trouble(99.0), never)), Some(1));
        // A hit after the moment it was about (at 100 s) drops it, one before doesn't
        let out = commentary(now).step(&hit(100.5), never);
        assert_eq!((remarked(&out), out.commentary_dropped), (None, Some(1)));
        assert_eq!(remarked(&commentary(now).step(&hit(99.0), never)), Some(1));
        // The chequered flag is still said
        assert_eq!(flag(&trouble(100.5)), Some(2));
        assert_eq!(flag(&hit(100.5)), Some(2));
    }

    #[test]
    fn chequered_flag_plays_after_player_finished_while_other_commentary_drops() {
        let now = Instant::now();
        let track = track();
        // The leader finishing doesn't end the player's race
        let leader = SchedulerContext {
            race_over: true,
            ..ctx(now, Some(&track))
        };
        assert_eq!(remarked(&commentary(now).step(&leader, never)), Some(1));
        let finished = SchedulerContext {
            player_finished: true,
            ..leader
        };
        let out = commentary(now).step(&finished, never);
        assert_eq!((remarked(&out), out.commentary_dropped), (None, Some(1)));

        let mut scheduler = SpeechScheduler::<&'static str, ()>::new();
        let flag = QueuedCommentary {
            allow_after_finish: true,
            ..remark(2)
        };
        scheduler.enqueue_commentary(flag, now);
        scheduler.set_commentary_ready(audio(3.0));
        assert_eq!(remarked(&scheduler.step(&finished, never)), Some(2));
    }

    #[test]
    fn commentary_holds_during_quali_hot_lap_and_plays_once_clear() {
        let now = Instant::now();
        let mut scheduler = commentary(now);
        let flying = TrackNow {
            in_quali_hot_lap: true,
            ..track()
        };
        let out = scheduler.step(&ctx(now, Some(&flying)), never);
        assert_eq!((remarked(&out), out.commentary_dropped), (None, None));
        let cooling = track();
        assert_eq!(remarked(&scheduler.step(&ctx(now, Some(&cooling)), never)), Some(1));
    }

    fn audio(duration_s: f64) -> ReadyAudio<()> {
        ReadyAudio {
            payload: (),
            duration_s,
        }
    }

    /// A scheduler with call 1, `priority`, ready and `duration_s` long
    fn parked(
        priority: CallPriority,
        duration_s: f64,
        now: Instant,
    ) -> SpeechScheduler<&'static str, ()> {
        let mut scheduler = SpeechScheduler::new();
        assert_eq!(
            scheduler.enqueue_proactive(call(1, priority, CallDeadline::EndOfLap), now),
            None
        );
        assert!(scheduler.set_proactive_ready(1, audio(duration_s)));
        scheduler
    }

    /// What `step` let go of the proactive call: none, or whether it went into a gap
    fn released(out: &StepOutput<&'static str, ()>) -> Option<bool> {
        match &out.release {
            Some(Release::Proactive { urgent_gap, .. }) => Some(*urgent_gap),
            _ => None,
        }
    }

    fn never(_: &&'static str) -> bool {
        false
    }

    #[test]
    fn the_pilots_question_drops_a_normal_call_written_before_it() {
        let now = Instant::now();
        let track = track();
        // Asked before the call was written (at 100 s), or not at all: it plays
        for asked in [None, Some(99.0)] {
            let mut scheduler = parked(CallPriority::Normal, 2.0, now);
            let ctx = SchedulerContext {
                pilot_asked_s: asked,
                ..ctx(now, Some(&track))
            };
            assert_eq!(released(&scheduler.step(&ctx, never)), Some(false), "{asked:?}");
        }
        // Asked after: the engineer's answer came from fresher data
        let asked = SchedulerContext {
            pilot_asked_s: Some(101.0),
            ..ctx(now, Some(&track))
        };
        let mut scheduler = parked(CallPriority::Normal, 2.0, now);
        let out = scheduler.step(&asked, never);
        assert_eq!(released(&out), None);
        assert_eq!(
            out.proactive_dropped,
            [CallOutcome {
                id: 1,
                status: CallStatus::Dropped
            }]
        );
        // An urgent call still plays
        let mut scheduler = parked(CallPriority::Urgent, 2.0, now);
        assert_eq!(released(&scheduler.step(&asked, never)), Some(false));
    }

    #[test]
    fn urgent_proactive_plays_immediately_anywhere_on_track() {
        let now = Instant::now();
        let braking = TrackNow {
            braking: true,
            time_to_next_brake_s: None,
            ..track()
        };
        let mut scheduler = parked(CallPriority::Urgent, 6.0, now);
        assert_eq!(
            released(&scheduler.step(&ctx(now, Some(&braking)), never)),
            Some(false)
        );

        // The pilot's turn is on the line: only into its silent gap
        let mut scheduler = parked(CallPriority::Urgent, 6.0, now);
        let busy = SchedulerContext {
            line_busy: true,
            turn_active: true,
            ..ctx(now, Some(&braking))
        };
        assert_eq!(released(&scheduler.step(&busy, never)), None);
        let gap = SchedulerContext {
            can_fill_gap: true,
            ..busy
        };
        assert_eq!(released(&scheduler.step(&gap, never)), Some(true));
    }

    #[test]
    fn normal_proactive_waits_for_fitting_straight_and_respects_fcy_pit_and_lap1() {
        let now = Instant::now();
        let releases = |track: Option<TrackNow>| {
            let mut scheduler = parked(CallPriority::Normal, 4.5, now);
            released(&scheduler.step(&ctx(now, track.as_ref()), never)).is_some()
        };
        let left = |left| TrackNow {
            time_to_next_brake_s: left,
            ..track()
        };
        assert!(!releases(Some(left(Some(3.0)))));
        assert!(releases(Some(left(Some(4.5)))));
        // No braking zones to mind
        assert!(releases(Some(TrackNow {
            under_fcy: true,
            ..left(None)
        })));
        assert!(releases(Some(TrackNow {
            in_pit_lane: true,
            ..left(None)
        })));
        assert!(releases(Some(TrackNow {
            stopped: true,
            braking: true,
            ..left(None)
        })));
        assert!(releases(None));
        // Before any lap's windows: anywhere but braking
        let lap1 = |braking| TrackNow {
            has_windows: false,
            braking,
            max_quiet_window_s: 0.0,
            ..left(None)
        };
        assert!(releases(Some(lap1(false))));
        assert!(!releases(Some(lap1(true))));

        // Waiting doesn't drop it
        let mut scheduler = parked(CallPriority::Normal, 4.5, now);
        let short = left(Some(3.0));
        let out = scheduler.step(&ctx(now, Some(&short)), never);
        assert_eq!((released(&out), out.proactive_dropped), (None, vec![]));
        let long = left(Some(9.0));
        assert_eq!(
            released(&scheduler.step(&ctx(now, Some(&long)), never)),
            Some(false)
        );
    }

    #[test]
    fn long_normal_call_falls_back_to_longest_window_entry() {
        let now = Instant::now();
        let mut scheduler = parked(CallPriority::Normal, 8.0, now);
        let tight = |at_longest_window_entry| TrackNow {
            time_to_next_brake_s: Some(5.5),
            max_quiet_window_s: 5.5,
            at_longest_window_entry,
            ..track()
        };
        assert_eq!(
            released(&scheduler.step(&ctx(now, Some(&tight(false))), never)),
            None
        );
        assert_eq!(
            released(&scheduler.step(&ctx(now, Some(&tight(true))), never)),
            Some(false)
        );
    }

    #[test]
    fn spotter_busy_or_held_or_active_turn_blocks_release() {
        let now = Instant::now();
        let track = track();
        for priority in [CallPriority::Urgent, CallPriority::Normal] {
            let mut scheduler = parked(priority, 2.0, now);
            let spotter = SchedulerContext {
                spotter_busy: true,
                ..ctx(now, Some(&track))
            };
            assert_eq!(released(&scheduler.step(&spotter, never)), None);
            let held = SchedulerContext {
                held: true,
                ..ctx(now, Some(&track))
            };
            assert_eq!(released(&scheduler.step(&held, never)), None);
        }

        // A pilot turn under way: a normal call and a scheduled turn wait, neither dropped
        let mut scheduler = parked(CallPriority::Normal, 2.0, now);
        scheduler.enqueue_scheduled(7, "gap behind");
        assert!(scheduler.set_scheduled_ready(7, audio(2.0)));
        let turn = SchedulerContext {
            turn_active: true,
            ..ctx(now, Some(&track))
        };
        let out = scheduler.step(&turn, never);
        assert_eq!(
            out,
            StepOutput {
                release: None,
                proactive_dropped: vec![],
                scheduled_dropped: vec![],
                commentary_dropped: None,
            }
        );
        assert_eq!(
            released(&scheduler.step(&ctx(now, Some(&track)), never)),
            Some(false)
        );
    }

    #[test]
    fn proactive_drops_on_deadlines_invalidation_strategy_flip_and_supersede() {
        let now = Instant::now();
        let stale = |call: &QueuedCall, track: TrackNow, top: Option<&str>| {
            is_proactive_stale(call, now, Some(&track), top, now, false, false)
        };
        let at = |lap, lap_distance_m| TrackNow {
            lap,
            lap_distance_m,
            ..track()
        };

        let pit = call(1, CallPriority::Urgent, CallDeadline::PitEntryThisLap);
        assert!(!stale(&pit, at(5, 4400.0), None));
        assert!(stale(&pit, at(5, 4500.0), None));
        assert!(stale(&pit, at(6, 100.0), None));
        assert!(stale(
            &pit,
            TrackNow {
                in_pit_lane: true,
                ..at(5, 4400.0)
            },
            None
        ));

        let end = call(1, CallPriority::Normal, CallDeadline::EndOfLap);
        assert!(!stale(&end, at(5, 4900.0), None));
        assert!(stale(&end, at(6, 10.0), None));

        let laps = call(1, CallPriority::Normal, CallDeadline::AfterLaps(2));
        assert!(!stale(&laps, at(6, 10.0), None));
        assert!(stale(&laps, at(7, 10.0), None));

        let seconds = call(1, CallPriority::Normal, CallDeadline::AfterSeconds(30.0));
        let after = |session_time_s| TrackNow {
            session_time_s,
            ..track()
        };
        assert!(!stale(&seconds, after(129.0), None));
        assert!(stale(&seconds, after(130.0), None));
        // Every call, whatever its deadline: three minutes of session time
        let late = call(1, CallPriority::Normal, CallDeadline::AfterLaps(9));
        assert!(stale(&late, after(280.0), None));

        // Written under a full course yellow, to be stale once it ends
        let mut fcy = call(1, CallPriority::Normal, CallDeadline::AfterLaps(3));
        fcy.baseline.under_fcy = true;
        fcy.candidate.invalidate_when = vec![InvalidateTag::FcyEnds];
        assert!(!stale(
            &fcy,
            TrackNow {
                under_fcy: true,
                ..track()
            },
            None
        ));
        assert!(stale(&fcy, track(), None));

        // Following the strategy engine's flip: stale once it leads with another call, except
        // another box-now tyre sibling (still boxing this lap)
        let mut follows = call(1, CallPriority::Normal, CallDeadline::EndOfLap);
        follows.strategy_move_id = Some("box now: new medium".into());
        assert!(!stale(&follows, track(), Some("box now: new medium")));
        assert!(!stale(&follows, track(), Some("box now: new hard")));
        assert!(stale(&follows, track(), Some("stay out")));
        // The analyst's own call (an FCY box the green-flag engine doesn't rank first): kept
        assert!(!stale(&end, track(), Some("stay out")));

        // Another epoch's track
        assert!(stale(
            &end,
            TrackNow {
                epoch: 2,
                ..track()
            },
            None
        ));

        // A newer call replaces the waiting one; a newer brief drops it
        let mut scheduler = SpeechScheduler::<&str, ()>::new();
        assert_eq!(scheduler.enqueue_proactive(end.clone(), now), None);
        let dropped = |id| {
            Some(CallOutcome {
                id,
                status: CallStatus::Dropped,
            })
        };
        assert_eq!(
            scheduler.enqueue_proactive(call(2, CallPriority::Normal, CallDeadline::EndOfLap), now),
            dropped(1)
        );
        assert!(!scheduler.set_proactive_ready(1, audio(2.0)));
        assert_eq!(scheduler.drop_proactive(), dropped(2));
        assert_eq!(scheduler.drop_proactive(), None);

        // Dropped by the step once stale
        let mut scheduler = parked(CallPriority::Normal, 2.0, now);
        let next_lap = at(6, 10.0);
        let out = scheduler.step(&ctx(now, Some(&next_lap)), never);
        assert_eq!(
            (released(&out), out.proactive_dropped),
            (None, vec![dropped(1).unwrap()])
        );
    }

    #[test]
    fn wall_clock_cap_and_epoch_boundary_drop_parked_and_synthesizing_calls() {
        let now = Instant::now();
        let paused = track();
        let later = now + Duration::from_secs(181);
        let dropped = vec![CallOutcome {
            id: 1,
            status: CallStatus::Dropped,
        }];
        // Parked behind the spotter, the sim's clock frozen
        let mut scheduler = parked(CallPriority::Normal, 2.0, now);
        let spotter = SchedulerContext {
            spotter_busy: true,
            ..ctx(now + Duration::from_secs(179), Some(&paused))
        };
        assert_eq!(scheduler.step(&spotter, never).proactive_dropped, vec![]);
        let spotter = SchedulerContext {
            now_wall: later,
            ..spotter
        };
        assert_eq!(scheduler.step(&spotter, never).proactive_dropped, dropped);

        // Still being synthesized
        let mut scheduler = SpeechScheduler::<&str, ()>::new();
        scheduler.enqueue_proactive(call(1, CallPriority::Urgent, CallDeadline::EndOfLap), now);
        assert_eq!(
            scheduler
                .step(&ctx(later, Some(&paused)), never)
                .proactive_dropped,
            dropped
        );
        assert!(!scheduler.set_proactive_ready(1, audio(2.0)));

        // Another epoch, or the race over: at once
        for boundary in [
            SchedulerContext {
                epoch_crossed: true,
                ..ctx(now, None)
            },
            SchedulerContext {
                race_over: true,
                ..ctx(now, None)
            },
        ] {
            let mut scheduler = parked(CallPriority::Urgent, 2.0, now);
            let out = scheduler.step(&boundary, never);
            assert_eq!(
                (released(&out), out.proactive_dropped),
                (None, dropped.clone())
            );
        }
    }

    #[test]
    fn normal_proactive_has_priority_over_scheduled_and_stale_scheduled_drops() {
        let now = Instant::now();
        let track = track();
        let mut scheduler = parked(CallPriority::Normal, 3.0, now);
        scheduler.enqueue_scheduled(7, "gap behind");
        scheduler.enqueue_scheduled(8, "old");
        assert!(scheduler.set_scheduled_ready(7, audio(3.0)));
        assert!(scheduler.set_scheduled_ready(8, audio(3.0)));
        let stale = |answer: &&'static str| *answer == "old";

        let out = scheduler.step(&ctx(now, Some(&track)), stale);
        assert_eq!(released(&out), Some(false));
        assert_eq!(out.scheduled_dropped, vec!["old"]);
        let out = scheduler.step(&ctx(now, Some(&track)), stale);
        assert_eq!(
            out.release,
            Some(Release::Scheduled {
                answer: "gap behind",
                audio: (),
            })
        );
        assert_eq!(scheduler.step(&ctx(now, Some(&track)), stale).release, None);

        // A scheduled turn too long for here waits; one that failed or is picked goes
        scheduler.enqueue_scheduled(9, "long");
        scheduler.enqueue_scheduled(10, "failed");
        scheduler.enqueue_scheduled(11, "picked");
        assert!(scheduler.set_scheduled_ready(9, audio(30.0)));
        assert_eq!(scheduler.step(&ctx(now, Some(&track)), never).release, None);
        assert_eq!(scheduler.fail_scheduled(10), Some("failed"));
        assert_eq!(
            scheduler.drop_scheduled_where(|answer| *answer == "picked"),
            vec!["picked"]
        );
        assert_eq!(scheduler.drop_scheduled_where(|_| true), vec!["long"]);
    }
}
