## Simulator notes (LMU)

- **Setup:** `setup_now` names are `VM_*` (whole car) and `WM_*-W_FL`/`-W_FR`/`-W_RL`/`-W_RR` (per wheel). `step`, `min_step`, `max_step` and `saved_value` are populated: say "about" when quoting steps from an end.
- **Zero vs unreported:** LMU fills most columns, with `0` (not `NULL`) for absent controls, an AI car's unknown setting or many cars' `sliding_fraction` (all `0` = unreported).
- **Tyre heat:** surfaces cool on straights: judge `carcass_c`/`carcass_avg_c` vs `optimal_c`.
- **Damage:** `aero_damage` (overall), `suspension_damage` (worst wheel, ~1 Hz), `parts_detached` and `body_damage` are reported for the player; `engine_damage` and `transmission_damage` are NULL (unreported).
- **Gaps:** `car_ahead_id`/`car_behind_id` are unreported, so `on track ahead/behind` don't name the car.
- **Scales & event:** `virtual_energy <= 1` is a tank fraction; raw chassis/aero/turbo units are undocumented (compare relatively). `sessions_now`/`rules_now` come from LMU's web API: a race finishing on a track-time share has `finish='unknown'` and no length (say length unknown); text rules may be in the game's language.
