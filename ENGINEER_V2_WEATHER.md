# Engineer v2: the weather model (design)

The weather model is part of engineer v2. Read `ENGINEER_V2.md` first: it has why v2 exists, the
decisions already made, and how the systems connect. This page is deleted with it when
`engineer-v2` merges into `master`.

## Intent

The strategy search plans stops and tyres against what the weather may do. In LMU, rain is
what most often changes the best strategy, and the search can only be as good as its picture of
the weather. That makes this system the one whose quality limits everything downstream. It has
three jobs:

1. **Wetness.** Given a rain path, say how wet the track will be: how fast wetness rises in rain
   and falls after it.
2. **Rain scenarios.** Given LMU's forecast and the weather now, draw possible rain paths for the
   rest of the session, which the search samples.
3. **Surprise.** Say how surprising the live weather is, so proactive calls can tell an
   unaccounted-for change from one the plan already allowed for.

The pilot wants an engineer that copes with weather nobody listed in advance, without a growing
list of special cases. So the model is a small, general mechanism, learned from data rather than
hand-written rules.

## What LMU's weather actually does

These were measured from 2026-11-30 to 2026-12-03, from two sources (`D:\LMUData\weather` has
`summary.txt` and a `notes.txt` per run):

- a real wet race at Imola (`D:\LMUData\real`);
- 35 offline calibration sessions recorded with Bono's plugin:
  - 01–06 at Imola, on forecast behaviour;
  - 07–15 at Imola, on steady rain, drying from a wet start, hot drying and drying with no cars;
  - 16 at Imola, a 3-hour session from 5:30 PM into dusk;
  - 17–18 at Le Mans, repeating runs 07 and 11;
  - 01r–10r at Imola, repeating runs 01–10 with the continuous `raining` logged;
  - 19–22 at Imola, under the two rain skies not yet seen and flat 30% and 80% forecasts;
  - 23–25 at Imola, drying from soaked with a cold track at midday, at night with warm air, and
    at night with mild air.

The design rests on them.

- **The plugin reports rain in six levels.** Its `rain` only ever takes 0, 0.05, 0.15, 0.30, 0.50
  or 1.00. It's a coarse reading of the web API's continuous `raining`:
  - **Boundaries:** 0.05 from `raining` 0.001, 0.15 from 0.10, 0.30 from 0.20, 0.50 somewhere
    between 0.37 and 0.49, and 1.00 under a storm.
  - **The sky sets where `raining` settles:** drizzle (sky 5) about 0.075, light rain (sky 6) and
    overcast with light rain (sky 7) about 0.16, moderate (sky 8) about 0.30, heavy (sky 9) 0.50,
    storm (sky 10) about 0.68.
- **The game's time scale doesn't speed up wetness.** At x4, the time of day ran four times
  faster, but wetness still changed on the session clock.
- **Wetness comes in six steps.** `track_wetness_average` only takes 0, 0.05, 0.125, 0.4, 0.6 or
  1.0, and `track_wetness_min` stayed 0 throughout.
  - Going up, the average follows the max a little later. Drying, it drops before it.
  - Under drizzle, the average can dip a step and come back within a minute or two.
- **The forecast doesn't mean "rain at that moment".** It gives a rain chance, a sky and a
  temperature at 0, 25, 50, 75 and 100% of each session. It's set once per weekend, covers every
  session, and doesn't change during one.
  - The same forecast, 0/0/0/80/70%, brought rain at 33%, 41%, 41% and 66% of the session: before
    points that said 0%.
  - Rain stopped about 10% early under a point that said 100%.
  - A flat 50% at every point gave rain on and off, two or three times in 20 minutes.
- **Cloud switches halfway between points**, at 12.5, 37.5, 62.5 and 87.5%. In timed races the
  fractions are of the timed length from the green flag.
- **Only Bono's recorder has what the model needs.** LMU's own telemetry (`UserData\Telemetry`)
  has only the minimum path wetness, with no rain and no forecast. Its result files have no
  weather at all.

- **Drying is repeatable.** Two identical drying runs took 314 / 534 / 651 s against
  314 / 562 / 698 s for the same steps.
- **Heat and cars matter only a little.**
  - At 35 °C air, each drying step took about 0.8 of the time.
  - With no AI cars, the 40% step lasted about 30% longer.
- **LMU's "wet at start" setting acts like a starting amount of water.**
- **A session that loads in rain shows its first wet step within about 30 s.** Rain that starts
  mid-session takes 1–7 minutes, even at the same level.

**Fits of the wetness model (below) to all 16 wet sessions.** Each one predicts LMU's wetness
step through every session. The error is the time-averaged distance from the real step, in steps.

| Drying | Error |
|---|---|
| In proportion to the water present | 0.17 |
| At a steady rate | 0.34, and it misses most drying runs |
| Both together | 0.16, with the steady part fitted near zero |

On top of proportional drying:

- **Starting water for sessions that load in rain** brings the error to 0.13.
- **Separate thresholds for falling steps** bring it to 0.125.
  - The track leaves a step when drying at a higher water level than the one at which it entered
    it when wetting.
  - The two soaked-drying runs fit to 0.01–0.04, and a held-out repeat to 0.10.
- **Track temperature and cars** as drying factors improved the 16 sessions they were fitted on,
  but made held-out sessions worse. Those sessions all sat between 36 and 48 °C on track, with one
  run without cars. The dusk run (below) changed that for temperature.
- **Every rain level must be seen to be predicted.** Held out, the only heavy-rain session
  (0.50) is badly predicted, and so is the only 0.30 session.
  - Fitted inflow rises like rain^0.6.
  - A smooth curve over the rain amount, two numbers instead of five, would let a level with few
    examples borrow from its neighbours.

**Runs 16–18, predicted with the model fitted on the first 16 sessions, without refitting**
(`D:\LMUData\weather\fit\wet_newruns.out`, `wet_extra.out`):

- **The track doesn't matter.** Le Mans, 2.8 times Imola's lap length with 24 cars, matched the
  Imola runs it repeated within about 25 s on every wetting and drying step. A per-track factor
  fitted on it comes out at ×1.11, a fraction of the scenario spread.
- **Cold track dries slower.** In the dusk run, the track cooled from 22 to 16 °C and every
  prediction came out early. The drying multiplier that fits each session follows track
  temperature: ×0.45–0.50 at 17 °C, ×0.82–1.11 at 36–40 °C, ×1.35 at 48 °C. That's roughly
  twice as fast per 20 °C. Track temperature and time of day can't be told apart from one dusk
  run.
- **Session length doesn't matter otherwise.** Over three hours, nothing else drifted.
- **The last drying step, to a dry track, was never fitted.** No earlier session dried all the
  way, so its threshold was a guess, and Le Mans hit it after 2446 s against a predicted 5784 s.
  Run 18 now covers it.
- **Refitting on all 19 sessions barely moves the parameters.** The error rises from 0.125 to
  0.163, because the dusk run can't be absorbed without a temperature term.

**The rain model, fitted on all 19 sessions** (`D:\LMUData\weather\fit\rain_*.out`):

- **It rests on 37 rain changes from 8 sessions:** 10 starts, 7 stops, 10 steps up and 10 steps
  down. Rain always moved one level at a time.
- **The plugin's rain value is a coarse reading of a smooth one.** The web API's `raining`
  (`/rest/watch/sessionInfo`) is continuous. The plugin reads 0.05 while it is between 0 and
  0.10, 0.15 between 0.10 and 0.20, and 0.30 above 0.20. In the dusk run, 0.05 was really about
  0.03, which is why wetting at that level was slow.
- **Rain's lead over the forecast is capped.** Short sessions want a lead of about 0.30 of their
  length; the two long ones, the dusk run and the real race, both want about 1500 s.
  `min(0.30 × length, 1500 s)` fits best of the three forms tried.
- **Rain also steps down while at the sky's level.** Under a flat 50% forecast, the game flips
  rain every 100–300 s.
- **Each sky's level:** drizzle 0.05, light 0.15, moderate 0.30, heavy 0.50. The other two rain
  skies never appeared.
- **Held-out calibration of rain timing**, 30 real rain events: the share inside the scenarios'
  10–90% band was

  | Spread on rain timing | Inside the band (ideal 0.80) |
  |---|---|
  | None | 0.63 |
  | A per-scenario offset on the lead | 0.67 |
  | A per-scenario multiplier on the rain rates, log width 0.75 | 0.73 |

  With the lead capped, an offset adds almost nothing. The remaining misses are mostly rain
  stopping early under a flat 50% forecast, which is about switching speed, so the multiplier
  covers them better.

**Runs 01r–10r and 19–22, with the continuous `raining` logged every 2 s**
(`D:\LMUData\weather\fit\rainc_*.out`, `wet_cont.out`). Runs 01–10 were re-recorded with their
original settings, and runs 19–22 fill gaps: the two rain skies never seen, and flat 30% and 80%
forecasts.

- **How `raining` moves:**
  - Every change is an S-shaped ramp lasting about 0.19 of the session length, whatever the
    session's length and the size of the jump.
  - At a steady sky it wanders by 0.01–0.02.
  - Rain starts from 0, creeps for about a minute, then ramps.
  - At session load, `raining` is set straight to the starting point's state.
  - It runs on the session clock, even at time scale x4.
- **As a rain forecast, the five-level model beats every continuous model tried.** Held out over
  17 sessions and 37 crossings of the plugin's level boundaries, the five-level model put 84–86%
  of real crossing times inside the scenarios' 10–90% band (ideal 80%). The best continuous model
  managed 76%, and its error in average rain was nearly twice as large.
- **As the water model's input, the continuous value clearly wins.** Held out over 22 sessions
  and 75 step changes:

  | Rain input to the water model | Next-step error | Wetting steps | Drying steps |
  |---|---|---|---|
  | The plugin's levels | 289 s | 240 s | 394 s |
  | Continuous `raining` | 189 s | 88 s | 404 s |
  | Continuous, plus a temperature term | 178 s | 83 s | 380 s |

  Inflow comes out almost linear in `raining` (p = 0.99).
- **The exponential temperature term fitted badly.** It put the effect at about 0.65% per °C, and
  held out, the dusk run was still predicted 8–14 minutes early. Runs 23–25 (below) show this was
  a poor fit, not a weak effect.

**Runs 23–25: what slows drying at dusk** (`D:\LMUData\weather\fit\wet_dry4.out`,
`dry_intervals.out`, `cars_sample.out`). Three drying runs from a soaked start, at Imola with no
rain:

| Run | Time | Air | Track | Drying steps (s) |
|---|---|---|---|---|
| 11, for comparison | 2:45 PM | 20 °C | 38–40 °C | 314 / 534 / 651 |
| 23 | 2:45 PM, full sun | 5 °C | 23 °C | 417 / 824 / 1049 |
| 24 | 10 PM | 40 °C | 30–32 °C | 487 / 1035 / 1311 |
| 25 | 10 PM | 20 °C | 15–17 °C | 760 / 1556 / 1570 |

- **Track temperature explains the dusk run on its own.** Drying in proportion to track
  temperature in °C, `T/35`, calibrated on the soaked-start runs alone, predicts the dusk run's
  rain-free steps to within a few percent.
- **Darkness doesn't matter.** Run 23 dried slowly in full sun on a cold track. Run 25 dried at
  night exactly as its track temperature predicts. A night factor fitted on the other runs makes
  run 25 too slow, and its value swings from 0.003 to 0.35 depending on which run is held out.
  The API's `dark` is cloud darkness, not night.
- **Cars, drizzle after rain, and drying after rain vs. from a wet start don't explain it.** The
  dusk run had 13–15 cars running while drying, more than the wet-start runs. Its `raining` was
  exactly 0. Its drying fits the same law as the wet-start runs.
- **One exception: run 24, explained by the dew point** (`D:\LMUData\weather\fit\r24_*.out`).
  - At night with 40 °C air, the track dried 1.2–1.7× slower than its track temperature
    predicts. That's 3–7× the spread between repeated runs.
  - With 40 °C air at 55% humidity, the dew point is 29 °C, and the track sat 1–3 °C above it.
    Every other drying run was at least 4 °C above the dew point. Run 24's drying slowed as the
    gap closed: 0.81, 0.64, then 0.61 of the `T/35` rate.
  - **Ruled out:**
    - setup differences: only the air temperature differed;
    - traffic: as many car-metres driven per second as other runs;
    - the clock: the session ran at exactly wall-clock speed;
    - the starting water: the model's later intervals don't depend on it;
    - an air-only humidity term or an "air warmer than track" penalty: both make runs 16 and 25
      worse.
- **Held out over 25 sessions:**

  | Drying factor | Next-step error | Wetting | Drying | Inside the band |
  |---|---|---|---|---|
  | `e^(k·(T − 35))`, as first fitted (22 sessions) | 178 s | 83 s | 380 s | 87% |
  | `e^(k·(T − 35))`, refitted, k = 0.029 | 147 s | 61 s | 281 s | 89% |
  | **`T/35`** | **125 s** | 80 s | 195 s | 87% |

  On the original 22 sessions alone, `T/35` scores 119 s against 178 s. It has no parameter to
  fit, and the drying half-life at 35 °C stays within 257–296 s across the held-out fits.

  With the dew-point factor added (below), the held-out error falls to 104 s overall and 135 s
  for drying. Run 24 itself drops from 339 s to 62 s, and coverage stays at 88%. D comes out at
  1.24–1.36 °C across the held-out fits.
- **The fits stall easily.** Started from default values, they settle in poor optima, which is
  how k first came out at 0.0065. Started from a good solution, they don't.
- **The first numbers shipped sat in a poor optimum too.** They put the first wetting of a dry
  track 82–306 s late in all 8 sessions where rain began on a dry track, and every 1→2 rise
  about 48 s early to make up for it. The first threshold fixes W's scale, so lowering it means
  the inflow and every other threshold moving up together, by about 3.5. Neither fit makes that
  joint move from the old numbers. Started on that path, the held-out next-step error falls from
  104 s to 93 s and the first wettings land within seconds. Drying is unchanged, and one long
  practice that reached full wetness got worse (362 s to 461 s over its 7 step times). Terms for
  slower drying in rain, an inflow floor at onset, and rain read ahead of `raining` were tested
  held out and added nothing (`D:\LMUData\weather\fit\first_wetting\`).

## Goals

- Rain paths that follow how LMU really behaves, including rain arriving before the forecast's
  wet points and rain switching on and off.
- A wetness model that reproduces LMU's step changes within about a minute or two, given the rain.
- Two surprise scores between 0 and 1, plus a short label, for proactive calls.
- Learning from every recorded session, once the session is over.
- Cheap enough to call inside the search's rollouts: thousands of times a second on one core.

## Non-goals

- **Other sims.** v2 is LMU first; without a forecast there's nothing to branch on (see
  `ENGINEER_V2.md`).
- **Pace by wetness.** How fast we are at a given wetness, on each compound, belongs to the race
  estimators. This model gives only the rain and the wetness.
- **A model or factor per track.** Le Mans matched Imola, so all tracks share one set of numbers.
- **Using lap times as a second view of the water.** Every car's sector times drift as water
  builds between the steps LMU reports. That couples this model to the estimators, so it's
  deferred.
- **Changing `scripts/generate_mock_telemetry.py`'s weather.**

## Anti-goals

- **Special cases for particular weather.** No rule for "rain before a 0% point", no hand-written
  drying curve for a given track. Anything the model gets wrong is fixed by better data or a
  better general term, never by a lookup.
- **Learning during a session.** The numbers change only after a session ends, so the plan never
  shifts because the model relearned something mid-race.
- **Treating the forecast as the truth for planning.** The scenarios follow measured behaviour.
  The literal forecast is used only to judge surprise.
- **Blocking the UI thread.** Fitting, sampling and tracking run on background threads.

## Constraints

- **Rely only on documented behaviour.** LMU doesn't document its weather. Everything above is
  measured, so the model learns it rather than assuming it, and keeps working if a game update
  changes it.
- **The recording is wiped when a new weekend loads.** The epoch's reason is "cleared". Learning
  must read a finished session before that happens. What it keeps lives outside the recording.
- **Data is scarce.** There are a handful of wet sessions at one track. Every learned piece must
  behave sensibly with little data, and get better as more arrives.
- **`AGENTS.md` applies:** nothing blocks the UI thread, only documented library behaviour is
  relied on, and the design is the simplest that works.

## Approaches considered

1. **Step model learned by counting.** For each rain level and wetness step, how long it lasts
   before moving, learned from time and counts.
   - Pros: one mechanism for everything.
   - Cons: it has no memory. It treats a step change as equally likely in any minute, no matter
     how long the track has sat at that step. LMU's step times look regular, as if water were
     building up toward the next step. So this model's scenarios would be wider than reality and
     its surprise scores would come late.
2. **A hidden amount of water behind the steps (chosen)**, with calibration runs aimed at it.
   - Rain adds water and drying removes it. LMU's steps are thresholds on the amount.
   - Memory comes for free: time spent in a step is water building toward the next.
   - It has about a dozen numbers.
   - It explained the dip-and-return and the drying timing that approach 1 couldn't.

   **The pilot picked this, with the calibration runs.**
3. **Replaying recorded rain.** Rejected: with a handful of sessions it can only replay what was
   recorded, which is weakest where flexibility matters.

**Rain spells with a start, an end and an intensity** were also rejected. Rain switching on and
off needs extra rules, and they lean toward special cases.

**For rain itself, the step model of approach 1 stays.** The rain levels are LMU's own state, and
the forecast gives the clock that a memoryless rain model lacks.

## The design

### Wetness: hidden water

- **The amount of water W** on the track changes as `dW/dt = inflow(r) − b · W`, where r is the
  continuous rain amount (`raining`).
- **Inflow:** `inflow = c · r^p`, zero when dry. Two numbers, so a rain amount with few examples,
  such as heavy rain, borrows from the others. Today c ≈ 0.22 and p ≈ 0.85, with the first
  rising threshold at 1 and the next at about 6.6.
- **Drying:** proportional to W and to the track temperature in °C, slowing as the track nears
  the air's dew point:
  `drying = b · (T / 35 °C) · (1 − e^(−max(T − Td, 0) / D)) · W`.
  - That's two numbers: b ≈ 0.0023 per second, a half-life of about 5 minutes on a 35 °C track,
    and D ≈ 1.3 °C.
  - Td is the dew point of the forecast's air temperature and humidity (the Magnus formula).
  - The dew-point factor is close to 1 unless the track is within a few degrees of the dew point.
  - Proportional drying beat both drying at a steady rate and a mix of the two.
  - **Decided with the pilot: drying depends on track temperature.** In the form `T/35` it has
    no extra parameter, and held out it beats the exponential form: 125 s against 147 s. It
    explains the dusk run: a cold track, not darkness.
  - In code, T is floored at a small positive value, so a track near 0 °C still dries slowly
    instead of not at all. Tracks below 15 °C have never been measured.
  - **Decided with the pilot: the dew-point factor.** At night with 40 °C air, the track sat
    1–3 °C above the dew point and dried up to 1.7× slower than `T/35` predicts. The factor fixes
    that held out without moving the other runs. Its inputs are in the forecast, so they're known
    before a session starts.
  - **Humidity vs. air temperature is untested.** Humidity was 55% in every recording, the real
    race included, and the game's menus don't set it. So the data can't tell a humidity effect
    from an air-temperature one. If humidity stays at 55% in practice, the difference doesn't
    matter. The recording that would settle it is run 24 repeated at 30% humidity: if humidity
    matters, its drying steps come in around 396 / 657 / 800 s instead of 487 / 1035 / 1311 s.
  - D rests mostly on that one night run, with mild support from run 25. The refit after each
    session sharpens it.
- **No time-of-day, car or track terms.**
  - Darkness had no effect once track temperature was accounted for.
  - Le Mans with 24 cars matched Imola with 18. The one run without cars dried up to 1.3× slower
    at one step, which is not enough to fit a term.
  - Each session's log keeps the time of day, the air temperature, the track and the car count.
    A term is added once held-out sessions show it helps, as one general factor, not a special
    case.
- **Steps are thresholds on W, with separate thresholds going down.**
  - Rising, LMU's reported wetness average steps up when W passes a rising threshold. There are
    five, with the first fixed at 1 to set the scale.
  - Falling, it steps down when W drops below the matching falling threshold, which is at or
    below the rising one.
  - **Known gap:** the last falling threshold, back to a dry track, rests on one session, the
    only one that dried all the way. Held out, it's off by about 30 minutes. It firms up as the
    history gains sessions that dry out.
  - Within any stretch of steady rain, W only moves one way, so the step changes are easy to
    compute.
- **Starting water.** A session starts with W from:
  - the "wet at start" setting, as a fitted multiple of its stored value, when it's set;
  - a fitted starting amount when the session loads in rain;
  - zero otherwise.
- **Average, not max.** The model fits `track_wetness_average`, which is what the derived tables
  and the estimators use.

**Tracking the live water.** The derived thread follows W through the session:

- It integrates the model with the observed `raining`. When the web API doesn't answer, it uses
  the plugin's rain level, at that level's typical `raining` (below).
- When the reported step changes, W is set exactly to the threshold just crossed: that moment
  pins it.
- If W drifts outside the band of the step LMU reports, it's clamped back to the nearest edge.

This estimate is where every scenario starts, so after a puncture stop, a safety car or anything
else, the weather simply carries on from what is actually on the track.

### Rain: a step model driven by the forecast

- **Decided with the pilot: rain is forecast on the plugin's levels, and the water reads the
  continuous amount.**
  - Held out, the level model forecast rain better than every continuous model tried. The
    continuous amount predicted wetness much better.
  - So the scenarios move rain between the plugin's six levels (0, 0.05, 0.15, 0.30, 0.50, 1.00).
    Each level fills the water at its typical `raining`, the average seen at that level in the
    recordings. Live, the tracker uses the real `raining`.
- **States:** the six rain levels. Rain moves between them at rates that depend on the forecast
  around the current moment.
- **The stretch in force.** Each forecast point covers the stretch of the session around it,
  split halfway to the next point, as LMU switches cloud. The stretch in force is the one
  containing the time `t + lead`. The lead is how rain comes before a wet point.
  - The lead is `min(f × session length, cap)`, with f and the cap fitted. Today they're 0.30 and
    1500 s: short sessions scale, long ones don't.
  - In timed races, session fractions run from the green flag.
  - For races decided by laps, use the expected duration. This is unverified: check it against a
    lap race and note what LMU does.
- **The rates:**
  - from dry to rain;
  - from rain to dry;
  - up or down a level while raining, toward the level the stretch's sky implies;
  - down a level while already at the sky's level. This is how rain comes and goes under a
    middling forecast.

  Rain only ever moves one level at a time. Each rate is log-linear in the stretch's rain
  chance. That way a chance with few examples borrows from nearby chances instead of having its
  own sparse cell.
- **Which level each sky implies** is learned from what the recordings show under each sky:
  - drizzle 0.05;
  - light rain, and overcast with light rain, 0.15;
  - moderate 0.30;
  - heavy 0.50;
  - storm 1.00.
- **Reading `raining` live.** The `lmu` crate polls `/rest/watch/sessionInfo` every 2 s, on a
  thread of its own, and only while the game sends scoring. The recorder stores `raining` beside the plugin's rain.
  - The endpoint is undocumented, so our own code handles every case:
    - while a track loads, no answer for 1–4 minutes;
    - at the menus, an empty body;
    - when paused, a frozen value;
    - at a new session, a jump to the new session's starting value.
  - In every one of these, the tracker falls back to the plugin's level, or holds W while the
    session clock stands still.
  - **`localhost` vs `127.0.0.1`:** through `localhost`, a Python client spent about 2 s per
    call on a failed IPv6 attempt, against 11 ms through `127.0.0.1`. The `lmu` crate uses
    `localhost` for every web API call, so the builder checks whether it pays the same delay.
    *(Builder-check call.)*
- **Fitting:** maximum likelihood on the observed rain paths, which is the standard likelihood of
  a continuous-time step model. With smooth rates this is a handful of numbers, not a table of
  counts.

### Scenarios and how the search uses them

The weather model is a generator, not a fixed list.

- **The interface:** given a weather state, the scenario's multipliers, the forecast and a random
  number source, it advances the state by a time step (`scenario::advance`). Rain moves by the
  step model, and W follows the water equation, filled at the sampled level's typical `raining`.
  The dew point comes from the air temperature and humidity of the forecast stretch in force.
  - **The state is five values:** the rain level, the water W, the wetness step, the time and
    the track temperature (`WeatherState`). The step is needed as well as W: rising and falling
    thresholds differ, so W alone doesn't say which step the track is on.
  - **The time is on the forecast's clock:** session time minus the session time the forecast's
    fractions count from (the green flag in races, else 0). `WeatherNow.state` is already on it.
  - **The multipliers** (inflow, drying, rain; `Scenario`) are drawn once per scenario and
    carried with it.
  - **Any mid-scenario state works, with any random source.** The step keeps nothing hidden
    between calls: the rain model is memoryless, and the forecast and fitted numbers are passed
    in. So a caller can branch several continuations from one state, each with its own random
    source, for example the race estimators' look-ahead at rival stops.
  - **Cost:** the step solves W in closed form between rain moves and forecast boundaries, so a
    lap-long step costs a few rain moves, not a loop per second. It allocates nothing.
- **How the search uses it:** inside its rollouts, lap by lap. The search's weather chance steps
  are draws from it, and it re-roots from the tracked live state.
- **Within a scenario, track temperature stays at its current value.** This is the simplest
  choice. Drying is proportional to it, so it matters, but it moves slowly: about 22 → 16 °C
  over the three-hour dusk run. The search restarts from the live temperature at each lap, so
  the error only grows with how far ahead it looks. A trend is added only if held-out long races
  show it's needed. *(Builder-check call.)*
- **A session that hasn't started yet**, such as the race planned from practice, starts with rain
  drawn from the first forecast stretch and a dry track. Its track temperature isn't known, and
  the forecast gives only the air temperature, the sky and, through the start time, the time of
  day. So a small fit from the history predicts it from those three. The recordings show the
  range:
  - 23 °C on track with 5 °C air at 2:45 PM;
  - 37–43 °C with 20 °C air;
  - 47–50 °C with 35 °C air;
  - 19–23 °C in rain or under overcast;
  - about 15 °C at night with 20 °C air.

  *(Builder-check call.)* The game's default "wet at start"
  setting may carry water over from the previous session. That's unmeasured, so the builder
  checks it once offline. Whether the search plans a session before it starts is the search
  thread's decision. *(Builder-check call.)*
- **Model uncertainty is part of every scenario.** Each scenario draws its own multipliers on the
  inflow and drying rates, so the search hedges against our own uncertainty, not only against the
  rain's randomness.
  - **The multipliers are lognormal, and their width is measured on held-out sessions.** For
    each session, the refit scores its step times under a fit that left that session out. The
    width that best explains those held-out step times is the one used. The in-sample residuals
    of the full fit would give too narrow a spread.
  - **How the width is read off:** for each held-out step time, the multiplier that would have
    predicted it exactly; the width is the one whose 10–90% band holds 80% of them.
  - **Today's estimate:** 0.10 in log for inflow (the floor) and 0.21 for drying. With those
    widths, 79% of held-out step times fall inside the 10–90% band (ideal 80%) and 12% before
    the 10% quantile (ideal 10%). The first estimate, 0.5 and 0.7, was measured per session on
    the old numbers and held 99% of them: too wide.
  - **Rain gets one multiplier too, on all its rates.** Today it's about 0.55 in log, with 82% of
    held-out rain changes inside the band. Its width comes from each session's moves against the
    moves expected, less the Poisson noise of a few moves.
    A per-scenario offset on the lead was tried and added almost nothing.
  - Re-estimating the widths means one extra fit per session in the history. It runs in the
    same background job after the session, so it never touches the live path.
- **Considered and dropped: narrowing the multipliers during a session.** The idea was to weight
  the multipliers by how well they explained the session's step times so far. Tested held-out on
  all 16 recorded sessions (`D:\LMUData\weather\fit\narrow.py`), it never improved the median
  error over fixed multipliers. It made drying predictions worse, and its bands were
  overconfident. Most of its gain came from sessions the fit had barely seen, and the wider
  measured band gives the same gain with correct coverage. The live tracker, which pins the
  water at each step change, already does the in-session correcting. The later long and
  second-track runs showed no drift within a session that track temperature doesn't explain.
- **Calibration check:** across held-out sessions, the real step and rain-change times should
  fall evenly across the scenarios' spread. If the real time is earlier than 10% of the scenarios
  much more often than one time in ten, the spread is too narrow.
- **Rough reads for the analyst's digest and the answer path**, such as "rain within 10 minutes
  in 55% of scenarios" or "the track reaches 60% by lap 30 in 40%". These are summaries of
  samples from the same generator. The search's plan format says which weather each plan depends
  on. That belongs to the search, not to this model.

### Surprise

Proactive calls use two scores, each between 0 and 1, computed at each weather change. A rain
change is scored once it has held for 10 s, so a flicker the fits drop isn't scored either. The
plan score's scenarios are drawn again at each of the player's lap starts.

1. **Against the forecast**, as the pilot reads it.
   - **Rain or no rain:** the stretch in force here is the plain one, with no lead. Rain under a
     point with chance c scores 1 − c, and no rain scores c.
   - **Intensity:** rain at least two levels heavier or lighter than the stretch's sky implies
     scores high.
   - **Wetness rising or drying** isn't scored here: the forecast says nothing about it.
2. **Against the plan.**
   - **The scenarios:** at each lap start, the model draws a few hundred scenarios from the live
     state, just as the search does. They come from the same generator, so this score doesn't
     depend on the search's internals. They look two of the last lap's times ahead (1–15
     minutes). A change before the first lap start or past that horizon isn't judged: it has
     no plan score, so it never earns a call.
   - **The score:** 1 minus the share of those scenarios in which the observed change had happened
     by now, in the same direction and at least as far.
   - **What it covers:** rain starting or stopping, a rain level change, and a wetness step
     change. Wetness moving faster than modelled shows up here.

**The rule, decided with the pilot:**

- A weather change earns a call only when it is unlikely on both scores.
- Unlikely only against the forecast, such as early rain the plan expected, stays quiet.
- Unlikely only against the plan also stays quiet, because the pilot wasn't told anything
  different.
- **So wetness moving faster or slower than modelled never earns a weather call on its own.** The
  forecast says nothing about wetness, so it has no forecast score. The spotter already calls the
  change itself, and the search restarts from the real wetness. If that changes the plan, the
  "strategy change" rule speaks.
- If the search starts to prefer another plan, the "strategy change" rule covers it, whatever the
  scores say.

**The thresholds for "unlikely"** belong to the proactive-calls thread.

**With the scores**, the model publishes a short label of what is off, such as "rain, forecast 0%"
or "wetting faster than usual". The analyst uses it to word the call. A session without a forecast
has nothing to be surprised against: its forecast score is 0, and its label says "no forecast".

### Learning after each session

- **When a session ends** (its phase reads "over", a new epoch starts, or the engineer closes), the
  derived thread extracts the session's weather log through the connection it already holds, and
  appends it to the history itself, one line. Then a background job refits: one thread for all of
  Bono, so one refit runs at a time. The game deletes `telemetry.db` when it closes, but can't
  while the derived thread holds it open, so a log read on that connection is never lost.
  - Loading another event deletes every row as the new epoch starts, so the derived thread also
    reads the log at each of the player's lap starts, and learns from that one when the rows are
    gone.
  - Only LMU sessions are followed and learned from, and none while Bono replays a recording.
  - A session whose forecast was never read isn't learned from: its rain would be learned as
    rain under a 0% chance.
  - Bono restarted mid-session logs the session twice. The history keeps the longest log of each
    session: the same track, kind and game build, starting at the same session time and time of
    day.

  The log holds:
  - the forecast;
  - the session's length and kind;
  - the rain-level changes and wetness-step changes, with times;
  - `raining` over the session;
  - the track and air temperatures, the humidity and the time of day over the session;
  - the number of cars running;
  - the track;
  - the game build.

  It does this for every session whose forecast gave any chance of rain, and for any session that
  had rain or wetness. A session that stayed dry under a 50% forecast is evidence against rain:
  leaving it out would make every scenario too wet. *(Builder-check call.)*
- **Each log also records the game's time scale and its "timescaled weather" setting.**
  Calibration showed that wetness runs on the session clock whatever the time scale, so every
  session is learned from with no scaling. The record is kept in case the rain's timing turns out
  to depend on it. *(Builder-check call.)*
- **Where it's kept:** the log is appended to a history file in Bono's data folder (SDL's pref
  path, beside `config.json`).
- **Refitting:** the job refits both models from the whole history and saves the fitted numbers
  to a second small file. The next session loads them at its start.
  - The rain model fits on every session's plugin levels.
  - The water model fits only on sessions whose `raining` is known throughout. Sessions with
    rain but no `raining` are left out, since even their dry stretches start from unknown water.
  - Each level's typical `raining` is refitted too.
  - So is the small fit that predicts track temperature before a session starts.
  - **Every refit starts from the current numbers.** Started from default values, the water fit
    settles in poor optima.
- **Fitting from the whole history** keeps the code simple, because the water model isn't fitted
  from running totals. The history stays small, about one log line per weather change.
- **A fresh install** starts from the calibration sessions, shipped with Bono as a starting
  history: runs 01–25, the reruns 01r–10r, and the real race.
- **Online sessions' logs are kept too, whole.** LMU's session endpoints follow the online server's
  settings, and the forecast endpoint is assumed to do the same. The builder verifies that once in
  an online session with a wet forecast. If it doesn't hold, online logs keep only their wetness
  part, which doesn't need the forecast. *(Builder-check call.)*
- **A refit that fails or gives worse numbers** keeps the previous ones. "Worse" means its error
  on the reference sessions rises by more than a set margin.
- **The reference sessions follow the game build.** They start as the shipped calibration
  sessions. Once the history holds a few wet sessions from a newer build, those become the
  reference instead. Otherwise a game patch that changed the weather would make every correct
  refit look worse, and the model would stay stuck on the old numbers. Older builds' logs stay in
  the history.
- **Where the build comes from:** the `version` LMU passes to the plugin interface's `Startup`
  callback (`InternalsPlugin.hpp`). The header documents it as "version * 1000", but v1.4200
  passes 14200, the same as shared memory's `gameVersion` and the web API's `appBuild`. So it's
  kept as an opaque build number: the model only compares builds, never decodes one. Chosen over
  the shared-memory read because it needs no mapping or mirrored struct layout. A build that
  isn't known (`Startup` never came) is logged as unknown and never triggers a switch of
  reference sessions.

### Where it lives

- **A new module, `src/engineer/weather.rs`**, holds the model:
  - the fitted numbers;
  - the advance step;
  - the live water tracker;
  - the surprise scores;
  - the fitting.

  It's plain Rust over data passed in, so it's easy to unit-test. Its only I/O is reading the
  session from the recording (`history`, `live`) and the history's two files, and its only
  thread is the learning job's (`learning`).
- **The derived thread** (`src/engineer/tool/derived.rs`) already follows the session's rain and
  wetness (`read_cautions`, `wetness`/`rain` series). It feeds the tracker, computes the surprise
  scores at each change, draws the scenarios at each of the player's lap starts, and queues the
  learning job at session end.
- **The live weather state, scores and label** are published behind a short lock for the search
  and proactive calls. They also go into one derived table, `weather_now`, so the analyst's digest
  and the fallback can read them.

## Connections (owned here; mirrored in `ENGINEER_V2.md`)

- **To the strategy search:**
  - the live weather state;
  - the forecast;
  - the advance step, as a function it calls in its rollouts, given its own random number
    source.

  Each scenario's rate multipliers come with the state when a scenario is started.
- **To proactive calls:** the forecast score, the plan score, the label, and the time they were
  computed. Refreshed on each weather change and lap.
- **To the analyst and the answer path:** `weather_now`, plus scenario summaries on request.

## Left to the builder

- **The shipped starting history** is runs 01–25, 01r–10r and the real race. Run 23's
  `telemetry.db` must be kept together with its `-wal` file. The exploratory fits are in
  `D:\LMUData\weather\fit\` and are a reference, not code to port:
  - wetness: `r24_loo.py` (continuous rain input, `T/35` drying with the dew-point factor, the
    version to follow), plus the earlier `wet_dry4.py`, `wet_cont.py`,
    `extract3.py`, `fit4.py`, `wcommon.py`, `fitloo.py`, `wet_newruns.py` and `wet_extra.py`;
  - the scenario spread: `narrow.py`;
  - rain on levels: `rain_extract.py`, `rain_model.py`, `rain_loo.py`, `rain_lead_form.py`;
  - continuous rain, tried and not chosen: `rainc_*.py`;
  - each with its `.out` results.
- **The storm level, 1.00,** may be new to code that names rain levels. Check every place that
  maps the plugin's rain value.
- **Do wetness steps follow a clock?** Check this before fixing the wetness model's structure.
  Some step changes land at the very same session time in different sessions, even with
  different rain histories:
  - 580.8 s and 604.2 s in runs 02 and 03;
  - 18.8 s and 23.6 s in runs 05 and 06.

  LMU may update the reported wetness on a schedule. If it does:
  - the model predicts when W crosses a threshold, and the report changes at the next update;
  - a reported change pins W only to within one update interval;
  - timing errors smaller than the interval are noise, both in fitting and in the surprise
    score.
- **Whether cars earn a drying term**, judged on held-out sessions as the history grows.
- **The optimiser:** a small hand-written Nelder–Mead is enough for about a dozen numbers. Add a
  dependency only if it is clearly simpler.
- **The file formats** of the history and the fitted numbers.
- **Lap-length races:** what the forecast's fractions mean in a race decided by laps. Measure it
  in one offline lap race before relying on the expected duration.
- **Tests:**
  - unit tests on synthetic rain and wetness paths;
  - an ignored test that refits from `D:\LMUData\weather` and checks the held-out error and the
    calibration of the spread.
