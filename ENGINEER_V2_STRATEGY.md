# Engineer v2: the unified strategy engine (design)

This is the design for engineer v2's **strategy engine**, combining the two systems previously
split across `ENGINEER_V2_ESTIMATORS.md` and
[Race Strategy Optimization via MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/725c1760-6e9b-43e0-b29b-17b0fbeb9582)
into a single system with **one full-field race simulator**.

Read `ENGINEER_V2.md` (on the `engineer-v2` branch) first for why v2 exists, the decisions already
made, and how the other systems connect. Once this design is approved and merged onto
`engineer-v2`, it replaces both the **Race estimators** and **Strategy search** entries in
`ENGINEER_V2.md` (and supersedes `ENGINEER_V2_ESTIMATORS.md`). Like the other `ENGINEER_V2*.md`
pages, it is deleted when `engineer-v2` merges into `master`.

## Intent and why

Earlier in v2's design, calibration, rival stop prediction, and strategy search were split across
two threads and ended up with three overlapping forward-simulation loops: the search's full-field
rollout, the estimators' `score-and-react` rival look-ahead, and a separate per-rival simulation
just to fill `estimates_now`. Adding overtaking also forced a leaky split across the boundary.

The pilot wants **one race simulation system** so the whole picture lives in one place and every
output—our strategy call, conditional moves like `"box opposite"`, rival stop projections, and
unexpected-stop detection—comes from the same consistent race model.

Inside this single system, there are two clean stages with **no duplicate simulation**:

1. **Calibration (data fitting only, zero simulation).** Runs across every session (including
   Practice and Qualifying). Fits pace by compound, wetness, tyre age, and fuel load; fuel/energy
   use; pit-stop costs; our tyre life; per-track passing chance; and each LMU rival's hidden fuel
   and tyre age from lap times and pit stops.
2. **One full-field race simulator + strategy search (Race sessions).** Runs continuously on a
   background thread, re-rooting on every lap and wake-up event. Evaluates our moves right now—
   including conditional moves (`box opposite <car>`, `mirror <car>`)—against a shared batch of
   simulated races driven by the merged weather model (`src/engineer/weather/`), behavioral rival
   stops, and track-order overtaking. Rival stop projections (`estimates_now`) and unexpected-stop
   probabilities come directly out of this same simulator.

## Goals

- **One answer to "what should we do now, and how sure are we?"** Covers staying out, pitting at
  the end of this lap (compound, fuel, tyres, repairs), and same-lap conditional calls
  (`box opposite <car>`, `mirror <car>`), each with an honest paired lead and error bar
  (`lead ± error`) for proactive calls.
- **Pace, wear, and fuel/energy use from lap 1, with honest uncertainty.** Works on unseen
  compounds and future wetness before rain arrives by borrowing from the class, earlier sessions
  this weekend, and Bono Cloud history, narrowing as our own laps come in.
- **Realistic full-field racing in one simulator.** Models class rivals in track order with
  overtaking, hidden LMU rival fuel/tyre uncertainty, forecast-aware rival pit decisions, covering,
  and damage stops.
- **Non-strategy reads in all sessions.** Publishes pace by compound/wetness, tyre life, and rival
  stop projections for the analyst, answer path, and proactive calls—including Practice and
  Qualifying (calibration only, no race search).
- **Ready to grow to depth-2+ observation-branched MCTS** without rewriting the simulator, if
  evaluation shows depth-1 misses multi-step contingent plans.
- **Fast enough to keep up live without blocking the UI.** Calibration refits well under a second
  on each completed lap; the search settles quickly after wake-up events on one background CPU
  core.

## Non-goals

- **Other sims in v1.** First version is LMU only (the only sim with a forecast). iRacing and
  RaceRoom come later; a particle filter for iRacing's sparser rival data is deferred.
- **Rivals outside our class in the strategy simulator.** Undercuts, covering, and passing battles
  are modeled within our class. Other classes stay as an average "being lapped" pace term.
- **Safety cars and full-course yellows inside the simulator.** An FCY/phase change restarts the
  search, and the analyst judges cheap yellow-flag stops; FCY dynamics aren't simulated in v1.
- **Fuel-saving placement** (which corners to lift in) and **track calibration by trace alignment**
  (both deferred in `ENGINEER_V2.md`).
- **Tyre allocation limits, 2-tyre changes, used tyres, and mixed front/rear compounds** were left
  out of v1 *(decided with the pilot, 2026-12-04)* and are now designed in
  `ENGINEER_V2_MIXED_TYRES.md`: per-corner tyres, stops and LMU's weekend allocation.
- **Rival habits beyond running close to empty** (e.g. always filling full or pitting a lap late
  for wets), **fitting human rivals separately from AI**, and **enforcing a wear floor for rivals**
  (whose LMU wear is hidden online). All remain on `ENGINEER_V2.md`'s "To revisit once v2 is
  implemented and tested" list.
- **Deferred calibration inputs, pending data:** air temperature, track rubber, rivals'
  `lift_and_coast_progress` (zero for LMP2 rivals at Imola; revisit only if energy classes fill
  it), and damage as a pace regression term (Imola showed no measurable pace effect; recent
  residual catches a genuinely slowed car).

## Anti-goals

- **Duplicate race simulators.** Nothing outside the strategy engine runs its own forward race
  simulation for rival stop windows or compound checks.
- **Case-by-case rules.** No special branches for a drying track or a rival short fill. Everything
  comes from the general calibration fit, general physics constraints (fuel empty, wear floor, flat
  or detached wheel), and the general simulator; held-out wrench scenarios are never tuned against
  (`ENGINEER_V2.md`).
- **Hiding uncertainty.** Estimates resting on other cars, defaults, or sparse cells carry wide
  spreads and correlated parameter draws across a simulated race—never independent noise that
  averages away real uncertainty.
- **Blocking the UI thread** (`AGENTS.md`). All fitting, history I/O, and rollouts run off the UI
  thread behind brief locks or channels.

## Constraints

- **LMU online rival data** (measured in Spa Hyper/GT3 and Imola LMP2, `D:\LMUData\real\telemetry.db`,
  race epoch `1795465067332910`):
  - **Visible online for rivals:** virtual energy (steps of 1/255 ≈ 0.39%, rises visibly on refill),
    `pit_state` (`requested` visible ~1 lap before pitting), `pit_stops`, front/rear compound names,
    laps, lap times, `finish_status`, `in_garage`, `car_state.fuel_capacity`, body damage zones,
    `last_impact_magnitude`, `parts_detached`, `place`, `time_behind_next`, `lap_distance`.
  - **Hidden/unusable online for rivals:** `fuel` stuck at 50% of tank (37.5 L for 75 L LMP2),
    `fuel_fraction` = 0, tyre wear stuck at 1.0, `pit_service_*` = NULL, damage ratings = NULL,
    `lift_and_coast_progress` = 0 (LMP2). A car retiring to the garage resets its virtual energy.
  - **`mEstimatedLapTime` behavior (measured at Imola):** identical across all 14 LMP2 cars
    (93.751 s dry, stepping to 96.553 s at wetness 0.05 regardless of compound), staying frozen at
    96.553 s at wetness 0.40 while real Wet laps were 107.6–123.5 s and Mediums in the wet were
    121.4–134.1 s. Undocumented by LMU (`AGENTS.md`), so used only as a Lap-0 dry fallback when
    zero class or history laps exist.
  - Because LMU does not document remote-car fields, calibration treats every optional field as
    potentially missing and degrades gracefully if a game update changes it.
- **Mountable compounds in LMU:** `standings` reports only currently mounted compounds, and
  `event_rule.tires_in_garage` gives only the total weekend count (`lmu/src/event.rs:176-178`).
  Only LMU's local pit-menu HTTP API (`LmuPit::read()` in `src/sim/lmu/pit.rs:86`, undocumented)
  exposes mountable compounds. Because it is blocking local HTTP and undocumented, the engine
  reads it off the UI thread at session start and after stops, falling back to compounds seen in
  standings/history when unavailable (e.g. offline back-tests). *(Builder-check call; v1 4-tyre
  matched-set scope decided with the pilot.)*
- **The local recording lasts one weekend.** LMU deletes `telemetry.db` when it closes
  (`src/sim/lmu.rs`). The system must work fully on the current weekend alone when Bono Cloud
  Race history is unavailable—including before any wet laps are driven (via shipped offline
  `compound × wetness` priors, Stage 1.3).
- **Merged weather model API** (`src/engineer/weather.rs`, `weather/scenario.rs`, `weather/live.rs`
  on `engineer-v2`):
  - `WeatherNow` supplies `state: WeatherState` (5 values on the forecast's clock: `t`, `level`,
    `water`, `step`, `track_c`), `forecast: Forecast`, and `model: Arc<Fitted>`.
  - `scenario::start_scenario(&model, rng)` draws per-race multipliers (`inflow`, `drying`, `rain`).
  - `scenario::advance(&model, &forecast, &sc, &mut state, dt, rng)` advances from any mid-race
    state with any `&mut impl rand::Rng` without allocating.
  - `weather::STEPS` defines LMU's six wetness steps: `[0.0, 0.05, 0.125, 0.4, 0.6, 1.0]`.
- **`AGENTS.md` applies:** simplest design that works, UI thread never blocked, documented library
  behavior only.

## Approaches considered

Before settling on the three candidates below, three simpler sketches were explored and dropped:
- **Unconditional open-loop MCTS (depth 2+):** replaying fixed action sequences from the root
  forces lap 2+ moves to ignore the weather drawn on lap 1, systematically undervaluing waiting
  to see in changing rain.
- **Grid-wide MCTS (modeling all 15–20 cars' choices in the tree):** suffers $k^{15}$ joint-action
  explosion (or noisy multi-agent exploration if decoupled), assumes hyper-rational Nash opponents
  contrary to measured LMU AI/human behavior (running fuel to 2–5%, damage repairs, wet mistakes),
  and hits LMU's hidden rival fuel asymmetry.
- **`mEstimatedLapTime` + per-driver `Normal(mean, std)` as the main pace model:** measured on
  Imola, `mEstimatedLapTime` is class-wide and 11–37 s off in the wet; a flat Normal has zero
  samples for unseen wet/compound cells before rain hits, removes tyre-age/fuel slopes (killing
  undercuts and tyre-change value), distorts clean pace on right-skewed mistakes, and cancels out
  persistent pace uncertainty across laps.

The three viable unified approaches considered:

1. **Unified depth-1 paired rollout + conditional moves + behavioral rivals (chosen).**
   Calibration (non-simulating) feeds one full-field simulator. Evaluates all root moves right now
   (including `box opposite <car>` and `mirror <car>`) across the exact same batch of simulated
   races, with a reactive forecast look-ahead policy for our later laps and a fitted
   `score-and-react` behavioral policy for rivals.
   - *For:* Single simulator and clear mental model; preserves "wait and see"; natively discovers
     `"box opposite"` calls; produces tight, honest paired `lead ± error` bars for proactive calls;
     matches real LMU AI/human stop behavior; simplest to build and test; directly extensible to
     approach 2.
   - *Against:* Moves after lap 1 are only as smart as the default rollout policy (a clever second
     move isn't credited back to an earlier move that sets it up); rival covering relies on a
     fitted `cover` term rather than strategic equilibrium solving.
2. **Unified observation-branched MCTS (depth 2+, root-to-finish) + behavioral rivals.**
   Same calibration, simulator, conditional root moves, and behavioral rivals as 1, adding 2–3
   event-triggered levels branching on discrete observation keys `(wetness_step, compound,
   fuel_band, nearby_rival_stopped)` selected via UCB while still stepping root-to-finish.
   - *For:* Can credit a first move for setting up a contingent second move the default policy
     wouldn't find; produces an explicit contingency tree directly.
   - *Against:* Sample dilution across observation buckets, state-bucketing tuning, and noisier
     paired error bars for proactive calls.
3. **Unified direct-rival game tree (us + 1–2 direct rivals in MCTS) + behavioral field.**
   Same calibration and simulator, putting only the 1–2 cars within ±1 pit loss into a small
   simultaneous-move/regret-matching tree maximizing class position while distant cars use the
   behavioral policy.
   - *For:* Multi-lap strategic cat-and-mouse emerges without a `cover` parameter.
   - *Against:* Over-assumes direct rivals play rationally (can talk us out of profitable undercuts
     against LMU AI or typical humans); still faces hidden fuel asymmetry; hardest to converge
     cleanly on one core with reliable error bars.

**The pilot picked Approach 1 on 2026-12-04**, with the explicit goal of structuring the engine
so it can grow into **Approach 2** if evaluation on recorded and synthetic races shows depth-1
missing multi-step plans.

---

## The design

### System overview

```
derived tables (lap_stats, stints, standings, event_rule, weather_now)
       │                                    │
       │ lap/stop rows                      │ live state + wake-up events + WeatherNow
       ▼                                    ▼
┌─────────────────────────────────────────────────────────────────────────┐
│                      Strategy Engine (single system)                    │
│                                                                         │
│  ┌──────────────────────────────┐     ┌──────────────────────────────┐  │
│  │ Stage 1: Calibration         │     │ Stage 2: Simulator & Search  │  │
│  │ (all sessions; no simulation)│────▶│ (Race only; continuous core) │  │
│  │ • lap pool + cloud digests   │snap │ • 1 full-field track-order   │  │
│  │ • ridge lap-time & use fits  │     │   race simulator             │  │
│  │ • pit costs & our tyre life  │     │ • behavioral rival stops     │  │
│  │ • hidden rival fuel & tyres  │     │ • depth-1 paired CRN search  │  │
│  │ • per-track passing chance   │     │ • box opposite / mirror      │  │
│  └──────────────┬───────────────┘     └──────────────┬───────────────┘  │
└─────────────────┼────────────────────────────────────┼──────────────────┘
                  │                                    │
                  ▼                                    ▼
        calibration snapshot                  strategy + rival snapshot
        (Practice/Quali & Race)               (plans, lead ± error,
                                               rival stop projections,
                                               rival stop surprise)
                  │                                    │
                  └──────────────────┬─────────────────┘
                                     ▼
                  Analyst & Brief, Answer Path, Proactive Calls
                  (via in-memory snapshot + derived table `strategy_now`)
```

*(My call on threading: Stage 1 and Stage 2 can run on one dedicated background thread—or two if
profiling shows calibration refits pause search updates noticeably. Because calibration refits
take well under a second per lap and only run on completed laps/stops/history arrival, running
calibration inline before re-rooting on a single background thread is simpler, avoids an extra
lock/channel hop, and guarantees the search always re-roots on the freshly refitted parameters.)*

---

### Stage 1: Calibration (no simulation)

Runs in every session type (Practice, Qualifying, Warmup, Race) so pace/wear/fuel reads exist
even when the race search is idle, and so Practice/Qualifying laps immediately inform the Race.

#### 1.1 The lap pool & history
One uniform pool of completed laps and pit-stop records for every car, fed from:
- **This weekend's recording:** incrementally streamed over a channel from the derived thread
  (`src/engineer/tool/derived.rs`) as `lap_stats` and `stints` gain rows. On mid-weekend startup,
  the derived thread replays the current recording into the pool.
- **Bono Cloud Race history (when available):** per `ENGINEER_V2.md`, each Bono Cloud account
  saves **this pilot's own past recordings** (each recording holds every car in those sessions, so
  `is_player` separates our laps from class laps cleanly). At session start, a background job
  fetches compact **lap digests** (same track + class first, then same class on other tracks up to
  a cap)—never raw gigabyte telemetry files. In v1, cloud digests feed Stage 1.3 calibration only
  (pace, wear, fuel, pit costs, passing chance), not stop-model refits *(Builder-check call)*.
  Works fully without history on the current weekend alone.

Each lap row holds:
- car, car model, class, track, session, driver, `is_player`;
- lap time, complete/green/invalid/pit-lap/contact flags;
- compound (matched front/rear in v1; store both `front_tire_compound_name` and
  `rear_tire_compound_name` in digests for future mixed-set support, collapsing to the fitted set
  in v1);
- lap average wetness (`lap_stats.wetness_avg_pct`), track temperature (`session.track_temperature`);
- effective tyre age: `laps_on_tyres × event_rule.tire_wear_multiplier`;
- fuel (L) or virtual energy (%) at lap start and used, scaled by `event_rule.fuel_use_multiplier`
  (direct for us and rivals' energy; inferred below for rivals' fuel);
- traffic: gap to car ahead at lap start & end (`gap_ahead_end_s`, plus start-of-lap gap and
  whether a same-class pass occurred, for the passing-chance fit) and whether lapped by a faster
  class;
- heavy damage since last stop (`body_damage_* == 2` or `parts_detached`);
- game build (`Startup` version from `InternalsPlugin.hpp`, shared with `weather`).

Each pit-stop record holds: car, lap, pit-lane time, stationary time (computed as pit-lane time
minus drive-through time to avoid speed-jitter artefacts seen on Imola Car 1), fuel/energy added
(measured or inferred), compound changed, damage reset, and estimated probability tyres were
changed.

#### 1.2 Hidden LMU rival state
- **Tyre age:** known directly for us. For a rival, a compound change resets tyre age to 0;
  otherwise `P(tyres_changed)` is estimated from stationary duration (given fuel/energy added) and
  post-stop pace fit (old vs. new tyres). Subsequent rival laps enter the lap-time fit twice,
  weighted by `P(new)` and `1 − P(new)`, updated at each refit.
- **Rival fuel (LMP2, LMP3, GTE, and any car with hidden fuel):**
  - `fuel_at_lap_start = fuel_after_last_stop − rival_burn × laps_since_stop`.
  - **Per-rival burn rate:** starts from ours (with a few-percent spread) for the same car model,
    or the class history (wider spread) otherwise. Narrowed by every observed stop: a car that
    completed `n` laps before pitting could not have run dry earlier (necessary at Imola, where
    copying our burn would have run cars 1, 2, and 5 dry before lap 31).
  - **Start fuel:** class history prior (or full tank without history) with wide spread, narrowed
    after stop 1.
  - **Fuel added at a stop:** `(stationary_time − expected_tyre_time) × refuel_rate`, capped at
    `car_state.fuel_capacity` (sent for rivals). Ambiguous short stops carry both branches
    (fuel-only vs. partial-fuel + tyres) with their probabilities.
- **Energy cars (Hypercar, GT3):** virtual energy is visible online, while physical fuel mass
  burns alongside it. The universal load prior is expressed in pure litres (`0.000255 ± 0.000064`
  log lap time per litre, 25% spread); energy classes scale that litre prior by our own live
  `Σ fuel_used_l / Σ energy_used_pct` ratio (`>= 2%` VE summed), falling back to
  `per_energy_pct` only before clean green laps measure the ratio.

#### 1.3 Lap-time, fuel/energy, pit-cost, tyre-life, and passing-chance fits
- **Lap-time model:** one closed-form weighted ridge regression on `log(lap_time)` over green,
  complete, valid, non-pit laps (excluding rivals' laps after heavy damage until repaired):
  ```
  log(lap_time) = session_level
                + car_offset                  (per car per weekend)
                + car_session_deviation       (per car per session, shrunk to 0)
                + compound × wetness          (piecewise linear at weather::STEPS knots)
                + tyre_age × (compound × wetness)
                + load × class_coeff          (universal pure-litre prior, scaled by live L/VE% on energy cars)
                + track_evolution             (field-shared saturating ln(1 + t_min/20), <= 0, post-stop)
                + cold_tyre_warmup            (g * force-weighted carcass deficit °C, >= 0)
                + traffic_close               (used for fitting clean pace; replaced by track-order blocking in sim)
                + traffic_lapped              (retained in sim for cross-class traffic)
                + track_temperature
                + our_deviations              (base, kind-shared dry/wet tyre-age slope, wet pace)
                + noise
  ```
  - **Informative offline priors, regularization & similarity weights *(Builder-check call)*:**
    - Adjacent-knot smoothing toward zero would predict 0 s/lap rain penalty for Slicks and 0 s
      advantage for Wets on a dry weekend with no Bono Cloud history. Therefore the ridge penalty
      is **prior-centered**, `(β − μ_prior)ᵀ Λ (β − μ_prior)`, shipping offline `compound × wetness`
      and wear-rate priors (`μ_prior` + wide prior covariance `Λ⁻¹`) fitted from `D:\LMUData\`
      (strictly excluding held-out wrench scenarios). Because `log(lap_time)` terms are relative
      percentages, priors transfer across classes and unrecorded dry compounds (Soft/Medium/Hard
      share a dry-slick wetness curve with wide spread) and are quickly overridden as weekend or
      history laps arrive.
    - Adjacent wetness knots also carry a smoothness penalty so sparse intermediate cells borrow
      from neighbours with widening spread; our deviations pull toward our history (or the class);
      other tracks and older game builds get down-weighted similarity weights tuned on held-out
      history (never wrench scenarios). Car offsets/deviations are Schur-complemented out in
      closed form so the shared solve stays a few dozen parameters.
  - **Outlier robustness *(my call)*:** apply Huber/iteratively reweighted down-weighting (2–3
    passes) or median-based residual trimming on gross mistakes (e.g. spins > 5% off clean pace)
    for the *regression fit* so right-skewed errors like Imola Car 4's wet laps do not inflate
    clean pace or symmetric noise.
  - **Two separate uncertainties:** lap-to-lap noise σ (independent per lap) plus **32 draws**
    *(my call)* of the fitted parameter vector from its posterior covariance. Each simulated race
    picks one parameter draw and uses it for every car and lap, preserving correlated uncertainty
    (e.g. how fast Wets really are vs. Slicks).
  - **Recent pace residual & live damage delta *(decided with the pilot, 2026-12-04)*:**
    - Exponentially weighted recent error per car on completed green laps (never fed back into
      regression terms). When our car has active bodywork damage (`parts_detached` or aero /
      suspension / engine / transmission damage), damaged laps update this damage residual: the
      median loss of our clean green laps since the damage last changed, counting one more lap
      that lost nothing. Laps with contact, an excursion, a flat or at least half spent held up
      behind a car are left out, as damage slows every lap but those only some. *(This replaces
      the average without outlier trimming: one lap in traffic and one in the gravel read as 8 s a
      lap of damage.)*
    - **On the incident lap itself (before a damaged lap completes):** compare live completed
      sector times (`standing_sector.current_lap` vs. our expected clean sector pace) to seed the
      damage residual immediately rather than evaluating `0 s/lap` loss until crossing the line,
      shrunk by the same one lap that lost nothing.
      *(Punctures and detached wheels are handled separately as a physical tyre-change constraint
      in Stage 2, clearing on tyre change rather than bodywork repair.)*
  - **Cold start with zero class/history laps:** fall back to `mEstimatedLapTime` for dry base
    pace (combined with the shipped offline `compound × wetness` percentage priors, marked
    low-confidence with wide spread) and the game's `stints.game_fuel_per_lap_l` /
    `game_energy_per_lap_pct` for burn, until the first clean laps arrive.
- **Fuel / energy use per lap:** same closed-form weighted fit by `compound × wetness` scaled by
  `fuel_use_multiplier`, prior = game's stint estimate.
- **Pit stop parameters:** per-track pit-lane drive-through loss, per-class refuel/recharge rate,
  tyre-change time (and serial vs. parallel with fuel), and session `pit_min_duration_*`.
- **Our tyre wear & tyre life:** wear per lap of our most-worn tyre from `lap_wheel_stats` by
  `compound × wetness × tire_wear_multiplier` (with shipped offline priors for unseen wet/dry
  combinations such as Wets on a dry track, *Builder-check call*), published as laps until a wear
  floor **and** enforced inside Stage 2's simulator.
- **Per-track passing chance:** logistic fit over close-gap same-class laps in the pool predicting
  `P(pass_this_lap | pace_delta, track)`, shrunk toward an all-tracks prior when a track has few
  battles, plus small fitted/configured duel time loss when a pass succeeds.

---

### Stage 2: One full-field simulator + depth-1 paired rollout search

Active during **Race** sessions only. Runs continuously between wake-up events, adding paired
simulated races until the next event resets the root.

#### 2.1 Root moves evaluated right now
At each re-root, build the list of legal moves for the end of the current lap (filtering out
options forbidden by pit window, fuel limits, or required compound rules):
1. **`stay out`** (always evaluated unless a physical hard limit—fuel empty on this lap, wear
   floor reached, or `tire_flat` / `wheel_detached`—forces pitting now).
2. **`box now`** for each legal combination of:
   - compound: matched 4-tyre sets from mountable compounds (polled off-UI-thread via
     `LmuPit::read()`, falling back to compounds seen in standings/history in replays; *decided
     with the pilot, 2026-12-04*);
   - tyres changed (all 4) vs. kept (only when keeping current compound, no wear-floor breach, and
     no `tire_flat` / `wheel_detached`);
   - fuel/energy added *(decided with the pilot, 2026-12-04)*:
     - `to_flag` (enough to reach the flag, if ≤ tank capacity), or `full` (100% tank/energy);
     - **1–2 short-fill options** (e.g. half-tank and/or fuel sized to the forecast's rain/drying
       transition window) **only when 2+ stops remain**, allowing undercuts and rain-bridging
       splashes without blowing up the move count on 1-stop races;
   - repair damage vs. skip repair (only when we have repairable bodywork damage; `tire_flat` /
     `wheel_detached` is cleared by changing tyres, not by bodywork repair).
3. **Conditional same-lap rival moves *(core requirement)*:**
   - Eligible targets: the **single class car directly ahead** within pit-entry reaction distance
     (default: gap ≤ 5 s, *my call*), plus any class car within ±1 pit-stop loss whose
     `pit_state == requested` *(my call)*.
   - For each eligible target `<car>` and top pit configurations (e.g. best slick / best wet
     service to avoid combinatorial blowup, *my call*):
     - **`box opposite <car>`:** if `<car>` pits at the end of this lap in simulated race `#k`,
       we stay out; if `<car>` stays out, we box with that service.
     - **`mirror <car>`:** if `<car>` pits at the end of this lap in race `#k`, we box with that
       service; if `<car>` stays out, we stay out.
   - **Simplicity guard *(my call)*:** a conditional move is only promoted ahead of unconditional
     `stay out` / `box now` if it beats **both** unconditional alternatives on the ranking
     objective (Section 2.2.6) by a meaningful paired margin (e.g. > 0.5 s expected time gain or
     significant position gain, and > 1σ), preventing noisy `"box opposite"` calls when a rival's
     stop chance this lap is near zero.
   - Cars **behind** us without `pit_state == requested` are never eligible for same-lap
     `box opposite` (we pass pit entry before they do; we react next lap if they pit).
4. **Analyst on-demand queries *(Builder-check call)*:** the analyst can submit a priority
   on-demand request to score either a lap-1 `Move` or a short fixed stop schedule (`stay out until
   lap N, then box with service S; DefaultPolicy thereafter`) against the current root's drawn
   race batch `#1..#M`. The worker serves the query between small batches so voice/analyst turns
   do not stall, and returns the scored result directly (no persistent registration/expiry, no
   condition AST or fuel-saving targets in v1).

#### 2.2 One simulated race, lap by lap (Common Random Numbers)
Races are generated in paired batches (16 races at a time as built, published every 64, so
results refresh smoothly as compute accumulates, *my call*; see **Implementation notes**).
Every root move is simulated on the **exact same batch** of races `#1 … #M`.

Before lap 1 of race `#k`, draw once from race `#k`'s seed:
- one weather `Scenario` multiplier triple via `weather::scenario::start_scenario`;
- one fitted-parameter draw (from Calibration's 32 posterior draws);
- one stop-model parameter draw `(λ, φ, κ, δ, b)`;
- each fuel-car rival's starting fuel & burn rate from its posterior spread, and whether its last
  ambiguous stop changed tyres.

Random numbers inside the race are **keyed by `(race_id, car_id, lap, purpose)`** (weather step,
rival pit decision, lap noise, overtaking roll) using a fast splittable/hash-based PRNG
*(my call)* so when two root moves diverge (e.g. we pit in one and stay out in another), later
weather and rival luck stay aligned instead of shifting the RNG stream.

For each simulated lap until the checkered flag (timed race + `extra_lap` or fixed `max_laps`):
1. **Weather step:** advance race `#k`'s `WeatherState` by the leader's approximate lap duration
   via `weather::scenario::advance`.
2. **Shared forecast look-ahead (no peeking):** once per simulated lap, shared by all cars, run
   **8 continuation draws** *(my call)* of `scenario::advance` from race `#k`'s current
   `WeatherState` and `Scenario` using a separate keyed RNG (so no car ever sees race `#k`'s true
   future), averaging expected clear-road lap time per future lap per compound. Skipped when the
   track is dry and the remaining forecast has 0% rain chance.
3. **Rival stop decisions (`score-and-react`):** for each class rival:
   - Hard limits first: `pit_state == requested` (on lap 1 only) forces a stop; cannot run past
     fuel/energy; must obey pit window & mandatory compound change; no stops after the flag.
   - Otherwise skip if far from fuel limit and compound switch has no gain; else compute
     `Δ = expected_time_to_flag(best_later_stop) − expected_time_to_flag(best_stop_now)` in closed
     form over the shared expected-pace table (assuming any stops after the next come at fuel
     empty).
   - `P(pits) = sigmoid(λ·Δ + φ·log(fuel_or_energy_laps_left) + κ·cover + δ·damage + b)`, where
     `cover = 1` if any class car within ±1 pit-stop loss (us included) pitted on the previous
     lap, and `damage = 1` for unrepaired heavy damage.
   - When pitting, choose the look-ahead's best compound/tyre-change option and fuel to reach the
     flag (or full tank).
4. **Our decision:**
   - On **lap 1:** execute the root move being tested (resolving `box opposite <car>` /
     `mirror <car>` against `<car>`'s lap-1 pit decision from step 3—valid because `<car>` is
     ahead at pit entry or already `requested`). If `tire_flat` or `wheel_detached` is active, a
     physical hard constraint forces a tyre-change stop on lap 1 (`stay out` is disqualified;
     clearing `tire_flat`/`wheel_detached` requires changing tyres, not bodywork repair; *decided
     with the pilot, 2026-12-04*).
   - On **laps 2..flag (`DefaultPolicy`):** fast closed-form look-ahead using the same shared
     expected-pace table (`Δ`), taking the best move deterministically with fuel set to `to_flag`
     or `full`, plus:
     - **our tyre wear floor *(Builder-check call)*:** `RaceState` tracks our cumulative
       wetness-dependent wear % (using Stage 1.3's wear-per-lap rate by `compound × wetness ×
       tire_wear_multiplier`). Reaching the wear floor forces a tyre-change stop just like empty
       fuel, preventing the simulator from recommending Softs or Wets on a drying track past 0%
       tread. *(Rivals remain on `tyre_age` in v1 since LMU hides rival wear.)*
     - **repairs:** repair bodywork if our active damage pace residual makes repairing quicker to
       the flag.
5. **Track-order lap execution & overtaking:**
   - Compute every class car's clear-road lap time from race `#k`'s parameter draw (omitting the
     regression's `traffic_close` term so traffic isn't double-counted, keeping `traffic_lapped`
     for other classes, and carrying our active bodywork damage residual—seeded from live sector
     deltas on the incident lap—forward until repaired), plus keyed lap-to-lap noise and any
     pit-stop time loss (drive-through + refuel + tyres + repair + min duration).
   - Process cars in **current track order**:
     - If a car's clear-road arrival would overtake the car ahead, draw against the fitted
       per-track `passing_chance(pace_delta)`.
     - **Pass fails:** held behind at a minimum gap (say 0.35 s, *my call*), losing the excess
       pace.
     - **Pass succeeds:** cars swap order, both take a small duel time penalty (e.g. 0.3–0.5 s,
       *my call*).
     - Pit stops naturally drop a car into whatever gap its pit-lane loss places it, including
       behind slower traffic—so undercuts, overcuts, and rejoining in traffic emerge directly from
       track order.
   - Update every car's fuel/energy, tyre age, our cumulative tyre wear %, compound, damage
     (bodywork cleared on repair; `tire_flat`/`wheel_detached` cleared on tyre change), and
     cumulative race time.
6. **Scoring, run-dry safety gate & ranking *(decided with the pilot, 2026-12-04)*:**
   - **Run-dry safety gate:** any move whose simulated `P(run_dry)` exceeds a strict cap (default
     **1–2%**, tuned by builder) is disqualified whenever at least one move stays within the cap;
     within every simulated race, running out of fuel/energy also carries a heavy DNF penalty well
     worse than finishing last in class (so small-class grids like 6-car Hypercar/LMP2 never
     gamble on DNF for a place). If *every* move exceeds the cap, rank by lowest `P(run_dry)`.
   - **Position-first ranking with race-time tie-break:** compare safe moves primarily by paired
     expected **class finishing position**; when two moves tie on position within statistical
     noise (e.g. clean-air gaps where both finish P4 in ~99% of races), fall back to paired
     expected **laps completed / total race time** at the flag.
   - **Dual-unit lead reporting:** publish **both** paired `pos_lead ± err` and paired
     `time_lead_s ± err` so proactive calls and the analyst can read whichever unit fits the
     situation.

#### 2.3 Fitting the rival stop model (`λ, φ, κ, δ, b`)
- Fitted **offline** and shipped as priors (like `weather/shipped_fitted.json`); **not** refit at
  session start or mid-race in v1 *(Builder-check call: avoids storing historical forecasts/cover
  traces in cloud digests and running historical look-ahead rollouts on startup)*.
- **Training data:** directly reuses the recordings being gathered by
  [Race Estimators: Online Rival Data](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/131eb7a9-0a1d-43d3-90d3-864b1a3c2f8a)
  in `D:\LMUData\stops\` (2 h dry LMP2 for fuel-limited stops and covering, 75 min rain-arriving
  mid-stint, wet-to-dry, and Hypercar energy class), plus the weather thread's AI races in
  `D:\LMUData\weather\` and the online Imola race (`D:\LMUData\real\telemetry.db`).
- Fitted on AI cars plus the Imola race and applied to all rivals; fitting online humans
  separately remains on `ENGINEER_V2.md`'s revisit list.
- **Validation bar:** on held-out races, `score-and-react` must beat a fuel-only logistic
  (fuel margin + covering) on stop-timing log-likelihood (or compound accuracy on wet races); if
  not, fall back to the fuel-only logistic for timing while keeping the forecast look-ahead for
  compound choice until more history exists.

#### 2.4 Growth path to Approach 2 (Depth-2+ observation-branched MCTS)
To ensure growing into Approach 2 requires no rewrite of the simulator:
- Keep `Simulator::step_lap(...)`, `Move`, `RaceState`, and `DefaultPolicy` as standalone,
  pure-Rust components separate from the depth-1 driver loop.
- Depth-1 simply calls `simulate_from_root(root_move, race_seed)`.
- Adding depth-2 later wraps the same `Simulator::step_lap` with an event-triggered decision hook
  (firing on wetness step change, nearby rival stop, or default-plan stop trigger) backed by a
  UCB table keyed by discrete observation `(wetness_step, rain_level, compound, fuel_band,
  nearby_rival_stopped)`.
- The evaluation thread tests on recorded and synthetic races whether depth-2 changes the root
  move often enough to justify the complexity and noisier error bars before turning it on.

---

### Wake-up events & re-rooting

Checked on the derived thread's existing 100 ms tick and sent over a channel to the strategy
engine (and the analyst):
- we finish a lap;
- `tire_flat`, `wheel_detached`, or `parts_detached` turns on, or our damage rises past a
  threshold;
- session `phase` or `full_course_yellow` changes;
- rain level or wetness step changes;
- a class rival changes `pit_state` (requests, enters, or exits pits);
- our own pit stop finishes;
- weather surprise crosses its threshold.

On each wake-up, the engine updates its live state (and refits Calibration if new laps/stops
arrived), resets the search root, and publishes fresh paired results every 64 races (as built,
*my call*), refining continuously until the next wake-up.

---

### Outputs & connections (owned here; to replace two rows in `ENGINEER_V2.md`)

Published behind one short lock (plus mirrored into one derived table, **`strategy_now`**, so the
analyst digest and fallback model can read it in words without extra tools):

1. **Strategy plans (Race sessions):**
   - Header: timestamp, wake-up event that triggered the root, races simulated so far.
   - Top 3 moves + `stay out` (always) + **best `box now` service** (always included even when
     `stay out` leads, so the analyst has exact pit numbers on hand during damage/FCY calls;
     *decided with the pilot, 2026-12-04*), each carrying:
     - move description (including `box opposite <car>` / `mirror <car>` and short-fill amount when
       applicable);
     - expected class position and laps/time at the flag, plus p10–p90 range;
     - chance of running dry (`P(dry)`);
     - **paired lead over the next move ± error in both units** (`pos_lead ± err` and
       `time_lead_s ± err`);
     - **`held_for`:** consecutive restarts this move has led;
     - **what it hinges on:** post-hoc grouping of the simulated races by pilot-visible triggers
       (e.g. `"wins if rain ≥ 2 by L28 (35%)"` or `"undercut if Ruiz stays out (62%)"`);
     - **what typically follows:** summary of our rollout policy's subsequent stops
       (e.g. `"then stop ~L31, Wets 70%"`).
   - Plus an on-demand query entry point (`score_custom_plan`) for the analyst to evaluate a lap-1
     move or fixed stop schedule against the current root's drawn race batch.
2. **Calibration & rival reads (all sessions; rival projections in Race):**
   - Our pace by compound at current wetness (with spread, effective own-lap count, data source),
     fuel/energy use per lap, our tyre life (laps to floor), recent pace residual (including live
     in-lap sector delta when damaged), and pit costs.
   - **Per class rival (Race only, taken directly from the simulator's rollouts under our leading
     plan):** likely next stop lap (median + p10–p90 range), most likely compound, and the
     **modelled stop probability on the lap a rival actually just pitted** (so proactive calls
     can detect an "unaccounted-for" rival stop without a separate estimator).
3. **Reads from other systems:**
   - **Weather model (`src/engineer/weather/`):** `WeatherNow` (`state`, `forecast`, `model`),
     `STEPS`, `scenario::start_scenario`, `scenario::advance`.
   - **Race history (`ENGINEER_V2.md`):** this pilot's per-recording lap digests saved alongside
     `sqmicro` recordings (optional; works without them; feeds Stage 1.3 calibration only).
   - **LMU pit menu (`src/sim/lmu/pit.rs`):** `LmuPit::read()` polled off the UI thread at session
     start and after stops for mountable compounds (fallback to standings/history in replays).
   - **Derived tables (`src/engineer/tool/derived.rs`):** live car states, `lap_stats`, `stints`,
     `event_rule`, `standings`, `standing_sector` (for live in-lap sector deltas on damage).

### Module layout & threading

- **`src/engineer/strategy/`** *(my call)*:
  - `calibration.rs` — lap pool, hidden rival fuel/tyres, ridge fits, passing chance, posterior
    draws (pure Rust over passed-in data, unit-testable without I/O).
  - `simulator.rs` — full-field track-order race simulator, `score-and-react` rival stops,
    shared weather look-ahead, default reactive policy, keyed RNG.
  - `search.rs` — depth-1 paired CRN rollout driver, root move generator (including `box opposite`
    / `mirror`), post-hoc "hinges on" & rival-stop summaries, analyst custom-plan scoring.
  - `worker.rs` — single background thread receiving derived-thread events/laps, running
    calibration + continuous batched search, publishing snapshots behind a short `RwLock`/mutex.
- No UI thread ever waits on calibration, history I/O, or search (`AGENTS.md`).

### Changes needed in `ENGINEER_V2.md` once approved

- Collapse systems #2 (**Race estimators**) and #3 (**Strategy search**) into one system:
  **Strategy engine**, pointing to `ENGINEER_V2_STRATEGY.md`.
- Merge their two rows in the Connections table into one row owned by this design.
- Keep the existing "To revisit" items (human rival stop fit, rival habits) and add:
  - **Depth-2 observation-branched MCTS:** evaluate on recorded and synthetic races whether a
    second decision level changes the root move enough to adopt Approach 2.
  - **Tyre allocation limits, 2-tyre changes, used tyres, and mixed compounds:** revisit for
    tyre-limited endurance events once v1 runs end to end.
  - **Rival tyre wear-floor enforcement:** revisit if rivals frequently pit for tyre wear before
    fuel in high-wear races.

---

## Left to the builder

- **Offline calibration & fitting from `D:\LMUData\stops\`, `D:\LMUData\weather\`, and
  `D:\LMUData\real\telemetry.db` (strictly excluding held-out wrench scenarios):**
  - fit and ship offline `compound × wetness` pace and wear-rate priors (`μ_prior`, `Λ`) for
    history-free dry/wet weekends;
  - fit and ship `λ, φ, κ, δ, b` for the rival stop model and verify the held-out bar against the
    fuel-only baseline; check whether LMU AI covers at all;
  - fit the per-track passing-chance prior and duel time loss from close-gap laps;
  - measure class load coefficients (low vs. full fuel on same tyres), pit-stop shape (fuel-only
    vs. tyre-only stop to settle refuel rate and serial/parallel tyres), and Hypercar fuel-vs-energy
    tracking;
  - measure LMU repair durations (needed for the `repair` root/rollout move).
- **Constants & tuning:** tyre wear floor, run-dry `P(dry)` cap (1–2%) and DNF penalty,
  position-tie noise threshold, similarity weights (other track / other build) on held-out
  history, minimum gap when blocked behind a car, simplicity margin for promoting
  `box opposite` / `mirror`, and batch size vs. rollouts-per-second benchmark on one core.
- **Recorder addition:** record LMU's `gameVersion` (`Startup` version), shared with the weather
  model.
- **Lap digest schema:** exact columns/storage format agreed with Race history in `ENGINEER_V2.md`.
- **Tests:**
  - unit tests on synthetic laps with known terms (decoupled fuel & tyre age, right-skewed
    outlier resistance, hidden-fuel short-fill rival, dry-weekend pre-rain prior extrapolation);
  - simulator tests: dry fuel race matches today's `stops_for` stop count; mid-stint rain brings
    Wets forward; drying track brings Slicks back; wear floor prevents running Wets dry past 0%;
    run-dry safety gate rejects risky fuel gambles on a 6-car grid; mid-lap `tire_flat` forces
    tyre change and clears without bodywork repair; live sector-delta damage loss scores repair
    on the incident lap; blocked behind a slower car makes undercut / short-fill / `box opposite`
    beat staying out; `box opposite` stays suppressed when rival stop chance is near zero;
  - ignored back-test over `D:\LMUData\` recordings checking rival stop timing/compound accuracy
    and measuring rollouts/second on one core.

---

## Implementation notes (v1 as built)

Where the build departs from, or pins down, the design above.

- **Priors & general calibration (v2 update):** `shipped_priors.json` now ships universal
  `generic` curves (empty `classes`, optional per-sim `sims` wetness overrides), a tightened
  universal pure-litre load prior (`0.000255 ± 0.000064 / L`), a flat `0.0003` dry-slick
  `age_slope` prior (`>= 1e-4` offline guard), a universal `warmup` thermal prior, and
  net-of-warmup `lane_loss_s` (`27.5 s`). Same-weekend `earlier_laps` and local recording digests
  (`<sim_dir>/.strategy-digests/`, max 64 files, up to 5 loaded off the UI thread) feed directly
  into `WorkerMsg::Digest`. Per-corner cold-tyre warmup is calibrated live from carcass/optimal
  temperatures (or post-stop residual decay when carcass telemetry is absent), applied lap-by-lap
  in the simulator and `StopOptions::time_to_flag_s` (leaving `stop_time_s` and `PaceSums`
  untouched), reset on both new and used garage tyres, and subtracted from `Batch::lane_loss_net`.
- **Offline fitting history (v1 baseline):** `shipped_priors.json` was originally fitted from the LMU recordings in `D:\LMUData` by the
  ignored test `strategy::offline::writes_shipped_priors`, which rewrites the file (run it with
  `just test --release strategy::offline::writes_shipped_priors -- --ignored --nocapture`; about
  30 minutes, nearly all replaying the recordings, and much longer while another process reads
  the same disk). The fit starts from the file's own values, so a knot it no longer measures keeps
  whatever the file holds. Its `source` list says where each number came from; knots the
  recordings don't reach keep their hand-seeded values, and those still marked as guesses (`repair_s_per_severity`, the
  lane loss's spread for other tracks) are guesses. The harness (`strategy/offline.rs`) replays
  each recording through the derived tables into the laps and stops the feed sends the engine
  (`tool/derived/feed/replay.rs`), and fits with the engine's own code where it can:
  - pace knots with `LapPool::fit`, the load and tyre-age slopes pinned at a true-fuel least
    squares within each AI car (`fit_slopes`), because on hidden rival fuel the engine's fit can't
    part load from tyre age (fuel falls one burn a lap as the tyres age one lap). A negative age
    slope is read as the track changing over a stint and not shipped; the engine's fit pins one at
    0 too, which moved LMP2's Wets at the 0.05 knot from +0.151 to +0.076 (their slope there
    measures −0.0067 a lap, which the level had absorbed). Hypercar energy load isn't identified
    by the one Hypercar race and keeps its earlier value: its laps with heavy damage (mostly the
    AI's first-lap scuffs) are left out, leaving 148; kept, the cars' damage being there from the
    start, they give 390 laps and 0.00006 ± 0.00001 a %, but beside a negative tyre-age slope
    (−0.00017 a lap) and a quarter of LMP2's load per unit, so load and age are still tangled;
  - wear from our own laps online only: the curve is drawn for our car alone, and the offline AI
    wears at a scripted rate several times ours at multiplier 1 (about 1.24 %/lap dry against our
    0.67). Our dry knot (0.67 %/lap, 26 laps) and Wets at 0.4 (0.30 %/lap, 26 laps) are measured;
    every other knot keeps its hand-seeded value, so no knot's 99th-percentile draw passes about
    16 %/lap (Wets on a dry track, a guess);
  - stop costs as a grid fit of the stops' stationary time to the engine's own cost, by least
    absolute error, so a stop held far longer than its work (two in 04 stood 68 and 92 s for 7 and
    5 L) doesn't pull it. Tyres changed are counted by wheel from the recorded tyre life, a
    two-tyre stop taking half the four-tyre time: 02's first stops changed two tyres. LMP2
    (offline AI and our own online stop) refuels at 1.90 L/s and then changes four tyres in 18.5 s,
    the typical stop of each group within about a second (a few stand 4–6 s longer): splashes of
    8 L (about 22 s), 38 L (38 s), 50 L (44 s), 74 L on two tyres (48 s) and our 73.1 L on four
    (56.0 s against 57.0). The energy
    cars recharge at 2.38 %/s and then change four tyres in 14.0 s (GT3's tyre-only stops; most
    Hypercar tyre stops changed one wheel, about 4 s). The prior carries the fuel and the energy
    cars' tyre time and order apart, and `estimate_pit_costs` takes the class's;
  - the passing chance with the engine's passing fit over close laps, the car directly ahead taken
    from the line crossings (offline only; see **Passing chance**);
  - the rival stop model by maximum posterior on `rival_stop_terms`, the simulator's own terms.
    `κ` is held at its prior: the AI stops in waves set by fuel and weather, so a stop next to one
    that just stopped isn't evidence of covering (left free it fits about 3). `δ` rests on the
    online race alone: the offline AI drives on with heavy damage and never repairs it (none of its
    stops repaired), so its damage flag is left out. Online, 4 of 65 scored lap ends with heavy
    damage ended in a stop against 8 of 312 without, and `δ` fits 1.43 ± 0.53 (shipped with the
    leave-one-race-out spread, 0.95). Four online stops repaired bodywork; a rival's fill is
    hidden, so a repair's time can't be parted from it and `repair_s_per_severity` stays a guess.
- **Held-out bar (2.3):** leaving one race out at a time, score-and-react scores −621.8 in
  stop-timing log-likelihood over the nine races against −574.9 for the fuel-only logistic (worse
  on 02, 04 and 03r, where the AI stops in waves; better online, −80.9 against −90.3, and level
  elsewhere), so `use_fuel_only_timing` is on and `φ, δ, b` ship from the fuel-only fit
  (−0.996, 1.43, −1.41). In the dry races every AI stop is forced by fuel, so the timing terms are
  fitted on the wet and online races. On the priors the fit starts from, the look-ahead picks the
  compound of 60 of the 99 stops in the wet races, against 33 for keeping the compound (on the
  shipped priors, see **Back-test**).
- **Hidden rival fuel:** traced against the AI's true fuel in the LMP2 races, the inferred fuel is
  off by 7.5 / 9.5 / 9.5 L on average in 02 / 03 / 04 (10–13% of the 75 L tank), 93 / 98 / 98% of
  laps within two posterior spreads, and reads low (bias −2.8 / −9.5 / −9.0 L) from the start in
  03 and 04, where a full start tank reads 7–11 L short and stays so. In 02 it reads 6–11 L high
  after the second stop, its inferred burn having fallen to 2.2 L a lap (2.55 true). Its start prior now counts the mass above the tank as a
  full tank; cut off at the tank, it read every full-tank start about 15 L short from lap 1.
- **Stops across the line:** at Imola the pit box is before the start/finish line, so the refill
  and tyre change land inside the in lap, and any comparison of the in lap's end with the out
  lap's start reads nothing. The feed reads the fuel and energy added from the first to the last
  pit-lane telemetry row, and a new set as tyre life rising from the in lap's start to the out
  lap's end. Tyre changes never depend on `pit_service_*`, which is NULL even for us. Hypercar
  fuel and energy agree: LMU's fuel ratio ties the fuel's laps to the energy's laps exactly, after
  every refill, so modelling energy alone is exact.
- **Back-test:** `strategy::offline::back_test_recordings` (ignored; run it like the fit, about
  17 minutes) checks the hidden fuel (fails above 15% of the tank), the stop compound, and the
  search's call at key moments: a dry fuel stop (02), rain arriving (03), a wet start drying (04)
  and the online race going dry to wet. A stay-out call counts when the plan it leads with takes
  the right compound within 3 laps. Every moment passes: mid-stint it stays out each time, and at
  the in lap it boxes onto the right tyres in 02 (Mediums, lap 28), 04 (slicks after lap 15, by
  17 s over staying out) and online (Wets after lap 28, by 2 s over a short fill on slicks), and in
  03 stays out after lap 14 planning Wets on lap 17, within 3 laps of the AI's switch. The two
  calls it used to miss, 04 at lap 15 and online at lap 28, now pass; between the runs the tyre
  time fell from 28.5 to 18.5 s, the refuel rate from 3.45 to 1.90 L/s and the Wets' offset at
  the 0.05 knot from +0.151 to +0.076, and which of them flipped each call wasn't isolated. On the
  shipped priors the look-ahead picks the compound of 81 of the 98 stops in the wet races, against
  33 for keeping the compound.
- **Search sizes:** batches of 16 races, a snapshot published every 64 races, at most 16,384 races
  per root; an analyst query replays at most the first 256 races.
- **Weather in the simulator:** each race's weather is drawn on a fixed time grid (the root's
  reference lap as the step), and the forecast look-ahead is cached per race at each grid step, so
  every move of a race reads the same weather and look-ahead.
- **Simplicity guard:** besides its time margin, a conditional move (`box opposite`, `mirror`) is
  promoted above staying out or the best `box now` only when its target stops on the root lap in
  10–90% of the races; the same 10–90% split rule decides whether a hinge is shown.
- **Stop surprise:** the modelled chance of the stop a rival just made is taken over the races in
  which it hadn't already stopped before that lap.
- **Fits:** tyre wear priors are in log space, so wear stays positive; the lap-time knots have
  AR(1) priors with ρ = 0.7; the damage residual is capped at 10% of a clean lap and is measured
  only while the car has bodywork damage.
- **Damage measure:** one measure, the sum of the body zones' damage, decides whether a stop
  repaired (damaged at pit entry, none by the out lap's end), what a repair costs (zones ×
  the calibration's `repair_s_per_severity`, read from its published `PitCosts`; the fit currently
  passes the prior through), and whether the live damage residual is measured.
- **Stationary time:** LMU records no pit speed limit, so a stop's stationary time is the span
  from the first to the last pit-lane telemetry row under 1 m/s between the in lap's start and the
  out lap's end. Checked read-only on the recordings: offline AI stops measured 39–46 s; the span
  moves under a second for thresholds between 0.3 and 3 m/s (speed jitters up to about 0.6 m/s on
  the jacks, so summing time under a low threshold undercounts); and it agrees within 0.4 s with
  the `exiting` → NULL interval of `pit_state` on several cars, offline and online.
- **LMU `pit_state`:** `none` → `requested` → `entering` (from pit lane entry) → `exiting` (from
  arrival at the box until the car drives off) → NULL (box to the lane's end) → `none` (back on
  track, as its lap count rises). `stopped` never appears, and some cars go to `entering` without
  `requested`. Standings rows are written on change, so they're sparse. So: our stop is finished
  on `entering`/`exiting` → `none`; a rival's `Entered` fires on `entering`, or `exiting` when the
  entry fell between two reads; its `Left` on any → `none`; and `requested`, `entering` and
  `exiting` all count as committed to stopping at the root.
- **Refits:** a refit for rivals' new laps waits at most 5 s after the last one (a choice, to keep
  the worker searching on a full field); our own laps, new stops, a new session, a new compound and
  our damage refit at once.
- **Race rules in LMU:** none reach the engine yet: LMU's recordings carry no pit window or
  compound-change rule (both NULL), and no minimum stop time is read, so the pit window is always
  open, `min_stop_s` is `None` and `must_change_compound` is false.
- **Bono Cloud digests:** not produced yet; history comes only from the local recordings.
- **Passing chance:** `class_car_ahead` isn't derived from live data yet (it needs the class's track
  order at each lap's line, which the sparse standings don't give reliably), so live laps don't
  update the passing-chance fit and it stays on its prior. The offline fit gets the car ahead
  from the recordings' line crossings instead.
