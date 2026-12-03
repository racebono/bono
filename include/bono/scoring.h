#pragma once

#include "bono.h"

// Simulator-independent scoring: the state of the session and the standings of
// every car. Like telemetry, each simulator converts its own data into these
// structs, fields it does not provide stay empty (NULL), and units follow the
// conventions in telemetry.h. Times are seconds; a time that is not set yet
// (no lap completed, no sector time) is NULL.
//
// Scoring is only written when it changes: each list entry is X(type, name,
// compared), and a new row is written when any `compared` column differs from
// the last row written. The other columns change on every update (clocks, gaps,
// distances), so they are stored with each row but never trigger one. `type` is
// f64, i64, boolean or string (the bono_opt_* types in bono.h).

// clang-format off
#define SIM_SESSION_COLUMNS(X)                                                                            \
    X(f64, session_time, false)                                                                           \
    X(f64, time_remaining, false)                                                                         \
    X(f64, time_of_day, false)               /* as reported by the simulator */                          \
    X(string, track, true)                                                                                \
    X(f64, track_length, true)               /* meters */                                                \
    X(string, session_type, true)            /* test, practice, qualifying, warmup, race */              \
    X(i64, session_number, true)             /* 1-based within its type, e.g. the second practice */     \
    X(string, phase, true)                   /* before_start, reconnaissance, grid_walk, formation_lap, countdown, green, full_course_yellow, stopped, over, paused */ \
    X(f64, session_end_time, true)           /* session time the session ends */                          \
    X(i64, max_laps, true)                                                                                \
    X(boolean, extra_lap, true)              /* the race goes on for an extra lap once its time has run out */ \
    X(f64, event_start_time_of_day, true)    /* seconds since midnight */                                 \
    X(i64, vehicle_count, true)                                                                           \
    X(i64, max_vehicles, true)                                                                            \
    X(string, full_course_yellow, true)      /* none, pending, pits_closed, pit_lead_lap, pits_open, last_lap, resume, race_halt */ \
    X(i64, sector_count, true)               /* timing sectors of the track; `sectors` holds the first BONO_MAX_SECTORS */ \
    X(i64, start_light, true)                                                                             \
    X(i64, red_lights, true)                                                                              \
    X(boolean, in_realtime, true)            /* the player is driving rather than in menus */             \
    X(string, player_name, true)                                                                          \
    X(string, server_name, true)                                                                          \
    X(string, online_role, true)             /* server, client, server_and_client */                      \
    X(boolean, fixed_setup, true)                                                                         \
    X(i64, game_build, true)                 /* the simulator's build, e.g. 14200; NULL if unread */      \
    X(f64, rain, true)                       /* 0-1 */                                                    \
    X(f64, raining, true)                    /* 0-1.5, LMU's web API's continuous rain; NULL when it didn't answer */ \
    X(f64, cloud_darkness, true)             /* 0-1 */                                                    \
    X(i64, cloud_coverage, true)             /* as reported by the simulator */                           \
    X(f64, ambient_temperature, true)                                                                     \
    X(f64, track_temperature, true)                                                                       \
    X(f64, wind_x, true)                     /* m/s, world coordinates; iRacing: x west, z south, as its heading's 0 is north */ \
    X(f64, wind_y, true)                                                                                  \
    X(f64, wind_z, true)                                                                                  \
    X(f64, wind_max_speed, true)             /* m/s, the weather system's maximum (ground) wind speed */  \
    X(f64, cloudiness, true)                 /* 0 clear - 1 dark, the weather system's general cloudiness */ \
    X(f64, track_wetness_min, true)          /* 0-1, on the racing line */                                \
    X(f64, track_wetness_max, true)                                                                       \
    X(f64, track_wetness_average, true)                                                                   \
    X(i64, track_grip_level, true)           /* as reported by the simulator */                           \
    X(i64, track_limits_steps_per_penalty, true)                                                          \
    X(i64, track_limits_steps_per_point, true)                                                            \
    X(f64, pit_speed_limit, true) /* m/s; applies in the pit lane only */ \
    X(f64, max_incident_points, true) /* points to a penalty or limit; see car_state.incident_points */ \
    X(string, pit_window_status, true)       /* the player's: disabled, closed, open, stopped, completed */   \
    X(i64, pit_window_start_lap, true)       /* the window, in laps-based sessions */                       \
    X(i64, pit_window_end_lap, true)                                                                      \
    X(f64, pit_window_start_time, true)      /* the window, in session time, in timed sessions */          \
    X(f64, pit_window_end_time, true)   

#define SIM_STANDING_COLUMNS(X)                                                                           \
    X(f64, session_time, false)                                                                           \
    X(i64, vehicle_id, true)                 /* the same id as telemetry.vehicle_id */                    \
    X(boolean, is_player, true)                                                                           \
    X(string, driver, true)                                                                               \
    X(string, vehicle, true)                                                                              \
    X(string, vehicle_class, true)                                                                        \
    X(string, team, true)                                                                                 \
    X(string, car_number, true) /* text: 007 is not 7 */ \
    X(f64, vehicle_width, true) /* meters; see the assumption where a simulator fills it */ \
    X(f64, vehicle_length, true) \
    X(string, front_tire_compound_name, true) /* the simulator's name, car-specific */ \
    X(string, rear_tire_compound_name, true) \
    X(i64, position, true)                   /* overall, 1-based */                                       \
    X(i64, class_position, true) /* within its class, 1-based: reported by the simulator, or calculated from position and vehicle_class */ \
    X(i64, qualifying_position, true)                                                                     \
    X(i64, laps_completed, true)                                                                          \
    X(i64, sector, true)                     /* zero-based, as in telemetry */                            \
    X(string, finish_status, true)           /* none, finished, dnf, dnq, dns, disqualified */            \
    X(f64, lap_start_time, true)             /* session time the current lap started */                  \
    X(f64, last_lap_time, true)                                                                           \
    X(f64, best_lap_time, true)                                                                           \
    X(i64, laps_behind_leader, true)                                                                      \
    X(i64, laps_behind_next, true)                                                                        \
    X(i64, pit_stops, true)                                                                               \
    X(string, mandatory_pit_stop, true)      /* none, unserved_two_tires, unserved_four_tires, served */          \
    X(i64, penalties, true)                  /* outstanding */                                            \
    X(string, penalty_type, true) /* reported penalty type; reason applies to this type only */ \
    X(string, penalty_reason, true) /* normalized reason when known */ \
    X(boolean, penalty_drive_through_active, true) /* pending; NULL when not reported or absent */ \
    X(f64, penalty_stop_and_go_seconds, true) /* required stationary duration, seconds */ \
    X(boolean, penalty_pit_stop_active, true) /* pending; NULL when not reported or absent */ \
    X(f64, penalty_time_seconds, true) /* time adjustment, seconds */ \
    X(f64, penalty_slow_down_seconds, true) /* time remaining to give back, seconds */ \
    X(string, simulator_metadata, true) /* JSON object keyed by simulator identifier; source-specific codes/values, not portable semantics */ \
    X(boolean, pit_service_preparing, true) /* crew preparing service */ \
    X(boolean, pit_service_penalty_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_penalty_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_driver_change_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_driver_change_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_refuel_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_refuel_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_front_tires_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_front_tires_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_rear_tires_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_rear_tires_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_body_repair_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_body_repair_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_front_wing_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_front_wing_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_rear_wing_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_rear_wing_active, true) /* work currently underway; not completion */ \
    X(boolean, pit_service_suspension_selected, true) /* requested work only; not completion */ \
    X(boolean, pit_service_suspension_active, true) /* work currently underway; not completion */ \
    X(f64, pit_total_duration, true) /* seconds; snapshot, not clearance to leave */ \
    X(f64, pit_elapsed_time, true) /* seconds; snapshot, not clearance to leave */ \
    X(f64, pit_min_duration_total, true) /* seconds; snapshot, not clearance to leave */ \
    X(f64, pit_min_duration_left, true) /* seconds; snapshot, not clearance to leave */ \
    X(boolean, in_pits, true)                                                                             \
    X(string, pit_state, true)               /* none, requested, entering, stopped, exiting */            \
    X(boolean, in_garage, true)                                                                           \
    X(f64, pit_lap_distance, true)           /* meters around the lap where the car's pit box is */       \
    X(string, control, true)                 /* player, ai, remote, replay */                             \
    X(string, phase, true)                   /* the car's own phase: the session phases plus after_formation, under_yellow, under_blue */ \
    X(string, flag, true)                    /* the flag shown to the car: green, blue, black, white, checkered */ \
    X(boolean, under_yellow, true) /* iRacing: the local yellow shown to the car, as it has no sector yellows; the spotter falls back to the player's */ \
    X(boolean, lap_counts, true)                                                                          \
    X(boolean, lap_time_counts, true)                                                                     \
    X(boolean, scored, true)                                                                              \
    X(boolean, headlights, true)                                                                          \
    X(boolean, drs_active, true)                                                                          \
    X(boolean, push_to_pass_active, true) \
    X(i64, attack_mode, true)                /* as reported by the simulator */                           \
    X(f64, time_behind_leader, false)                                                                     \
    X(f64, time_behind_next, false)                                                                       \
    X(f64, lap_distance, false)              /* meters around the lap */                                  \
    X(f64, time_into_lap, false)             /* estimated */                                              \
    X(f64, estimated_lap_time, false)                                                                     \
    X(f64, fuel_fraction, false)             /* fuel or battery left, 0-1 */                              \
    X(f64, lateral_position, false)          /* meters from the approximate track center line */          \
    X(f64, track_edge, false)                /* meters from the center line to the edge on the car's side */

// One timing sector of the session, in the `session_sector` table.
#define SIM_SESSION_SECTOR_COLUMNS(X)                                                                     \
    X(boolean, local_yellow, true)           /* sectors numbered as in telemetry */

// One car's time in one timing sector, in the `standing_sector` table. Each is the sector on its own,
// never cumulative from the line.
#define SIM_STANDING_SECTOR_COLUMNS(X)                                                                    \
    X(f64, last_lap, true)                   /* on the last lap */                                        \
    X(f64, best_lap, true)                   /* on the best lap */                                        \
    X(f64, best, true)                       /* the best of any lap */                                    \
    X(f64, current_lap, true)                /* on the lap in progress, once the car is past the sector */
// clang-format on

// The most timing sectors kept. A track with more keeps its true count in `sector_count`, and its
// first BONO_MAX_SECTORS sectors.
#define BONO_MAX_SECTORS 16

#define SIM_DECLARE_SCORING_FIELD(type, name, compared)                          bono_opt_##type##_s name;

typedef struct bono_session_sector {
  SIM_SESSION_SECTOR_COLUMNS(SIM_DECLARE_SCORING_FIELD)
} bono_session_sector_s;

typedef struct bono_standing_sector {
  SIM_STANDING_SECTOR_COLUMNS(SIM_DECLARE_SCORING_FIELD)
} bono_standing_sector_s;

// The state of the session, in the `session` table.
typedef struct bono_session_info {
  SIM_SESSION_COLUMNS(SIM_DECLARE_SCORING_FIELD)

  // Sector by sector from the line; the first `sector_count` (at most BONO_MAX_SECTORS)
  // are written, to `session_sector`.
  bono_session_sector_s sectors[BONO_MAX_SECTORS];
} bono_session_info_s;

// The standing of one car, in the `standings` table.
typedef struct bono_standing {
  SIM_STANDING_COLUMNS(SIM_DECLARE_SCORING_FIELD)

  // Sector by sector from the line; as many as the session's `sector_count` are written, to
  // `standing_sector`.
  bono_standing_sector_s sectors[BONO_MAX_SECTORS];
} bono_standing_s;

#undef SIM_DECLARE_SCORING_FIELD
