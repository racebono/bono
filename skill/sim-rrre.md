## Simulator notes (RaceRoom)

- **Surface:** `wheels_now.surface_type = 0` means paved (wetness unknown), not guaranteed dry.
- **Tyres & damage:** `core_c` and `carcass_c` are NULL; `brake_optimal_c` is reported. Player mechanical damage (`engine_damage`, `transmission_damage`, `aero_damage`, `suspension_damage`) is reported; `body_damage` and `parts_detached` are NULL.
- **Rivals, forecast & setup:** rivals' `telemetry_wheel` and `car_state` are NULL (timing, gaps, speed, position, heading, course, virtual energy are reported). `gap_car_*`, `forecast_now`, `setup_now` and `setup_changes` are unreported: use cockpit settings in `cars_now`.
- **Pit menu & event:** pit menu changes and stop requests aren't supported (say so if asked). `sessions_now` lists races only (no `current` row in practice/qualifying); `rules_now` has only fuel/tyre multipliers (`off` = none).
