//! The session as the engineer's commentary follows it ([`PulseSample`]), read from the tables of
//! how things are now with every progress snapshot, in every simulator and session.

use super::{
    derived::{MAX_RACE_LAPS, compound_label},
    *,
};
use crate::engineer::commentary::pulse::{
    CornerLoss, HotSpot, LapPulse, LiveTyrePulse, NearbyRival, OffTrackLoss, PulseSample, Rival,
};
use crate::engineer::scheduler::STOPPED_SPEED_MPS;

/// An excursion whose corner isn't over by then is never timed: the car is parked, say
const EXCURSION_WITHIN_S: f64 = 60.0;
/// This far down on the best lap, it isn't a flying lap any more
const SLOW_LAP_S: f64 = 4.0;
const WHEEL_WORDS: [&str; 4] = ["front left", "front right", "rear left", "rear right"];

/// What's remembered from one snapshot to the next, within an epoch
#[derive(Debug, Default)]
pub struct PulseWatch {
    epoch: i64,
    /// Since when the player is off the circuit, until the corner is timed
    off_since: Option<f64>,
    off_loss: Option<OffTrackLoss>,
    /// The last complete lap, judged, with its tyres and the corners it kept losing time in:
    /// worked out once
    last: Option<(LapPulse, Option<LiveTyrePulse>, Option<CornerLoss>)>,
    /// The laps the player had completed when last seen before the leader's flag, and at it
    laps_before_flag: Option<i64>,
    laps_at_flag: Option<i64>,
    finished: bool,
}

/// The session now: none before the player's car is in the tables. `quali_hot_lap` as the track
/// now has it; the simulator is for the caller to add.
pub fn pulse_sample(
    conn: &Connection,
    watch: &mut PulseWatch,
    epoch: i64,
    last_lap: Option<&LastLap>,
    quali_hot_lap: bool,
) -> rusqlite::Result<Option<PulseSample>> {
    if watch.epoch != epoch {
        *watch = PulseWatch {
            epoch,
            ..PulseWatch::default()
        };
    }
    let Some(r) = row(
        conn,
        "SELECT r.session_type, r.phase, r.session_time_s, r.time_left_s, r.max_laps, \
         r.max_laps - r.leader_laps_completed AS laps_left, r.max_incident_points, \
         COALESCE(r.full_course_yellow, 'none') <> 'none' OR r.phase = 'full_course_yellow' \
         AS under_fcy, \
         (SELECT n.length_min * 60 FROM sessions_now n WHERE n.status = 'current') AS total_s, \
         c.vehicle_id, c.vehicle_class, c.lap, c.laps_completed, c.class_position, c.position, \
         c.position_estimated, c.best_lap_s, c.track_limit_points_left, c.incident_points, \
         c.penalties, c.penalty_reason, c.last_impact_ago_s, c.in_pit_lane, c.in_garage, \
         c.finish_status, c.speed_kmh, c.under_yellow, \
         MAX(COALESCE(c.engine_damage, 0), COALESCE(c.transmission_damage, 0), \
         COALESCE(c.aero_damage, 0), COALESCE(c.suspension_damage, 0)) AS damage, \
         c.body_damage, EXISTS (SELECT 1 FROM wheels_now w WHERE w.vehicle_id = c.vehicle_id \
         AND (w.flat OR w.detached)) AS tire_flat_or_detached, \
         (SELECT l.contact FROM lap_stats l WHERE l.vehicle_id = c.vehicle_id AND l.lap = c.lap) \
         AS contact, s.stint_number, s.margin_laps \
         FROM race_state r JOIN cars_now c ON c.is_player = 1 \
         LEFT JOIN stints s ON s.stint_id = c.current_stint_id",
        [],
    )?
    else {
        return Ok(None);
    };
    let (Some(now), Some(vehicle), Some(lap)) =
        (r.f("session_time_s"), r.i("vehicle_id"), r.i("lap"))
    else {
        return Ok(None);
    };
    let text = |name| r.text(name).map(str::to_owned);
    let class = text("vehicle_class");
    let under_fcy = r.b("under_fcy");
    let excused = under_fcy || r.b("under_yellow") || r.b("in_pit_lane");
    follow_excursion(conn, watch, vehicle, now, excused)?;
    follow_finish(watch, &r);

    let last_lap = match last_lap {
        Some(last) => Some(follow_last_lap(conn, watch, vehicle, last)?),
        None => None,
    };
    let (last_lap, live_tyres, worst_repeated_corner) = last_lap.unwrap_or_default();
    let place = r.i("class_position");
    let rival_at = |offset: i64| match place {
        Some(place) => rival(conn, class.as_deref(), place + offset),
        None => Ok(None),
    };
    let rival_ahead = rival_at(-1)?;
    let rival_behind = rival_at(1)?;
    let (class_leader, on_lead_lap) = match place {
        Some(p) if p >= 3 => class_leader_with_lead_lap(conn, class.as_deref())?,
        _ => (None, Some(true)),
    };
    let excluded = [
        Some(vehicle),
        rival_ahead.as_ref().map(|r| r.vehicle),
        rival_behind.as_ref().map(|r| r.vehicle),
        class_leader.as_ref().map(|r| r.vehicle),
    ];
    let nearby_class_rivals = match place {
        Some(p) => nearby_pack_rivals(conn, class.as_deref(), p, &excluded)?,
        None => Vec::new(),
    };
    let max_laps = r
        .i("max_laps")
        .filter(|max| (1..MAX_RACE_LAPS).contains(max));
    Ok(Some(PulseSample {
        epoch,
        sim: None,
        session_type: text("session_type"),
        phase: text("phase"),
        session_time_s: now,
        time_left_s: r.f("time_left_s"),
        laps_left: max_laps.and_then(|_| r.i("laps_left")),
        total_session_s: r.f("total_s"),
        max_laps,
        under_fcy,
        in_pit_lane: r.b("in_pit_lane"),
        in_garage: r.b("in_garage"),
        in_quali_hot_lap: quali_hot_lap,
        lap,
        laps_completed: r.i("laps_completed").unwrap_or(0),
        stint: r.i("stint_number"),
        grid_position: scalar(
            conn,
            "SELECT COUNT(o.vehicle_id) + 1 FROM cars_now c LEFT JOIN cars_now o \
             ON o.vehicle_class IS c.vehicle_class \
             AND o.qualifying_position BETWEEN 1 AND c.qualifying_position - 1 \
             WHERE c.is_player = 1 AND c.qualifying_position > 0 GROUP BY c.vehicle_id",
            [],
        )?,
        class_position: place,
        position_estimated: r.b("position_estimated"),
        player_finished: watch.finished,
        last_lap,
        best_lap_s: r.f("best_lap_s").filter(|time| *time > 0.0),
        class_best_lap_s: scalar::<Option<f64>>(
            conn,
            "SELECT MIN(best_lap_s) FROM cars_now \
             WHERE is_player = 0 AND vehicle_class IS ? AND best_lap_s > 0",
            [&class],
        )?
        .flatten(),
        rival_ahead,
        rival_behind,
        class_leader,
        on_lead_lap,
        nearby_class_rivals,
        track_limit_points_left: r.i("track_limit_points_left"),
        incident_points: r.f("incident_points"),
        max_incident_points: r.f("max_incident_points"),
        penalties: r.i("penalties").unwrap_or(0),
        penalty_reason: text("penalty_reason"),
        off_track_since_s: watch.off_since,
        off_track_loss: watch.off_loss.clone(),
        contact: r.b("contact"),
        last_impact_ago_s: r.f("last_impact_ago_s"),
        nearest_car_track_gap_s: scalar::<Option<f64>>(
            conn,
            "SELECT MIN(ABS(track_gap_to_player_s)) FROM cars_now \
             WHERE is_player = 0 AND NOT COALESCE(in_pit_lane, 0)",
            [],
        )?
        .flatten(),
        mech_damage_max: r.f("damage"),
        body_damage: derived::body_severity(r.text("body_damage")),
        tire_flat_or_detached: r.b("tire_flat_or_detached"),
        live_tyres,
        fuel_margin_laps: r.f("margin_laps"),
        worst_repeated_corner,
    }))
}

/// Notes the player going off, and what it cost once the corner it happened in is behind.
/// `excused`: they're slow for another reason.
fn follow_excursion(
    conn: &Connection,
    watch: &mut PulseWatch,
    vehicle: i64,
    now: f64,
    excused: bool,
) -> rusqlite::Result<()> {
    if watch.off_since.is_none() {
        // Grass, dirt or gravel under two wheels or more. Sliding tyres don't tell: some cars
        // slide on every lap.
        let off = scalar::<bool>(
            conn,
            "SELECT COALESCE(SUM(surface_type IN (2, 3, 4)), 0) >= 2 \
             FROM wheels_now WHERE vehicle_id = ?",
            [vehicle],
        )?;
        watch.off_since = (off == Some(true) && !excused).then_some(now);
        return Ok(());
    }
    let at_s = watch.off_since.unwrap_or(now);
    // The corner it happened in, and the one before, each with the player's usual time there
    let passes = rows(
        conn,
        "SELECT t.turn_name, t.total_s, (SELECT AVG(p.total_s) FROM corner_passes p \
         JOIN lap_stats l ON l.vehicle_id = p.vehicle_id AND l.lap = p.lap \
         WHERE p.vehicle_id = t.vehicle_id AND p.turn_index = t.turn_index AND p.lap <> t.lap \
         AND l.green = 1 AND l.invalid = 0) AS usual_s, \
         t.entered_at_s + t.total_s >= ?2 AS here \
         FROM corner_passes t WHERE t.vehicle_id = ?1 AND t.entered_at_s <= ?2 \
         AND t.total_s IS NOT NULL ORDER BY t.entered_at_s DESC LIMIT 2",
        params![vehicle, at_s],
    )?;
    let time = |pass: &Row| pass.f("total_s").zip(pass.f("usual_s"));
    let (loss_s, corner) = match passes.first().filter(|pass| pass.b("here")) {
        Some(pass) => {
            // Cooling down or in the rain, they were as slow in the corner before
            let pace = (passes.get(1).and_then(time))
                .map_or(1.0, |(total, usual)| (total / usual).max(1.0));
            let loss = time(pass).map(|(total, usual)| total - usual * pace);
            (
                loss.filter(|_| !excused).unwrap_or(0.0),
                corner_name(pass.text("turn_name")),
            )
        }
        None if now - at_s > EXCURSION_WITHIN_S => (0.0, corner_name(None)),
        None => return Ok(()),
    };
    watch.off_since = None;
    watch.off_loss = Some(OffTrackLoss {
        at_s,
        loss_s,
        corner,
    });
    Ok(())
}

/// Notes the player finishing the race: as the simulator says it, or, where it doesn't say
/// (iRacing), once they cross the line, pit or stop after the leader's flag.
fn follow_finish(watch: &mut PulseWatch, r: &Row) {
    let laps = r.i("laps_completed");
    if r.text("phase") != Some("over") {
        watch.laps_before_flag = laps;
        return;
    }
    if r.text("session_type") != Some("race") {
        return;
    }
    if let Some(status) = r.text("finish_status") {
        watch.finished |= status == "finished";
        return;
    }
    // The leader's own line crossing brings out the flag
    let at_flag = *watch.laps_at_flag.get_or_insert(
        match r.i("position") {
            Some(1) => watch.laps_before_flag.or(laps),
            _ => laps,
        }
        .unwrap_or(0),
    );
    let stopped = (r.f("speed_kmh")).is_some_and(|speed| speed / 3.6 < STOPPED_SPEED_MPS);
    watch.finished |= laps.is_some_and(|laps| laps > at_flag) || r.b("in_pit_lane") || stopped;
}

type LastLapPulses = (Option<LapPulse>, Option<LiveTyrePulse>, Option<CornerLoss>);

/// The player's last complete lap, with its tyres and corners, worked out once it's judged
fn follow_last_lap(
    conn: &Connection,
    watch: &mut PulseWatch,
    vehicle: i64,
    last: &LastLap,
) -> rusqlite::Result<LastLapPulses> {
    let lap = LapPulse {
        lap: last.lap,
        time_s: last.time_s,
        invalid: last.invalid,
        green: last.green,
    };
    if watch.last.as_ref().is_none_or(|(seen, _, _)| *seen != lap) {
        let judged = lap.invalid.is_some();
        let tyres = match judged {
            true => live_tyres(conn, vehicle, lap.lap)?,
            false => None,
        };
        let corner = match lap.green && lap.invalid == Some(false) {
            true => worst_repeated_corner(conn, vehicle, lap.lap)?,
            false => None,
        };
        watch.last = Some((lap, tyres, corner));
    }
    let (lap, tyres, corner) = watch.last.clone().unwrap_or_default();
    Ok((Some(lap), tyres, corner))
}

/// The tyres and brakes over lap `lap`: none where the readings aren't live, as in iRacing. A tyre
/// is as hot as the hotter of its surface and its carcass, where the simulator gives both: LMU's
/// surfaces cool on the straights while the carcass stays hot.
fn live_tyres(
    conn: &Connection,
    vehicle: i64,
    lap: i64,
) -> rusqlite::Result<Option<LiveTyrePulse>> {
    let wheels = rows(
        conn,
        "SELECT l.wheel, CASE WHEN l.carcass_avg_c > l.surface_avg_c THEN l.carcass_avg_c \
         ELSE l.surface_avg_c END - l.optimal_c AS tyre_over, \
         l.brake_avg_c - n.brake_optimal_c AS brake_over, \
         l.life_start_pct - l.life_end_pct AS wear, \
         (SELECT AVG(b.life_start_pct - b.life_end_pct) FROM lap_wheel_stats b \
         JOIN lap_stats s ON s.vehicle_id = b.vehicle_id AND s.lap = b.lap \
         JOIN lap_stats this ON this.vehicle_id = l.vehicle_id AND this.lap = l.lap \
         WHERE b.vehicle_id = l.vehicle_id AND b.wheel = l.wheel AND b.lap < l.lap \
         AND s.green = 1 AND s.stint_id = this.stint_id HAVING COUNT(*) >= 3) AS usual_wear \
         FROM lap_wheel_stats l JOIN wheels_now n USING (vehicle_id, wheel) \
         WHERE l.vehicle_id = ? AND l.lap = ? AND l.surface_avg_c IS NOT NULL \
         AND n.reading_age_s IS NULL",
        params![vehicle, lap],
    )?;
    if wheels.is_empty() {
        return Ok(None);
    }
    let hottest = |column: &str, part: &str| {
        (wheels.iter())
            .filter_map(|wheel| {
                let name = WHEEL_WORDS.get(usize::try_from(wheel.i("wheel")?).ok()?)?;
                Some(HotSpot {
                    part: format!("{name} {part}"),
                    over_c: wheel.f(column)?,
                })
            })
            .max_by(|a, b| a.over_c.total_cmp(&b.over_c))
    };
    // The tyre that changed most against its own stint
    let wear = (wheels.iter())
        .filter_map(|wheel| wheel.f("wear").zip(wheel.f("usual_wear")))
        .filter(|(wear, usual)| *wear >= 0.0 && *usual > 0.0)
        .max_by(|a, b| (a.0 / a.1).total_cmp(&(b.0 / b.1)));
    Ok(Some(LiveTyrePulse {
        lap,
        hot_tyre: hottest("tyre_over", "tyre"),
        hot_brake: hottest("brake_over", "brake"),
        wear_pct: wear.map(|(wear, _)| wear),
        stint_wear_pct: wear.map(|(_, usual)| usual),
    }))
}

/// Gap ahead (s) below which a corner pass is traffic-affected and excluded from repeated-corner
/// coaching
const CORNER_TRAFFIC_CLEAR_S: f64 = 1.5;

/// The corner that stood out on both of the player's last two laps, clean ones in a row ending
/// with `lap`, against their other clean laps. What every corner lost (rain, worn tyres) doesn't
/// count, and traffic-affected passes are excluded.
fn worst_repeated_corner(
    conn: &Connection,
    vehicle: i64,
    lap: i64,
) -> rusqlite::Result<Option<CornerLoss>> {
    let corners = rows(
        conn,
        "WITH clean AS (SELECT p.turn_index, p.turn_name, p.total_s, p.lap FROM corner_passes p \
         JOIN lap_stats l ON l.vehicle_id = p.vehicle_id AND l.lap = p.lap \
         WHERE p.vehicle_id = ?1 AND l.green = 1 AND l.invalid = 0 AND p.total_s IS NOT NULL \
         AND (p.min_gap_ahead_s IS NULL OR p.min_gap_ahead_s >= ?3)) \
         SELECT turn_index, MAX(turn_name) AS name, \
         MIN(CASE WHEN lap >= ?2 - 1 THEN total_s END) \
         - AVG(CASE WHEN lap < ?2 - 1 THEN total_s END) AS loss \
         FROM clean GROUP BY turn_index \
         HAVING COUNT(CASE WHEN lap >= ?2 - 1 THEN 1 END) = 2 \
         AND COUNT(CASE WHEN lap < ?2 - 1 THEN 1 END) >= 2",
        params![vehicle, lap, CORNER_TRAFFIC_CLEAR_S],
    )?;
    let losses = corners.iter().filter_map(|corner| corner.f("loss"));
    let everywhere = match corners.len() {
        0 => return Ok(None),
        n => (losses.sum::<f64>() / n as f64).max(0.0),
    };
    Ok((corners.iter())
        .filter_map(|corner| {
            Some(CornerLoss {
                turn: corner.i("turn_index")?,
                name: corner_name(corner.text("name")),
                loss_s: corner.f("loss")? - everywhere,
            })
        })
        .max_by(|a, b| a.loss_s.total_cmp(&b.loss_s)))
}

/// A turn as it's said
fn corner_name(name: Option<&str>) -> String {
    let name = name.unwrap_or("a corner");
    name.strip_prefix("unnamed ").unwrap_or(name).to_owned()
}

/// Fetch margin (s) over `CommentaryThresholds::pack_pit_gap_s` (10 s) so `PulseTracker` owns
/// the exact cutoff.
const NEARBY_PACK_FETCH_GAP_S: f64 = 15.0;

fn rival_from_row(r: &Row) -> Option<Rival> {
    let name = match (r.text("driver"), r.text("car_number")) {
        (Some(driver), _) => driver.to_owned(),
        (None, Some(number)) => format!("car {number}"),
        (None, None) => r.text("team").unwrap_or("the rival").to_owned(),
    };
    Some(Rival {
        vehicle: r.i("vehicle_id")?,
        name,
        gap_s: r.f("gap"),
        in_pit_lane: r.b("in_pit_lane"),
        pit_stops: r.i("pit_stops").unwrap_or(0),
        compound: compound_label(r.text("front_compound"), r.text("rear_compound")),
    })
}

/// The other car at `place` in the player's class
fn rival(conn: &Connection, class: Option<&str>, place: i64) -> rusqlite::Result<Option<Rival>> {
    let rival = row(
        conn,
        "SELECT c.vehicle_id, c.car_number, c.team, ABS(c.race_gap_to_player_s) AS gap, \
         c.in_pit_lane, c.pit_stops, c.front_compound, c.rear_compound, \
         (SELECT d.name FROM drivers_now d WHERE d.vehicle_id = c.vehicle_id \
         ORDER BY d.last_seen_s DESC LIMIT 1) AS driver \
         FROM cars_now c WHERE c.is_player = 0 AND c.vehicle_class IS ? AND c.class_position = ?",
        params![class, place],
    )?;
    Ok(rival.as_ref().and_then(rival_from_row))
}

/// Class leader (P1) plus whether the player is on the class leader's lead lap (`race_laps_to_player == 0`).
fn class_leader_with_lead_lap(
    conn: &Connection,
    class: Option<&str>,
) -> rusqlite::Result<(Option<Rival>, Option<bool>)> {
    let r = row(
        conn,
        "SELECT c.vehicle_id, c.car_number, c.team, ABS(c.race_gap_to_player_s) AS gap, \
         c.race_laps_to_player, c.in_pit_lane, c.pit_stops, c.front_compound, c.rear_compound, \
         (SELECT d.name FROM drivers_now d WHERE d.vehicle_id = c.vehicle_id \
         ORDER BY d.last_seen_s DESC LIMIT 1) AS driver \
         FROM cars_now c WHERE c.is_player = 0 AND c.vehicle_class IS ? AND c.class_position = 1",
        params![class],
    )?;
    let on_lead_lap = r
        .as_ref()
        .and_then(|row| row.i("race_laps_to_player"))
        .map(|laps| laps == 0);
    Ok((r.as_ref().and_then(rival_from_row), on_lead_lap))
}

/// Non-adjacent same-class rivals within [`NEARBY_PACK_FETCH_GAP_S`] of the player.
fn nearby_pack_rivals(
    conn: &Connection,
    class: Option<&str>,
    player_place: i64,
    excluded: &[Option<i64>],
) -> rusqlite::Result<Vec<NearbyRival>> {
    let list = rows(
        conn,
        "SELECT c.vehicle_id, c.class_position, c.car_number, c.team, \
         ABS(c.race_gap_to_player_s) AS gap, c.in_pit_lane, c.pit_stops, \
         c.front_compound, c.rear_compound, \
         (SELECT d.name FROM drivers_now d WHERE d.vehicle_id = c.vehicle_id \
         ORDER BY d.last_seen_s DESC LIMIT 1) AS driver \
         FROM cars_now c WHERE c.is_player = 0 AND c.vehicle_class IS ? \
         AND c.race_gap_to_player_s IS NOT NULL \
         AND ABS(c.race_gap_to_player_s) <= ? \
         ORDER BY c.class_position ASC",
        params![class, NEARBY_PACK_FETCH_GAP_S],
    )?;
    Ok(list
        .iter()
        .filter_map(|r| {
            let vid = r.i("vehicle_id")?;
            if excluded.contains(&Some(vid)) {
                return None;
            }
            let pos = r.i("class_position")?;
            let rival = rival_from_row(r)?;
            Some(NearbyRival {
                rival,
                class_position: pos,
                ahead: pos < player_place,
            })
        })
        .collect())
}

/// Whether the player is on a flying lap in qualifying, which nothing should disturb
#[derive(Debug, Default)]
pub struct FlyingLap {
    /// The car has crossed the line since it was in the pits
    crossed: bool,
    /// The lap is far down on the best one
    slow: bool,
    /// The last row's distance, lap and whether it was in the pits
    last: Option<(f64, i64, bool)>,
}

impl FlyingLap {
    /// Takes the player's newest row
    pub fn follow(&mut self, lap: Option<i64>, distance: Option<f64>, in_pit: bool) {
        let (Some(distance), Some(lap)) = (distance, lap) else {
            return;
        };
        // iRacing gives the out lap and the first flying lap the same number: the distance going
        // back to the start of the lap tells them apart
        let crossed = (self.last).is_some_and(|(before, last_lap, was_in_pit)| {
            !was_in_pit && (lap > last_lap || (before > 500.0 && distance < before / 2.0))
        });
        self.last = Some((distance, lap, in_pit));
        self.crossed = (self.crossed || crossed) && !in_pit;
    }

    /// Takes how far the lap is down on the best one
    pub fn behind_best(&mut self, delta_s: Option<f64>) {
        self.slow = delta_s.is_some_and(|delta| delta >= SLOW_LAP_S);
    }

    pub fn is_flying(&self) -> bool {
        self.crossed && !self.slow
    }
}

#[cfg(test)]
mod tests {
    use super::{derived::TABLES, *};

    /// The player (1) third in a class of four, on lap 6 of a race
    fn tables() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(TABLES).unwrap();
        conn.execute_batch(
            "INSERT INTO race_state (session_type, phase, session_time_s, time_left_s, max_laps, \
                 leader_laps_completed) VALUES ('race', 'green', 600, 1200, 18, 6);
             INSERT INTO sessions_now (session_type, status, length_min) \
                 VALUES ('qualifying', 'done', 10), ('race', 'current', 30);
             INSERT INTO cars_now (vehicle_id, is_player, vehicle_class, class_position, position, \
                 qualifying_position, lap, laps_completed, best_lap_s, race_gap_to_player_s, \
                 track_gap_to_player_s, in_pit_lane, pit_stops, car_number, front_compound, \
                 rear_compound, current_stint_id, finish_status, speed_kmh, position_estimated) VALUES \
                 (1, 1, 'GT3', 3, 5, 6, 6, 5, 100.5, 0, 0, 0, 0, '10', 'Medium', 'Medium', 2, 'none', 200, 0), \
                 (2, 0, 'GT3', 2, 4, 2, 6, 5, 100.1, 2.5, 2.5, 0, 1, '22', 'Soft', 'Soft', NULL, 'none', 200, 0), \
                 (3, 0, 'GT3', 4, 6, 5, 6, 5, 100.9, -3.5, -3.5, 1, 0, '33', NULL, NULL, NULL, 'none', 60, 0), \
                 (4, 0, 'GT3', 1, 3, 7, 6, 5, 99.8, 9.5, 9.5, 0, 0, '44', NULL, NULL, NULL, 'none', 200, 0), \
                 (9, 0, 'LMP2', 1, 1, 1, 7, 6, 90.0, 60, -1.5, 0, 0, '99', NULL, NULL, NULL, 'none', 250, 0);
             INSERT INTO drivers_now (vehicle_id, name, last_seen_s) VALUES \
                 (2, 'Old Driver', 10), (2, 'Luc Moreau', 600);
             INSERT INTO stints (stint_id, vehicle_id, stint_number, margin_laps) \
                 VALUES (2, 1, 2, 0.4);",
        )
        .unwrap();
        for lap in 1..=5 {
            conn.execute(
                "INSERT INTO lap_stats (vehicle_id, lap, stint_id, time_s, complete, green, \
                 invalid, contact) VALUES (1, ?, 2, 100, 1, 1, 0, 0)",
                [lap],
            )
            .unwrap();
            for (turn, name) in [(1, "Copse"), (2, "unnamed turn 2"), (3, "Stowe")] {
                // Turn 2 half a second slower on laps 4 and 5
                let slow = if turn == 2 && lap >= 4 { 0.5 } else { 0.0 };
                conn.execute(
                    "INSERT INTO corner_passes (vehicle_id, lap, turn_index, turn_name, \
                     entered_at_s, total_s) VALUES (1, ?1, ?2, ?3, ?1 * 100 + ?2 * 10, 10 + ?4)",
                    params![lap, turn, name, slow],
                )
                .unwrap();
            }
            for wheel in 0..4 {
                conn.execute(
                    "INSERT INTO lap_wheel_stats (vehicle_id, lap, wheel, surface_avg_c, \
                     optimal_c, brake_avg_c, life_start_pct, life_end_pct) \
                     VALUES (1, ?1, ?2, 90 + ?2 * 5, 85, 500, 100, 100 - ?3)",
                    params![lap, wheel, if lap == 5 && wheel == 2 { 3.0 } else { 1.0 }],
                )
                .unwrap();
            }
        }
        for wheel in 0..4 {
            conn.execute(
                "INSERT INTO wheels_now (vehicle_id, wheel, brake_optimal_c, surface_type) \
                 VALUES (1, ?1, 450 - ?1, 0)",
                [wheel],
            )
            .unwrap();
        }
        conn
    }

    const LAST: LastLap = LastLap {
        vehicle: 1,
        lap: 5,
        time_s: Some(100.0),
        invalid: Some(false),
        green: true,
        fuel_used_l: None,
        energy_used_pct: None,
        min_gap_ahead_s: None,
        close_ahead_share: None,
        slower_cars_lapped: 0,
        faster_cars_passed_by: 0,
        same_class_close: false,
    };

    fn sample(conn: &Connection, watch: &mut PulseWatch) -> PulseSample {
        pulse_sample(conn, watch, 1, Some(&LAST), false)
            .unwrap()
            .expect("the player is there")
    }

    #[test]
    fn pulse_sample_populates_rivals_tyres_corners_and_skips_non_live_iracing_tyres() {
        let conn = tables();
        let s = sample(&conn, &mut PulseWatch::default());
        assert_eq!((s.lap, s.laps_completed, s.laps_left), (6, 5, Some(12)));
        assert_eq!((s.max_laps, s.total_session_s), (Some(18), Some(1800.0)));
        // Sixth overall on the grid, behind cars 2 and 3 of the class
        assert_eq!((s.grid_position, s.class_position), (Some(3), Some(3)));
        assert_eq!(s.class_best_lap_s, Some(99.8), "the class's, not LMP2's");
        assert_eq!((s.stint, s.fuel_margin_laps), (Some(2), Some(0.4)));
        assert_eq!(
            s.rival_ahead,
            Some(Rival {
                vehicle: 2,
                name: "Luc Moreau".into(),
                gap_s: Some(2.5),
                in_pit_lane: false,
                pit_stops: 1,
                compound: Some("Soft".into()),
            })
        );
        let behind = s.rival_behind.unwrap();
        assert_eq!((behind.name.as_str(), behind.gap_s), ("car 33", Some(3.5)));
        assert!(behind.in_pit_lane);
        assert_eq!(s.nearest_car_track_gap_s, Some(1.5), "of any class");
        let lap = s.last_lap.unwrap();
        assert_eq!((lap.lap, lap.invalid, lap.green), (5, Some(false), true));

        let tyres = s.live_tyres.unwrap();
        assert_eq!(tyres.lap, 5);
        let hot = tyres.hot_tyre.unwrap();
        assert_eq!((hot.part.as_str(), hot.over_c), ("rear right tyre", 20.0));
        let hot = tyres.hot_brake.unwrap();
        assert_eq!((hot.part.as_str(), hot.over_c), ("rear right brake", 53.0));
        assert_eq!(
            (tyres.wear_pct, tyres.stint_wear_pct),
            (Some(3.0), Some(1.0))
        );

        // A hot carcass under cooler surfaces counts, and a cooler one doesn't hide the surface
        for (carcass, over) in [(110.0, 25.0), (80.0, 20.0)] {
            conn.execute("UPDATE lap_wheel_stats SET carcass_avg_c = ?", [carcass])
                .unwrap();
            let tyres = sample(&conn, &mut PulseWatch::default()).live_tyres;
            assert_eq!(tyres.unwrap().hot_tyre.unwrap().over_c, over);
        }

        let corner = s.worst_repeated_corner.unwrap();
        assert_eq!((corner.turn, corner.name.as_str()), (2, "turn 2"));
        assert!((corner.loss_s - 1.0 / 3.0).abs() < 1e-9, "{corner:?}");

        // iRacing's readings are the last stop's
        conn.execute("UPDATE wheels_now SET reading_age_s = 300", [])
            .unwrap();
        assert_eq!(sample(&conn, &mut PulseWatch::default()).live_tyres, None);

        // Bodywork damage severity and flat/detached wheel flags populate from derived tables
        assert_eq!((s.body_damage, s.tire_flat_or_detached), (0, false));
        conn.execute(
            "UPDATE cars_now SET body_damage = 'front 2, rear 1' WHERE vehicle_id = 1",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE wheels_now SET flat = 1 WHERE vehicle_id = 1 AND wheel = 2",
            [],
        )
        .unwrap();
        let damaged = sample(&conn, &mut PulseWatch::default());
        assert_eq!(
            (damaged.body_damage, damaged.tire_flat_or_detached),
            (3, true)
        );
    }

    #[test]
    fn corner_slower_for_everyones_reason_is_not_the_corners() {
        let conn = tables();
        conn.execute(
            "UPDATE corner_passes SET total_s = total_s + 2 WHERE lap >= 4 AND turn_index <> 2",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE corner_passes SET total_s = total_s + 1.5 WHERE lap >= 4 AND turn_index = 2",
            [],
        )
        .unwrap();
        // Two seconds at every corner: it's raining
        let corner = sample(&conn, &mut PulseWatch::default()).worst_repeated_corner;
        assert!(corner.is_none_or(|corner| corner.loss_s < 0.01));
    }

    #[test]
    fn excursion_is_timed_once_its_corner_is_behind() {
        let conn = tables();
        let mut watch = PulseWatch::default();
        assert_eq!(sample(&conn, &mut watch).off_track_since_s, None);
        // One wheel on the grass is track limits
        let at = |t: f64, wheels: i64| {
            conn.execute(
                "UPDATE wheels_now SET surface_type = CASE WHEN wheel < ? THEN 2 ELSE 0 END",
                [wheels],
            )
            .unwrap();
            conn.execute("UPDATE race_state SET session_time_s = ?", [t])
                .unwrap();
        };
        at(612.0, 1);
        assert_eq!(sample(&conn, &mut watch).off_track_since_s, None);
        at(613.0, 3);
        assert_eq!(sample(&conn, &mut watch).off_track_since_s, Some(613.0));
        at(614.0, 0);
        // Entered, not timed yet
        conn.execute(
            "INSERT INTO corner_passes (vehicle_id, lap, turn_index, turn_name, entered_at_s) \
             VALUES (1, 6, 1, 'Copse', 610)",
            [],
        )
        .unwrap();
        let s = sample(&conn, &mut watch);
        assert_eq!((s.off_track_since_s, s.off_track_loss), (Some(613.0), None));
        conn.execute("UPDATE corner_passes SET total_s = 12.5 WHERE lap = 6", [])
            .unwrap();
        let s = sample(&conn, &mut watch);
        assert_eq!(s.off_track_since_s, None);
        assert_eq!(
            s.off_track_loss,
            Some(OffTrackLoss {
                at_s: 613.0,
                loss_s: 2.5,
                corner: "Copse".into()
            })
        );
        // Parked: never timed
        at(700.0, 4);
        sample(&conn, &mut watch);
        at(761.0, 4);
        assert_eq!(
            sample(&conn, &mut watch).off_track_loss.unwrap().loss_s,
            0.0
        );
    }

    #[test]
    fn excursion_on_a_slow_lap_costs_only_what_it_added() {
        let conn = tables();
        let mut watch = PulseWatch::default();
        conn.execute("UPDATE wheels_now SET surface_type = 2", [])
            .unwrap();
        conn.execute("UPDATE race_state SET session_time_s = 620", [])
            .unwrap();
        sample(&conn, &mut watch);
        // Cooling down, or in the rain: half as slow again in the corner before too
        conn.execute(
            "INSERT INTO corner_passes (vehicle_id, lap, turn_index, turn_name, entered_at_s, \
             total_s) VALUES (1, 6, 1, 'Copse', 600, 15), (1, 6, 3, 'Stowe', 618, 15.5)",
            [],
        )
        .unwrap();
        let loss = sample(&conn, &mut watch).off_track_loss.unwrap();
        assert!((loss.loss_s - 0.5).abs() < 1e-9, "{loss:?}");
    }

    #[test]
    fn iracing_player_finished_triggers_on_post_over_line_crossing_without_finish_status() {
        let set = |conn: &Connection, sql: &str| {
            conn.execute(sql, []).unwrap();
        };
        let start = || {
            let conn = tables();
            set(&conn, "UPDATE cars_now SET finish_status = NULL");
            (conn, PulseWatch::default())
        };
        let over = "UPDATE race_state SET phase = 'over'";
        let crossed = "UPDATE cars_now SET laps_completed = laps_completed + 1 WHERE is_player";

        let (conn, mut watch) = start();
        assert!(!sample(&conn, &mut watch).player_finished);
        set(&conn, crossed);
        assert!(!sample(&conn, &mut watch).player_finished, "still racing");
        set(&conn, over);
        assert!(
            !sample(&conn, &mut watch).player_finished,
            "the leader's flag"
        );
        set(&conn, crossed);
        assert!(sample(&conn, &mut watch).player_finished);
        set(&conn, "UPDATE race_state SET session_time_s = 700");
        assert!(sample(&conn, &mut watch).player_finished, "and stays so");

        // The leader takes the flag on the lap that brings it out
        let (conn, mut watch) = start();
        set(&conn, "UPDATE cars_now SET position = 1 WHERE is_player");
        sample(&conn, &mut watch);
        set(&conn, over);
        set(&conn, crossed);
        assert!(sample(&conn, &mut watch).player_finished);

        // Into the pits or stopped after it, they won't cross the line
        for ended in ["in_pit_lane = 1", "speed_kmh = 0"] {
            let (conn, mut watch) = start();
            set(&conn, over);
            sample(&conn, &mut watch);
            set(
                &conn,
                &format!("UPDATE cars_now SET {ended} WHERE is_player"),
            );
            assert!(sample(&conn, &mut watch).player_finished, "{ended}");
        }

        // A simulator that says it is believed
        let conn = tables();
        let mut watch = PulseWatch::default();
        set(&conn, over);
        set(&conn, crossed);
        assert!(!sample(&conn, &mut watch).player_finished);
        set(&conn, crossed);
        assert!(!sample(&conn, &mut watch).player_finished);
        set(
            &conn,
            "UPDATE cars_now SET finish_status = 'finished' WHERE is_player",
        );
        assert!(sample(&conn, &mut watch).player_finished);
    }

    #[test]
    fn quali_hot_lap_false_on_outlap_and_invalidated_true_on_clean_flying_lap() {
        let mut lap = FlyingLap::default();
        let mut at = |number, distance, in_pit| {
            lap.follow(Some(number), Some(distance), in_pit);
            lap.is_flying()
        };
        // iRacing's out lap has the next one's number
        assert!(!at(1, 100.0, true));
        assert!(!at(1, 900.0, false), "out lap");
        assert!(!at(1, 4900.0, false));
        assert!(at(1, 5.0, false), "flying");
        assert!(at(1, 4800.0, false));
        assert!(at(2, 10.0, false), "another");
        assert!(!at(2, 4700.0, true), "in");
        assert!(
            !at(3, 100.0, false),
            "and out again, the line crossed in the pits"
        );

        let mut lap = FlyingLap::default();
        lap.follow(Some(4), Some(4900.0), false);
        lap.follow(Some(5), Some(5.0), false);
        lap.behind_best(Some(0.8));
        assert!(lap.is_flying());
        lap.behind_best(None);
        assert!(lap.is_flying(), "no best lap yet");
        lap.behind_best(Some(9.0));
        assert!(!lap.is_flying(), "cooling down");
        // The line crossed again, the simulator starts the delta over
        lap.follow(Some(6), Some(5.0), false);
        lap.behind_best(Some(-0.1));
        assert!(lap.is_flying());
    }

    #[test]
    fn worst_repeated_corner_skips_traffic_affected_passes() {
        let conn = tables();
        // Also make Turn 1 slightly slower (+0.2 s) on laps 4 and 5, still behind Turn 2 (+0.5 s)
        conn.execute(
            "UPDATE corner_passes SET total_s = total_s + 0.2 WHERE vehicle_id = 1 \
             AND lap >= 4 AND turn_index = 1",
            [],
        )
        .unwrap();
        // Baseline fixture has Turn 2 half a second slower on laps 4 and 5 -> fires without traffic
        assert_eq!(
            worst_repeated_corner(&conn, 1, 5).unwrap().map(|c| c.turn),
            Some(2)
        );
        // Marking lap 5's Turn 2 pass as close traffic (< 1.5 s) suppresses Turn 2; Turn 1 is next
        conn.execute(
            "UPDATE corner_passes SET min_gap_ahead_s = 0.6, traffic_share = 0.8, \
             traffic_class = 'GT3' WHERE vehicle_id = 1 AND lap = 5 AND turn_index = 2",
            [],
        )
        .unwrap();
        assert_eq!(
            worst_repeated_corner(&conn, 1, 5).unwrap().map(|c| c.turn),
            Some(1)
        );
        // Marking Turn 1 on lap 4 and Turn 3 on lap 5 as traffic too leaves no repeated corner
        conn.execute(
            "UPDATE corner_passes SET min_gap_ahead_s = 1.2 WHERE vehicle_id = 1 \
             AND ((lap = 4 AND turn_index = 1) OR (lap = 5 AND turn_index = 3))",
            [],
        )
        .unwrap();
        assert!(worst_repeated_corner(&conn, 1, 5).unwrap().is_none());
        // Clear traffic (>= 1.5 s) keeps Turn 2 eligible
        conn.execute(
            "UPDATE corner_passes SET min_gap_ahead_s = 1.8 WHERE vehicle_id = 1 AND lap = 5 \
             AND turn_index = 2",
            [],
        )
        .unwrap();
        assert_eq!(
            worst_repeated_corner(&conn, 1, 5).unwrap().map(|c| c.turn),
            Some(2)
        );
    }

    #[test]
    fn pulse_sample_populates_class_leader_and_nearby_pack_rivals() {
        let conn = tables();
        // Add P5 (6 s behind, in pack) and P6 (22 s behind, outside fetch window)
        conn.execute_batch(
            "INSERT INTO cars_now (vehicle_id, is_player, vehicle_class, class_position, position, \
                 qualifying_position, lap, laps_completed, best_lap_s, race_gap_to_player_s, \
                 race_laps_to_player, track_gap_to_player_s, in_pit_lane, pit_stops, car_number, \
                 finish_status, speed_kmh, position_estimated) VALUES \
                 (5, 0, 'GT3', 5, 7, 8, 6, 5, 101.0, -6.0, 0, -6.0, 0, 0, '55', 'none', 200, 0), \
                 (6, 0, 'GT3', 6, 8, 9, 6, 5, 101.5, -22.0, 0, -22.0, 0, 0, '66', 'none', 200, 0);
             UPDATE cars_now SET race_laps_to_player = 0 WHERE vehicle_id = 4;",
        )
        .unwrap();
        let mut watch = PulseWatch::default();
        let sample = pulse_sample(&conn, &mut watch, 1, Some(&LAST), false)
            .unwrap()
            .unwrap();
        // Player is P3: class_leader is P1 (vehicle 4), on_lead_lap is Some(true)
        assert_eq!(sample.class_leader.as_ref().map(|r| r.vehicle), Some(4));
        assert_eq!(sample.on_lead_lap, Some(true));
        // Nearby pack rivals holds P5 (vehicle 5) only — excludes player (1), P2 (2), P4 (3), P1 (4), and >15s P6 (6)
        assert_eq!(sample.nearby_class_rivals.len(), 1);
        assert_eq!(sample.nearby_class_rivals[0].rival.vehicle, 5);
        assert_eq!(sample.nearby_class_rivals[0].class_position, 5);
        assert!(!sample.nearby_class_rivals[0].ahead);

        // When player is P2, class_leader is None (P1 is already rival_ahead)
        conn.execute_batch(
            "UPDATE cars_now SET class_position = 2 WHERE vehicle_id = 1; \
             UPDATE cars_now SET class_position = 3 WHERE vehicle_id = 2;",
        )
        .unwrap();
        let sample_p2 = pulse_sample(&conn, &mut watch, 1, Some(&LAST), false)
            .unwrap()
            .unwrap();
        assert!(sample_p2.class_leader.is_none());
    }
}
