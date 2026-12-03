# Engineer v2: architecture and connections

This is the shared page for the engineer v2 design threads. It is not a design. Each system below
is designed in its own brainstorming thread. This page holds what the systems share: why v2
exists, the decisions already made, who owns what, and what passes between the systems. When a
thread changes a connection, it updates this page on the `engineer-v2` branch in the same change.
The page is deleted when the branch merges into `master`.

## Why

Today one model conversation (Haiku 5.5 on Bono Cloud) does every job in one pass:

- it finds the data, by writing SQL against the derived tables;
- it does the arithmetic;
- it makes the racing call;
- it writes a short spoken reply in the right language.

It follows a dense rulebook (`skill/SKILL.md`) and a per-question snapshot. Each failure has
tended to become another rule. At `low` effort it is fast but fails hard and unplanned questions.
At `high` it is accurate but slow on everything. A router choosing the effort per question was
the latest attempt to fix this inside the same design.

v2 splits those jobs. Code works problems out continuously in the background. Models read the
results and judge.

## Goals

- **Speed:** p90 reply time like one conversation at `low`, and a median of about 5 s at most on
  hard answers.
- **Accuracy:** graded accuracy like one conversation at `high`. Speed and accuracy are measured
  side by side in the same batch, because API speed drifts between runs.
- **Flexibility:** sound calls in situations nobody listed, such as a puncture or a safety car.
  Wrench scenarios are held-out tests: nothing is tuned against a specific one, and an unplanned
  case is never turned into a lookup.
- **Proactivity:** the engineer speaks unasked when it matters (see **Proactive calls**).

## Non-goals and rejected approaches

- **Other providers:** v2 assumes Bono Cloud only, for now. Claude, Ollama and OpenAI-compatible
  providers aren't supported.
- **Other sims:** the first version is LMU only, because it is the only sim with a forecast.
  iRacing and RaceRoom come later. Without a forecast, the strategy search still plans fuel and
  tyre stops, but it has no weather to branch on.
- **A setting to switch engineers:** v2 lives on the `engineer-v2` branch until it is fully
  implemented. `master` keeps today's engineer.
- **Rejected, already tried early in the project and too slow:**
  - a racing query language that replaces SQL with combinable domain tools;
  - a crew of specialist prompts behind a dispatcher.
- **Rejected for this job:**
  - **Laya:** it can't do the arithmetic, and it is weak without fine-tuning. Jev does the
    routing.
  - **Automatic prompt search against the evals:** it tunes to the tests.
  - **Search-based driving coaching:** the corner data isn't precise enough yet.
- **Deferred:**
  - fine-tuning a fast model;
  - track calibration by trace alignment;
  - fuel-saving placement, meaning which corners to lift in.

## Constraints

- **The telemetry is local.** It lives in the recorder's SQLite on the pilot's PC. Server-side
  parts get uploaded digests, or call back to the desktop as today's tool calls do.
- **Bono Cloud's request settings live in bono-web**, not in this repo:
  - the request code: `src/lib/cloud-protocol.ts` and `src/lib/cloud-api.ts`;
  - the effort: `CLOUD_REASONING_EFFORT` in `wrangler.jsonc`;
  - the docs: `docs/cloud-ai.md`.

  A server-side part is designed together with that repo.
- **`AGENTS.md` applies:**
  - Nothing blocks the UI thread. The search, estimators and scheduler run on background threads
    and share results behind short locks.
  - Only documented library behaviour is relied on.
  - Every design is the simplest one that works.

## The systems

```
recorder SQLite ──▶ derived tables (exist: src/engineer/tool/derived.rs)
                         │
          ┌──────────────┼──────────────────┐
          ▼              ▼                  ▼
    weather model   race estimators    event detector
          │              │                  │ (wakes the search and the analyst)
          └──────┬───────┘                  │
                 ▼                          │
          strategy search ◀─────────────────┤
                 │ plans                    │
                 ▼                          ▼
     analyst and brief (server) ◀───────────┘
        │ brief            │ call candidates
        ▼                  ▼
   answer path       proactive calls and speech scheduler ──▶ voice (shared with the spotter)
   (pilot asks)
```

1. **Weather model.** Designed in [ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md).
   - Wetness: a hidden amount of water that rain fills and that dries in proportion to itself,
     faster on a hotter track and slower when the track nears the air's dew point.
     LMU's wetness steps are thresholds on it. A live tracker fills it from the web API's
     continuous rain value and pins it at each reported step.
   - Rain: a step model over the plugin's six rain levels, with rates driven by the forecast
     (`lmu/src/forecast.rs`).
   - Scenarios: an advance step the search calls in its rollouts. Each scenario carries its own
     rate multipliers, with a spread measured on held-out sessions.
   - Surprise: one score against the forecast and one against the plan's scenarios.
   - Learning: after each session (never during one), a background job adds the session's weather
     log to a history and refits from all of it. A fresh install starts from the calibration runs.
2. **Race estimators.**
   - Rivals' hidden state: fuel load and tyre age, where the sim doesn't report them, giving
     estimated stop windows (for example, with a particle filter fitted to their lap times and
     stint lengths).
   - Our pace and wear by compound and wetness. They borrow from earlier sessions and the class
     while our own laps are few, and they carry a confidence.
3. **Strategy search.** A receding-horizon tree search that runs all the time on its own
   background thread on the desktop.
   - It has chance steps for the weather and for opponents' stops.
   - It re-roots on what actually happened, at each lap and on events.
   - It publishes the top plans.

   It is designed in
   [Race Strategy Optimization via MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/725c1760-6e9b-43e0-b29b-17b0fbeb9582).
4. **Analyst and brief.** A slow, high-effort model on Bono Cloud's server, woken by laps and
   events.
   - It reads the search's plans and a digest of the race.
   - It judges what the search doesn't model: damage, safety cars, how the pilot says the car
     feels.
   - It writes the brief: the chosen plan, why, what would change it, and its contingencies.
   - It writes the words of proactive calls.
5. **Answer path.** A pilot's question goes to one of two routes:
   - **Compiled analysis:** Jev picks the analysis and its references (which car, which
     window). Code computes it, and a fast model phrases the result with the brief in view.
   - **Fallback:** when Jev isn't confident, a fast model answers from the brief, the snapshot,
     the search's digest and a few tools.

   Likely analyses are prepared ahead of time after an event.
6. **Proactive calls and speech scheduler.**
   - It decides when a change is worth a call, and holds a new plan until it is stable.
   - It times each call against the next straight, from the call's spoken length.
   - It stays out of braking zones, gives way to the spotter, and drops calls that have expired.
7. **Evaluation.** It decides when the branch is fully implemented. It measures p90 and graded
   accuracy against today's engineer on recorded races and the synthetic fixtures, with the
   wrench scenarios held out.

The build order follows the arrows: weather model and estimators, then the search, then the
analyst, then the answer path and proactive calls. Evaluation runs throughout.

## Ownership rules

- **The strategy search owns every strategy number:** stops, fuel to add, tyre choice, timing,
  and how each plan fares across outcomes. Nothing else computes them.
- **The analyst owns judgment only.** It never computes a figure: it asks the search, for example
  by having it score a plan it wants compared.
- **Compiled strategy analyses read the search's output.** Driving and status analyses (corner
  loss, tyre condition, damage) are plain Rust over the derived tables.
- **The spotter keeps calling the fact of a change** (weather, flags, car alerts). The engineer
  adds what the change means for us, and never repeats the spotter.

## Proactive calls (decided)

- **What earns a call.** The engineer speaks unasked only for:
  - a sudden or unaccounted-for change in race conditions;
  - a change in the preferred strategy.

  Everything else waits until the pilot asks.
- **"Unaccounted for" is measured.**
  - **Weather:** a change earns a call only when it is unlikely both against the forecast, as the
    pilot reads it, and against the plan's scenarios. Early rain the plan expected stays quiet.
    So does wetness moving faster or slower than modelled: the spotter calls the change, and if
    it moves the plan, the strategy-change rule speaks. The scores are defined in
    [ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md#surprise).
  - **Rivals:** a rival stopping far outside its estimated window.

  A change the plan already allowed for stays quiet.
- **A strategy change must hold before it is called.** The new plan must lead clearly, stay
  ahead across a few re-searches, and call for action soon. A small timing shift waits until
  the pilot asks or the stop gets close.
- **Rival estimates are never calls by themselves.** They are said only when they change our plan.
- **The analyst writes the call and the scheduler picks the moment.** If the moment passes or the
  plan changes again first, the call is dropped.

## Connections still to settle

Each one is owned by one thread and read by the others.

| Connection | Owner | Read by |
|---|---|---|
| Events that wake the search and the analyst (contact, flat, damage, flag change, rain onset, rival stop, …) and how they are detected | Strategy search | Analyst, proactive calls |
| The plan format: the top plans, how often each wins, their range, what each depends on, how stable the lead is | Strategy search | Analyst, answer path, proactive calls |
| **Settled** ([ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md#connections-owned-here-mirrored-in-engineer_v2md)). Weather scenarios: the live weather state, the forecast, and an advance step the search calls in its rollouts with its own random source. Surprise: a forecast score, a plan score, a short label and their time, refreshed on each weather change and lap. The `weather_now` derived table for the analyst and the answer path | Weather model | Strategy search, proactive calls, analyst, answer path |
| Rival stop windows; pace and wear by compound and wetness, with confidence | Race estimators | Strategy search, answer path |
| The race digest sent to the server, and the brief's format | Analyst and brief | Answer path, proactive calls |
| The analysis catalogue, Jev's options and the fallback's tools | Answer path | Evaluation |
| A call candidate: text, priority, deadline, expiry | Proactive calls | Analyst |

## Earlier findings to carry over

- **Jev's input (chosen 2026-11-28):**
  - The router input was the three earlier spoken exchanges, oldest first, with the new question
    last, and a threshold of 0.9.
  - The order of the fields in Jev's input moves its scores, so set the order explicitly; don't
    rely on a serializer's key order.
  - Re-pick the threshold whenever the input or its order changes.
- **Recorded questions for routing work:** 1,524, already used to score router inputs.
- **Existing evaluation tools:**
  - the `skill_evals` harness and the eval notes: `skill/evals/`, and `skill_evals` in
    `src/engineer/tool.rs`;
  - synthetic fixtures, including races that change between dry and wet:
    `scripts/generate_mock_telemetry.py`;
  - a tool that cuts a recording to a moment in it: `scripts/cut_recording.py`.

## Threads

- Weather model: *(link added on launch)*
- Race estimators: *(link added on launch)*
- Strategy search:
  [Race Strategy Optimization via MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/725c1760-6e9b-43e0-b29b-17b0fbeb9582)
- Analyst and brief: *(link added on launch)*
- Answer path: *(link added on launch)*
- Proactive calls and speech scheduler: *(link added on launch)*
- Evaluation: *(link added on launch)*
