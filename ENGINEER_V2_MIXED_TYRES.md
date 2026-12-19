# Engineer v2: mixed tyre stops

Status: draft for the pilot's approval (2026-12-09). Extends `ENGINEER_V2_STRATEGY.md`, whose v1
scope (`ENGINEER_V2_STRATEGY.md:69-72`) deferred weekend tyre allocations, 2-tyre changes, used
tyres and mixed front/rear compounds. On approval that scope line points here, and the deferred
item leaves `ENGINEER_V2.md`'s revisit list.

## Intent

The strategy engine (`src/engineer/strategy/`) treats every stop as four new tyres of one compound
or keeping all four: `PitServiceChoice { compound, change_tyres }` (`src/engineer/strategy.rs:49-58`),
with the root's sets built at `search.rs:408-433`. In a real LMU race (`D:\LMUData\v2-5\telemetry.db`,
Monza, Hypercar) 2 new dry tyres were left of a 10-tyre weekend allocation. The engine could weigh
only a new set (impossible, and since `f13a515f` filtered out by `worker.rs:514-520`) or keeping
the set. The real options, 2 new fronts with the rears kept or used qualifying tyres, it couldn't
see. The pilot made such a stop on lap 22: 2 new fronts and 2 used rears (`RL 77→88%`,
`RR 80→89%`).

Tracks also load corners unevenly, and losing grip at a heavily loaded corner costs more lap time
than at a lightly loaded one. At Monza our FL wore 28.7% over Race 1 against the FR's 13.1% (RL
24.9%, RR 21.9%), and Imola's LMP2 recording has 23 right-side (FR+RR) stops. The engine should
weigh any per-corner stop on those asymmetric effects, from a set that may already be mixed.

## Goals

- **Any per-corner stop the pit menu offers:** 2 fronts, 2 rears, one side, a single corner (a
  puncture), different compounds per corner (front/rear or left/right), used garage tyres, new and
  used together; and a car already running a mixed set.
- **Per-corner tyre state for every car** in the simulator: compound and laps per corner, and for
  us tread per corner.
- **Corner asymmetry from our own telemetry:** how fast each corner wears (the wear ratio `r_c`)
  and how much its grip matters to lap time (the pace weight `w_c`, from a new per-corner force
  column in `lap_wheel_stats`).
- **LMU's weekend allocation respected inside every simulated race** (`new_tyres_left`), with used
  tyres from the garage as an alternative.
- **Root move count near today's:** at most `MAX_MIXED_PLANS` (2) moves more than today's list,
  and fewer or none when the allocation rules new sets out. Today's cost is 1.44 ms per simulated
  race with 3–8 moves per root in Race 5 (measured after `1609a91e`), and grows with the moves.
- **A mixed choice carried end to end:** strategy move → analyst (`score_custom_plan`,
  `pit_setup.tyres_by_corner`) → autopit → LMU's `FL/FR/RL/RR TIRE` rows.

## Non-goals

- **Rival partial stops, rival used tyres, rival allocations.** LMU hides rival wear online
  (`tire_wear` stuck at 1.0, `ENGINEER_V2_STRATEGY.md:105`), so a rival's stop stays all four or
  none, from unlimited new sets, as today.
- **Wet and dry tyres on one car as an engine-generated move.** The analyst may still ask the
  engine to score one.
- **A handling or balance penalty for mismatched corners.** No recording has the mixed laps to fit
  one, and a hand-set penalty would block real options such as `v2-5`'s Hard fronts with Medium
  rears. Cold-tyre warmup on partial stops is handled proportionally per corner via
  `CornerTyre.warmup_deficit_c` weighted by `CornerModel.weight` (`g · Σ w_c · D_c`, reset on both
  new and used garage tyres, with `stop_time_s` unchanged).
- **Corner calibration from Bono Cloud history.** This weekend's laps only, in this version.

## Anti-goals

- **Matched-set answers changing.** Four corners of one compound at one age must give today's lap
  time, wear, stop time and moves exactly (the invariant, Design §3). Shifting existing matched-set
  calls without a measured reason is a failure even if mixed stops work.
- **Case-by-case branches** such as "2 new left ⇒ fronts". Every mixed plan comes from the general
  enumeration and the same lap-time model; held-out wrench scenarios are never tuned against
  (`ENGINEER_V2.md`).
- **Blocking the UI thread** (`AGENTS.md`). All new work runs on the strategy worker's thread or
  the derived thread, as today.

## Constraints and checked facts

LMU, verified live by the pilot on 2026-12-09 (8-tyre qualifying; captured responses in the
earlier session's scratchpad `lmu\` folder, `garage_*`, `track_*`, `stop_*`):
- **New dry tyres are counted one by one.** `GET http://localhost:6397/rest/garage/UIScreen/TireManagement`
  gives `tireInventory.{newTires, maxAvailableTires}`, the weekend pool without wets. `newTires`
  went 8 (garage) → 4 after driving out → 2 after a fronts-only stop. Used tyres and wets don't
  count. Already read as `PitService::new_tyres_left` (`src/sim/lmu/pit.rs:157-198`), refreshed in
  `worker.rs:478-512` and published as `CalibrationSnapshot.new_tyres_left`
  (`calibration.rs:1205-1207`).
- **The menu lists each corner's tyres, used ones with tread.** `receivePitMenu`'s
  `FL/FR/RL/RR TIRE` rows are parsed into `PitMenu.corners[c].tyres` (`src/sim/lmu/pit.rs:350-377`,
  `src/sim/pit.rs:93-145`). They still offer new slicks when too few are left, so
  `new_tyres_left`, not the menu, bounds new dry tyres. (The tyre screen's per-corner
  `tireInvGarageOptions.tireOptions` does account for the menu's other selections; this design
  doesn't need it.)
- **At most one used tyre per compound per corner is offered,** the best: the tyre screen's
  `tireInventory.bestConditionsUsed` is a compound × corner grid (Medium `[90, 96, -1, -1]` after
  the fronts-only stop). **Tyres taken off come back as used options on their own corners:** after
  that stop, `receivePitMenu` listed FL 90% and FR 96% (captured `stop_rest_garage_PitMenu_receivePitMenu`).
  Both are observed, not documented.
- **The strategy worker reads the menu** at the session's start, after our stop
  (`OurStopFinished`) and on `PitMenuChanged` (`worker.rs:369`, `380`, `431-432`), and keeps only
  its compound names (`menu_compounds`, `worker.rs:246`, built at `worker.rs:770-793`).
- **Qualifying and race share one pool**; practice doesn't; wets are free.
- **Per-corner writes already work:** `CornerMap<TyreRequest>` (`src/sim/pit.rs:167-195`), checked
  per corner against the menu, used tyres picked by tread (test `fit_new_and_used`,
  `src/sim/pit.rs:757`), iRacing's one-compound rule enforced (`src/sim/pit.rs:350-375`).

Recordings (read-only):
- **Tyre time is proportional to corners changed.** In `D:\LMUData\stops\02-lmp2-2h-dry\telemetry.db`,
  23 two-tyre (FR+RR) stops had a median 9.61 s of tyre time (stationary less fill time) against
  19.30 s for 45 four-tyre stops (measured earlier in this design thread). `offline.rs:1140`
  already scales by `wheels / 4`.
- **A used tyre takes a full corner change**: the `v2-5` lap-22 stop (2 new + 2 used) took about
  four corners' time (earlier in this thread).
- **Per-corner forces are recorded for our car** (`telemetry_wheel.lateral_force`,
  `longitudinal_force`, `tire_load`; `include/bono/telemetry.h:209-211`). Monza, `v2-5`, our laps
  3–20 out of the pit lane, every 7th row: mean `hypot(F_lat, F_lon)` FL 3,417 N, FR 2,242 N,
  RL 4,639 N, RR 3,939 N, shares 0.240 / 0.157 / 0.326 / 0.277.
- **Rivals' per-wheel compound is recorded** as an index (`telemetry_wheel.tire_compound`, copied
  to `wheels_now.compound`, `derived.rs:180-188`, `derived.rs:7744`), beside the standings' axle
  names `front_tire_compound_name` / `rear_tire_compound_name`. Our car ran Hard fronts with Medium
  rears in `v2-5` (`standings`).

Engine:
- **`log(lap_time)` is linear in each compound's pace and tyre-age terms** (`Layout::log_offset`,
  `calibration.rs:2033-2055`); the mixed-set lap time below rests on that.
- **Documented behaviour only** (`AGENTS.md`). LMU documents neither its web API nor how its
  compound-change rule treats partial sets. The code keeps reading the real menu at the root and
  after every stop; what the simulator assumes about later stops (tyres taken off returning, the
  debt per corner) is a model choice checked against the next real read (§6).

## Approaches considered

1. **A: per-corner state, wear-ratio weights, fixed move templates.** Pace weights taken from each
   corner's wear rate; root moves from a fixed list (fronts, rears, two most-worn corners, one
   corner, 4 used, new + used). **Trade-off:** least code, no new column; but wear stands in for
   grip importance (a traction-loaded rear that wears little is underweighted), and plans outside
   the templates (Hard FL with Medium elsewhere, 3 corners) are never seen.
2. **B: per-corner state, force-share pace weights, closed-form pre-screen over every legal plan.**
   *(Picked by the pilot, with the force column added; the earlier draft's hand-set mismatch
   penalty dropped.)* **Trade-off:** finds any corner/compound/used mix and keeps Monte Carlo's move
   count bounded; costs a new `lap_wheel_stats` column and a pre-screen that ranks plans without
   traffic, so a plan whose edge is track position can be screened out (mitigated by keeping one
   plan per number of corners changed, §7).
3. **C: axle model (front/rear) plus a single-corner puncture override.** **Trade-off:** smallest
   state and move count, but can't express left/right asymmetry, which Monza (FL 28.7% vs FR 13.1%)
   and Imola (23 FR+RR stops) show matters.

## Design

### 1. Tyre state

`CarSimState` (`simulator.rs:82-114`) replaces `compound`, `tyre_age_laps`, `wear_left_pct`,
`tire_flat` and `wheel_detached` with `tyres: [CornerTyre; 4]`, ordered FL, FR, RL, RR as
`Corner as usize` in `src/sim/pit.rs`:

```rust
pub struct CornerTyre {
    pub compound: Compound,
    /// Laps this corner's tyre has run, in today's `tyre_age_laps` units; a used tyre starts at its
    /// equivalent laps (§4)
    pub laps: f64,
    /// Ours only: tread left (%)
    pub tread_pct: Option<f64>,
    pub flat: bool,
    pub detached: bool,
}
```

- **Ours at the root:** each corner's laps since that corner last changed, plus the laps its tyre
  started with (§4's formula on the out lap's `life_start_pct`: 0 for a new tyre); tread from
  `wheels_now.life_left_pct`; flat/detached per wheel. A corner changed at a stop when its
  `lap_wheel_stats.life_start_pct` rises across it (per wheel, as `feed.rs`'s `NEW_SET`,
  `feed.rs:42-54`, detects a set today), its axle's compound changes, or its flat or detached
  wheel clears. A used tyre of the same compound with less tread than the one taken off shows none
  of these and is missed; that case is rare, as such a swap gains nothing.
- **Rivals at the root:** all four corners share today's inferred tyre age (`RivalSeed`,
  `simulator.rs:1122-1220`). Each wheel's compound comes from `wheels_now.compound` (an index),
  named through the car's own axle names: the index on its front wheels is
  `front_tire_compound_name`, on its rear wheels `rear_tire_compound_name`; an index matching
  neither takes its own axle's name.
- **The compound debt:** `must_change_compound: bool` becomes `must_change_off: [Option<Compound>; 4]`,
  per corner the compound it must move off (§6); all `None` when nothing is owed.
- **Wet or dry for the whole car** (fuel use, `use_per_lap` takes `compound.wet`): from any corner,
  as the engine never mixes them (§6).

`PitServiceChoice` (`strategy.rs:49-58`) becomes:

```rust
pub struct PitServiceChoice {
    /// Per corner, FL FR RL RR: `None` keeps the corner's tyre
    pub tyres: [Option<TyreFit>; 4],
    pub fuel: FuelTarget,
    pub repair_bodywork: bool,
}
pub struct TyreFit {
    pub compound: Compound,
    /// `Some(tread)` for a used tyre from the garage, `None` for a new one
    pub used_tread_pct: Option<f64>,
}
```

with `PitServiceChoice::new_set(compound)`, `keep()`, `corners_changed()` and one `tyres_text()`
(§8). It has the shape of bono-web's `tyres_by_corner` corner, `{ compound, used, tread_pct }`.

### 2. Corner calibration

**New column** `lap_wheel_stats.grip_force_avg_n REAL`: the lap's mean of
`sqrt(lateral_force² + longitudinal_force²)` for that wheel, computed in `lap_heat`
(`src/engineer/tool.rs:3020-3058`, `WheelHeat` at `tool.rs:2993`), added to the schema
(`derived.rs:106-112`) and the insert (`derived.rs:3687-3705`). NULL where a sim doesn't record
forces. Listed wherever the analyst reads the table's columns (`analyst/prompt.rs:56`,
`answer/hard.md:69`).

**`LapRow`** (`calibration.rs:78-139`) gains `wheel_wear_pct: [Option<f64>; 4]` (each wheel's
`life_start_pct − life_end_pct`) and `wheel_force_n: [Option<f64>; 4]`, ours only, read beside
`wear_pct` in `feed.rs` (`feed.rs:663`) and in the offline replay query (`feed/replay.rs:125`).

From our green, clean laps (the filter `fit_wear` uses, `calibration.rs:1857`), the fit derives
three per-corner vectors:

- **Pace weight `w_c`:** the corner's share of the four wheels' `grip_force_avg_n`, averaged over
  laps with all four present, shrunk toward 0.25: `w_c = (n·share_c + 5·0.25) / (n + 5)`, n those
  laps. `Σ w_c = 1`. It encodes the assumption that losing grip at a corner costs lap time in
  proportion to the share of the car's tyre force that corner carries. Monza: 0.240 / 0.157 /
  0.326 / 0.277.
- **Wear ratio `r_c`:** the corner's wear on a lap ÷ the most-worn corner's on that lap, averaged
  over laps weighted by the most-worn corner's wear, pooled across compounds, shrunk toward 1 by 5
  pseudo-laps, then rescaled so the largest is exactly 1. That keeps today's fitted rate the
  most-worn corner's (`our_wear_pct_per_lap`, `calibration.rs:1345-1347`, unchanged), so corner c
  on compound k wears `W_k(wetness) · r_c` per lap and a matched set reaches the floor when it
  does today. The prior of 1 errs toward the floor arriving early. Monza Race 1: 1.00 / 0.46 /
  0.87 / 0.76.
- **Laps with different compounds on the car** are left out of both wear fits (`r_c` and
  `fit_wear`'s `W_k`, `calibration.rs:1843-1873`): today's `fit_wear` books the most-worn wheel's
  wear on `front_compound` (`calibration.rs:1857-1860`), which on a Hard-front/Medium-rear lap
  would charge a Medium rear's wear to Hard. Laps after a partial stop on one compound stay in, as
  a lap's wear per corner doesn't depend on the tyre's age in this model (nor in today's). Mixed
  laps still enter the lap-time fit (§3).
- **Grip-age rate `ρ_c = r_c / Σ_d w_d·r_d`:** each lap ages corner c's grip by `ρ_c` laps. The
  weighted mean is 1, so a matched set ages one lap per lap, as today. Monza: 1.24 / 0.57 / 1.08 /
  0.95.

Rivals use our `w_c` (same track) and `ρ_c = 1` (their wear is hidden).

### 3. Lap time

Today a lap's `ln T(k, a) = level + pace(k, wetness) + slope(k, wetness)·a + load + temperature + …`
for compound k at tyre age a. A mixed set's is the pace-weighted mean over corners:

```
ln T = Σ_c w_c · ln T(k_c, a_c),   a_c = ρ_c · laps_c
```

Since `Σ w_c = 1`, the terms every corner shares (level, load, temperature) count once, and since
`ln T` is linear in age, corners of one compound collapse: `T = Π_g T(k_g, ā_g)^{W_g}` over the
distinct compounds g, with `W_g = Σ_{c∈g} w_c` and `ā_g = Σ_{c∈g} w_c a_c / W_g`. That is one
`lap_time_s` call per distinct compound: one for a matched set, two for a front/rear split.

**Invariant:** four corners of compound k at `laps` L give `ā = Σ w_c ρ_c L = L`, so the lap time is
today's `lap_time_s` exactly, whatever `w` and `r` are. Unit-tested.

**Fit:** `LapConditions` (`calibration.rs:1126-1137`) carries the corners; `log_offset` sums
`w_c·(pace(k_c) + slope(k_c)·a_c)`, so a mixed-set lap enters the ridge fit as fractional design
entries and the solve stays linear. Our laps take per-corner compounds from `lap_stats`'
`front_compound`/`rear_compound` and per-corner laps from per-wheel changes; rivals' laps fit as
today.

**Look-ahead:** `PaceSums::stint_s` (`simulator.rs:496-507`) takes an age rate,
`over(fresh) + (a − ρ·from)·over(age) + ρ·over(age_k) + load terms`, and a mixed set's stint is
`Σ_c w_c · stint_s(k_c, a_c, ρ_c)` with the load terms once. That's an arithmetic blend in seconds
of the geometric blend above; the two differ at second order, as the tyre terms are a few percent
of a lap.

**Worked example** (illustrative: Monza's `w` and `r` above, a set 20 laps old). Grip ages are FL
24.8, FR 11.3, RL 21.5, RR 18.9 (weighted mean 20.0). After two new tyres the weighted grip age is
7.0 for the left side (FL+RL), 7.7 for the rears, 12.3 for the fronts and 13.0 for the right side,
so on pace a left-side pair beats new fronts by 5.3 laps of age.

### 4. Wear, the floor and used tyres

- **Each lap** corner c's tread falls by `W_{k_c}(wetness) · r_c` (replacing `simulator.rs:1929-1931`).
- **The floor:** any corner at `WEAR_FLOOR_PCT` (10%, `calibration.rs:1071`) forces a stop that
  changes at least that corner; today the most-worn tyre forces a whole set. `laps_to_wear_floor`
  (`simulator.rs:1048-1064`) runs per corner, and a set's limit is its first corner's.
- **A used tyre** with tread T on corner c starts at `laps = (100 − T) / (W_k(dry) · r_c)`, the laps
  that corner would take to wear it that far, and `tread_pct = T`. Dry, as garage used tyres come
  from dry running. The same formula sets a used tyre's starting laps at the root (§1) and in the
  lap-time fit's tyre ages (`tyre_laps`, `calibration.rs:2244-2263`, made per corner).
- **Running out of tyres counts as running dry** *(decided with the pilot, 2026-12-09)*. When one
  of our corners would fall below the floor on the next lap and no tyre of the car's kind (dry or
  wet) is left that would last a lap above the floor there (no new one within the inventory, no
  used one in that corner's pool), our race ends as it does when the fuel runs out: the lap sets
  `ran_dry` (`simulator.rs:1802-1816`), so the outcome takes the DNF place
  (`class_size + DNF_PENALTY_PLACES`, `search.rs:789-791`) and counts against the run-dry gate
  (`max_run_dry_prob` 1.5%, `search.rs:71`, `983`). The outcome records which ran out, fuel or
  tyres, so `strategy_now` can say why a move is gated. The closed form prices a plan reaching that
  point as not finishing (`f64::INFINITY`, as it does a kept set past its floor today,
  `simulator.rs:982-984`), and the root keeps staying out legal in that state so it always has a
  move to rank. Today's code instead keeps the set by accident: with no fits, `best_now` returns
  `(INFINITY, None)` and `service(None)` keeps it (`simulator.rs:882`, `1006`).
- **Wets don't cover for missing dry tyres on a dry track.** Wets are free and unlimited, so
  fitting them would always dodge running out. When the look-ahead skips its weather draws (dry
  track, no rain chance left in the forecast: `SharedLookahead.skipped_weather_draws`,
  `simulator.rs:284-287`), wets aren't a fit for our car in `DefaultPolicy` or the closed form's
  stops; while rain is possible they stay candidates, as today. The root's moves are as today (a
  new wet set stays among them and the simulation prices it), so matched-set roots don't change.

### 5. Stop time

`stop_time_s` (`simulator.rs:731-760`) takes `corners: u8` instead of `change_tyres: bool`:
`tyres_s = tyre_change_s · corners / 4`, a used tyre counting as a change. `PitStopRecord.tyres_changed:
Option<bool>` (`calibration.rs:183-185`) becomes `corners_changed: Option<u8>`: ours from per-wheel
life rises; rivals `None`, inferred as today (0 or 4, `P(tyres_changed)`). The pit-cost fit,
`LapPool::estimate_pit_costs` (`calibration.rs:342-438`), scales each of our stops' tyre sample
(`stationary − fill_time`, `calibration.rs:405-421`) by `4 / corners`. The rival readers
(`calibration.rs:769-868`) stay at four corners.

### 6. Feasibility

Per corner, a stop may:
- **keep** the tyre, unless the corner is flat or detached, or its tread won't last another lap;
- **fit a new tyre** of a compound the corner's menu row offers new, with the plan's new dry tyres
  at most `new_tyres_left` (`None`: unlimited);
- **fit a used tyre** the corner's row lists, each listed tyre once.

Per stop:
- at least one corner changes (keeping all four is the existing keep move);
- **no wet/dry mix** after an engine-generated stop;
- with `PitMenu.iracing_tyres`, one compound across the changed corners and no used tyres;
- **without a pit menu with corners** (RRRE, offline replays without a menu fixture): today's
  matched sets and keep only;
- **the compound debt** *(decided with the pilot, 2026-12-09)*: per corner, the compound it started
  the race on, `must_change_off: [Option<Compound>; 4]`; a corner's debt clears once it carries another
  compound, and the car's once every corner's has. Stops may pay it in parts; the existing rule
  that forces a stop on the last lap while it's owed (`forced()`, `simulator.rs:877-879`) applies
  to what's left. At the root, a corner still owes when `compound_change_required` and its axle's
  `lap_stats` compound (`front_compound` or `rear_compound`) never took a second value; today only
  `front_compound`'s history is read (`feed.rs:1018-1027`, `1091-1092`). A whole-car debt naming
  every compound on the car would leave a Hard-front/Medium-rear car only wets to pay it with.

**Inventory in a simulated race:** our `new_dry_left: Option<u32>` and a used pool per corner and
compound, from the root menu's used tyres (`PitMenu.corners[c].tyres` with `used`). Fitting takes
the corner's best of that compound; a tyre taken off joins its corner's pool with its tread, as
LMU's menu showed after the fronts-only stop. The worker keeps the read `PitMenu`'s per-corner
tyres for this, beside `menu_compounds`.

**The allocation filter moves into move generation.** `mountable()` drops every dry compound when
`new_tyres_left < 4` (`worker.rs:514-520`), and that list becomes the look-ahead's compounds
(`search.rs:533`, `730`; `simulator.rs:1508-1520`), so the pre-screen and the fill-in rule would
have no dry pace to price 2 new fronts or used Mediums with. `mountable()` returns every offered
compound again; the inventory limits plans instead (above).

### 7. Move generation

**Pre-screen (once per re-root).** Each corner's options are keep, a new tyre of each mountable
compound, and the freshest used tyre of each compound its row lists. Their product, filtered by §6,
is at most `(1 + K + U)^4` plans (4,096 with K = 4 new compounds and U = 3 used compounds). Each is
scored by the closed form `StopOptions::time_to_flag_s(0, plan)` (`simulator.rs:939-997`): box now
with that plan, later stops at the fuel limit or a corner's floor by the fill-in rule below.
Estimated at a few ms per re-root (from the plan count and one stint loop each; not measured).

**Root moves** (`generate_root_moves`, `search.rs:352-503`):
- **Today's**, unchanged: stay out; a new set of each mountable compound the inventory covers;
  keep; each with today's fuel and repair options.
- **Plus up to `MAX_MIXED_PLANS` = 2 mixed plans:** the pre-screen's best plan for each number of
  corners changed (1 to 4, matched new sets excluded), then the 2 best of those. Each goes with the
  primary fuel and the repair rule today's conditional services use (`search.rs:462`). One plan per count because plans changing as many corners stop as long and rejoin
  in the same place, so they differ only in pace, which the closed form ranks well; plans with
  different counts rejoin in different places, which only the full simulation sees.
- **Conditional services** (`box opposite`, `mirror`): keep, the best dry plan (the best new dry set
  when the inventory covers one, else the pre-screen's best dry plan) and the best wet set. As many
  as today.

When the inventory covers no new dry set (the `v2-5` case), today's dry sets drop out and the mixed
plans take their place.

**Later laps** (`DefaultPolicy`, `simulator.rs:690-711`, and the closed form's later stops): the
same fits as today, each compound's set and keep, but a set the inventory can't cover is **filled
in**: new tyres where they gain most (any corner that can't reach the next stop or the flag first,
then by `w_c · a_c`), the freshest used tyre of that compound on the other corners, else keep. As
many fits as today, so the policy's cost grows only by the per-corner arithmetic.

**Rivals:** unchanged (each compound's new set or keep, unlimited), on their possibly mixed set.

**Analyst plans** (`score_custom_plan`): any per-corner plan; the worker checks it against §6 and
returns an error naming the broken rule.

### 8. Wiring

- **Readers of `compound` / `change_tyres`** move to the per-corner type: `analyst/plan.rs:57-65`
  and `152-172` (`ServiceArgs` also takes `tyres_by_corner`, which wins), the `score_custom_plan`
  service schemas (`analyst/prompt.rs:176-199`, `answer/prompt.rs:208-222`),
  `analyst/session.rs:1024`, `analyst/worker.rs:1125-1142` (`fixed_call_text`),
  `proactive.rs:640`, `tool/plan.rs`, `feed.rs:1519-1568` (`move_text`, `tyres_text`).
- **One `tyres_text()`** for `strategy_now` and the voice call: corners with the same fit grouped,
  a pair named as fronts, rears, left or right side, else by corner: "new Medium fronts, keep the
  rears"; "new Medium FL RL, used Medium 88% RR, keep FR".
- **`PitSetup.tyres_by_corner`** (`brief.rs:165-185`), exactly bono-web's schema
  (`cloud-analyst.ts`'s `tyres_by_corner`): a nullable object of four nullable
  `{ compound, used, tread_pct }`; a null corner keeps its tyre; when not null it wins over `tyres`.
- **Autopit:** `corner_change(&tyres_by_corner, &PitMenu)` beside `tyre_change`
  (`autopit.rs:153-193`): a null corner → `TyreRequest::NoChange`, else
  `TyreRequest::Fit(Fit { compound, used, tread_pct })`, validated by `sim::pit::check` as today. It
  also refuses more new dry tyres than `new_tyres_left`, returning the error to the analyst as it
  does for a compound the menu doesn't offer.
- **`CalibrationSnapshot`** publishes `w_c` and `r_c`; `tyre_laps_to_floor` becomes the first
  corner's, naming that corner.

### 9. Other sims

- **iRacing:** per-corner ticks with one compound and no used tyres (`src/sim/iracing/pit.rs`,
  `PitMenu.iracing_tyres`); `new_tyres_left` defaults to `None` (`src/sim/pit.rs:653-656`). Mixed
  plans follow the one-compound rule. Without force readings `w_c` stays 0.25.
- **RaceRoom:** no `PitService` (`src/sim/rrre.rs`), so no menu: matched sets and keep only, no
  autopit.

## Validation

1. **Invariant tests:** a matched set gives today's `lap_time_s`, `stint_s`, wear and stop time
   exactly for arbitrary `w` (summing to 1) and `r`.
2. **Existing tests unchanged:** the search, simulator and calibration tests pass as they are.
3. **Stop time:** `tyre_change_s · n / 4` against `02-lmp2-2h-dry`'s 2- and 4-tyre stops in the
   offline harness. Reported, not a pass/fail bar: there every 2-tyre stop is a car's first stop
   (73.5 L added on average) and every 4-tyre stop its second (49.0 L), so the stops can't tell a
   fixed tyre time from an error in the fill's. The 2-tyre stops ran a mean 1.71 s over the
   model and a median about 0.4 s; a pit test without fuel would settle it.
4. **Mixed-set pace:** on `v2-5`, our Hard/Medium stint and the laps after the lap-22 stop have lap
   time residuals no worse than our matched stints'. Report `w`, `r` for `v2-5` and one other track.
5. **The motivating case:** on `v2-5` once `new_tyres_left` reaches 2, the root holds plans that fit
   the 2 new tyres; report their ranking and each move's chance of running out of tyres.
   Evaluation only, never tuned against.
6. **Running out of tyres:** a unit test where the inventory and used pool can't relieve a corner
   before the flag gives `ran_dry` and the DNF place, and a dry track with no rain chance never
   fits wets to avoid it.
7. **Cost:** per-race time and moves per root on Race 5 before and after. Flag a matched-only root
   whose per-race time rises more than 25%, or a pre-screen over 20 ms per re-root.

## Calls I made

1. **Thermal stress isn't a separate input.** Heat's effect on a tyre shows in its wear, which `r_c`
   measures (Monza's hottest corners, FL 88.9 °C and RL 87.0 °C, wore most); there's no lap-time
   target to fit a separate thermal term against. Temperatures stay in `lap_wheel_stats` for the
   analyst.
2. **`MAX_MIXED_PLANS` = 2,** not the top 6–8 discussed earlier: 6–8 more moves on today's 3–8
   would roughly double the per-race cost (inference from cost growing with moves).
3. **Rivals:** our `w_c`, `ρ_c = 1`, one age for all four corners, all-or-none stops, unlimited
   sets.
4. **No engine-generated wet/dry mixes;** the blend would extrapolate with no data behind it.
5. **Laps with different compounds on the car stay out of the wear fits,** keeping today's
   matched-set wear exactly; they still enter the lap-time fit.
6. **Tyres taken off return** to their corner's simulated used pool, as LMU's menu showed after a
   fronts-only stop (observed, not documented; each real stop re-reads the menu).
7. **A used tyre's laps come from its tread at dry wear,** at the root, in the fit and in the
   simulator alike.
8. **The closed form blends seconds arithmetically;** the simulator's laps blend geometrically.
9. **Shrinkage of 5 pseudo-laps** for `w_c` (toward 0.25) and `r_c` (toward 1), and `r_c` rescaled
   so its largest is 1.
10. **`r_c` is pooled across compounds:** compound-specific ratios would need laps on each.
11. **Our lap fit reads axle compounds** (`lap_stats`' front and rear); a left/right compound split
    on our own laps fits as its axle's name.
12. **No menu, no mixed plans** (RaceRoom, replays without a fixture).
13. **Wets aren't fitted to dodge running out of dry tyres** on a dry track with no rain chance
    left, so the pilot's choice to treat running out like running dry holds.

## Left to the builder

- Names beyond those fixed here, module placement, and the order of work.
- Nothing to migrate for the new column: the derived tables are an in-memory database rebuilt from
  the recording (`derived.rs:5-10`).
- Shrinkage strengths and `MAX_MIXED_PLANS` within the validation's cost limits.
- Offline harness menu fixtures with per-corner and used tyres.
