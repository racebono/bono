## stints
`stints` (1 row/car/stint, past and current; pit stop at line between in/out laps or driver swap starts a stint; leaving garage isn't one; current stint is `cars_now.current_stint_id`, join ids within a query):
- `stint_id` `vehicle_id` `stint_number` `driver_id` `start_reason`(`first seen`/`pit stop`/`driver change`/`pit stop and driver change`) `start_from_s` `start_to_s` `start_standing_id` `start_lap` `end_lap` `laps_complete`
- `baseline_laps` `baseline_source`(`this stint`/`this driver`/`any driver` — note if partly another driver's — `saving laps (estimated)`, or `earlier session`, named in `baseline_session`) `baseline_session` `avg_lap_s` `pace_trend_s_per_lap` `fuel_per_lap_l` `energy_per_lap_pct` (green-lap averages, not this lap)
- Projection as of `calculated_at_s` (compare `race_state.session_time_s`; ended stints hold history): `lap_fraction` `fuel_l` `fuel_laps_left` `fuel_runs_out_lap` `tank_capacity_l` `energy_left_pct` `energy_laps_left` `energy_runs_out_lap` `game_fuel_per_lap_l` `game_energy_per_lap_pct` `limited_by`(fuel/energy) `laps_left` `last_full_lap` `laps_needed`(incl post-flag lap) `laps_needed_source` `margin_laps`(no-stop verdict) `save_pct_needed`(set when short) `stops_needed`(full-tank stops at this pace) `fuel_to_finish_l` `fuel_deficit_l` `energy_to_finish_pct` `energy_deficit_pct` (all NULL outside races). `*_to_finish_*` = total from now to flag; `*_deficit_*` = total to add across remaining stops; leave-with target = remaining laps from pit lap * per-lap use. Pilot-given race length overrides recorded one (compare `laps_left`).

## strategy_now
`strategy_now` (LMU; strategy engine's latest read, empty until ready; `kind`, `rank`, `subject`, `vehicle_id`, `summary` in words, `at_s`):
- `calibration` (1 row, `subject='us'`): `use_per_lap` `use_unit`(`L`/`% energy`) `laps_to_floor`(this tyre set left) `residual_s`(recent laps vs fit) `damage_s`(s/lap damage cost) `lane_loss_s`
- `pace` (1/compound, `subject`=compound): `lap_s` `lap_sd_s`(clear fresh lap) `laps_to_floor`(fresh set life)
- `search` (races, 1 row): `subject`(last restart cause) `at_s`(race state session time)
- `plan` (races, best first by `rank`, `subject`=move, `vehicle_id`=rival answered): `position`(mean class) `position_p10` `position_p90` `time_s` `dry_pct` `lead_position` `lead_position_err` `lead_s` `lead_err_s`(vs next-ranked; NULL on last; lead within error = no real difference) `held_for`(restarts led; 0 others) `stop_lap`(next stop after move). Plans are simulated estimates, not guarantees.
- `rival` (races, 1/class rival, `vehicle_id`): next stop under top plan `stop_lap`(median) `stop_lap_p10` `stop_lap_p90` `stop_pct` `stop_compound` `surprise_pct`(likelihood of stop just made)

## weather_now
`weather_now` (LMU; 1 row once water is followed):
- `rain_level`(sim step: 0, 0.05, 0.15, 0.30, 0.50, 1.00) `raining`(LMU web API 0-1.5; NULL if unavailable) `water`(model water; first wetness step at 1) `wetness_step_pct` `track_c` `dew_point_c`(from forecast)
- Latest change (NULL before any): `forecast_score` `plan_score`(0-1 unlikeliness vs forecast/scenarios) `label` `computed_at`
- Drawn at player lap start (NULL before first): `rain_in_10_min_pct` `rain_in_30_min_pct` `dry_in_30_min_pct` `median_wetness_in_30_min_pct`

## forecast_now
`forecast_now` (1 row/forecast point; empty if unreported): `session_type` `is_current_session` `session_fraction` `minutes_from_now`(<0 passed; NULL upcoming/pre-green) `part_of_session` `sky` `sky_text` `rain_chance_pct` `air_c` `humidity_pct` `wind_speed_kmh` `wind_direction`.

## sessions_now
`sessions_now` (1 row/event session in order; empty if unreported):
- `session_type` `session_number` `name` `status`(`done`/`current`/`upcoming`/`unknown`; no `current` row if current session unlisted) `length_min` `length_laps`(NULL none/unknown) `finish`(`time`/`laps`/`time_then_laps`/`first_of_time_and_laps`/`unknown`) `time_left_min`(current only) `skipped` `start_time_of_day` `track_rubber` `compound_change_required`
- Upcoming-race full-tank plan (already under event multipliers; never reapply): `expected_laps` `pace_s` `fuel_per_lap_l` `energy_per_lap_pct` `fuel_to_finish_l` `energy_to_finish_pct` `tank_capacity_l` `stops_needed` `plan_source`(e.g. `qualifying 1, 4 green laps`, `race length unknown`, `no green laps yet`)

## rules_now
`rules_now` (event settings): `name`(e.g. `fuel_use_multiplier`, `tire_wear_multiplier`) `session_type`(NULL=whole event) `value`(game wording incl. unit, e.g. `×2`).

## earlier_laps
`earlier_laps` (player's complete laps from earlier sessions, oldest first; never in `lap_stats`): `session_type` `session_number` `this_session`(1=earlier part of current session before restart/replay/rejoin) `car`(plans use current car only) `lap` `time_s` `complete` `green` `invalid` `pit` `fuel_used_l` `energy_used_pct` `wetness_avg_pct` `track_c` `compound` `observed_coast_save_pct` `observed_short_shift`.

## earlier_lap_wheel_stats
`earlier_lap_wheel_stats` (player's tyres, 1 row/wheel of each lap in `earlier_laps` that had tyre figures; `lap_wheel_stats` is the current session's alone and empty after a session change): `session_type` `session_number` `this_session` `car` `lap` (join `earlier_laps` on these) and `lap_wheel_stats`' `wheel` `wheel_name` `life_start_pct` `life_end_pct` `surface_avg_c` `surface_peak_c` `inner_avg_c` `middle_avg_c` `outer_avg_c` `carcass_avg_c` `optimal_c` `pressure_avg_kpa` `brake_avg_c` `brake_peak_c` `grip_force_avg_n`.

## sectors_now
`sectors_now` (1 row/car/timing sector, individual sector times): `vehicle_id` `sector`(1..`sector_count`) `last_lap_s` `best_lap_s` `best_s`(best of any lap) `current_lap_s`.

## lap_sector_stats
`lap_sector_stats` (complete laps with official sector time; join `lap_stats` on `vehicle_id, lap`): `vehicle_id` `lap` `sector`(from 1) `time_s`.

## fuel_save_now
`fuel_save_now` (per-lap lift-and-coast profile, capability gate, and empirical short-shift model; empty until a clean player lap completes):
- `kind`(`summary`/`zone`) `rank`(0 for summary, 1+ cheapest zone first) `turn_index` `turn_name` `brake_start_m` `max_lift_m` `max_save_pct` `cost_s_per_pct` `coast_c0` `coast_c2` `motor_map_advice` `short_shift_knee_rpm` `last_coast_save_pct` `last_short_shift` `summary`.

## fuel_plan_now
`fuel_plan_now` (LMU races; 1 row owned by the strategy engine, updated on every refresh; fast enough for `schedule` conditions):
- `at_s`(search root session time) `root_lap` `uses_energy`(1=VE %, 0=fuel L) `push_burn`(calibrated push burn/lap) `nominal_laps_to_flag`(integer remaining laps at `root_lap`) `extra_lap_prob`(0–1 share of simulated races needing +1 lap) `nominal_save_pct` `extra_lap_save_pct` `active_target`(resolved driver fuel order) `live_level`(current fuel L or VE %) `live_push_margin_laps`(positive = spare laps at push burn vs nominal laps to flag) `exit_level_to_finish`(leave-with target for boxing at end of `root_lap`, sized at next stint's planned burn).
