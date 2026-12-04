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
- **The recording only lasts a weekend.** The game deletes `telemetry.db` when it closes, as the
  race estimators thread reports. Any history older than the current weekend needs another source
  (see **Race history**).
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
4. **Analyst and brief.** Designed in [ENGINEER_V2_ANALYST.md](ENGINEER_V2_ANALYST.md). A slow,
   high-judgment (above-Haiku) background strategist on Bono Cloud, active in Race sessions only
   and woken only at inflection points (FCY/phase changes, damage/overheating, penalties, held
   strategy flips, weather/rival surprises, pit milestones, brief invalidation, or strategy-relevant
   pilot radio remarks) rather than every lap.
   - Desktop runs a single-flight tool loop against a provider-neutral `POST /api/cloud/v1/analyst`
     endpoint in `bono-web`, with `score_custom_plan` and read-only derived-table `sql` (max 4 calls
     per wake).
   - It judges what the strategy engine doesn't model: safety cars / FCY, pilot radio feel and
     intent, reliability/overheating risks, deferred v1 limits, multi-step fixed schedules via
     `score_custom_plan`, and unlisted wrenches. Live non-strategy comparisons (corners, top speed)
     stay in the Answer Path.
   - It keeps a staleness-resistant living brief (`brief_now` lock + derived table): posture,
     chosen call or override, why, pilot context, contingencies, and machine-checkable
     `INVALIDATE_WHEN` tags — never volatile live figures.
   - It writes the words of proactive calls in the pilot's language without repeating the spotter.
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

## Race history (planned, still open)

**Decided:**
- **What's saved.** Bono Cloud accounts will be able to save Bono's whole telemetry recordings
  (`telemetry.db`), not race results.
- **How they're stored.** Recordings are compressed with sqmicro (`D:\Projects\sqmicro`,
  `github.com/racebono/sqmicro`). It is a SQLite VFS that keeps the file compressed with Zstandard,
  at about a third of plain SQLite's size.
- **Which accounts.** It may not be offered to every account; that is still to be decided.
- **Reading without downloading (planned).** sqmicro will get HTTP range reads like bono-export's
  (`D:\Projects\bono-export`): a query fetches only the byte ranges it reads from a saved
  recording, not the whole file.

**What it's for in v2.** Where an account has saved recordings, the engineer's history comes from
them. Each recording holds every car in the session, not just ours. The race estimators can then
take earlier pace, wear and fuel use by car, track, compound and wetness, for us and for rivals and
the class. They need it when the current weekend has few laps on a compound.

**The other candidate source** is LMU's own DuckDB files in `UserData\Telemetry`. They cover the
player's car only.

**Who decides what:**
- **The race estimators thread** settles which source it reads, and how it falls back when there is
  no history.
- **This page** owns the cloud store itself, for now:
  - which accounts get it, and whether the pilot opts in;
  - when a recording uploads. The game deletes `telemetry.db` when it closes, so the upload, or a
    copy kept for it, has to come first.
  - how the engineer finds and reads history across many recordings, and the server-side schema
    in bono-web that serves it;
  - how a saved recording records its sqmicro format version. sqmicro is at 0.1, and its file
    format may still change.

## Connections still to settle

Each one is owned by one thread and read by the others.

| Connection | Owner | Read by |
|---|---|---|
| Events that wake the search and the analyst (contact, flat, damage, flag change, rain onset, rival stop, …) and how they are detected | Strategy search | Analyst, proactive calls |
| The plan format: the top plans, how often each wins, their range, what each depends on, how stable the lead is | Strategy search | Analyst, answer path, proactive calls |
| **Settled and built** ([ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md#connections-owned-here-mirrored-in-engineer_v2md)). Weather scenarios: the engineer tool's `weather()` gives a `WeatherNow`, holding the live `WeatherState`, the `Forecast` and the fitted numbers. The search's rollouts call `scenario::advance` on them, after `start_scenario`, with their own random source. The state and the outlook are on the forecast's clock (session time minus the green flag's in races, else session time); `at`, the state's time, is a session time. Surprise: in the same `WeatherNow`, a forecast score, a plan score (none when the change isn't judged: no scenarios drawn before it, or past their horizon), a short label and the change's session time, scored at each rain change that holds 10 s and each wetness step change, against scenarios drawn at each of the player's lap starts. LMU only. The `weather_now` derived table for the analyst and the answer path. Learning: each LMU session's log is read with `history::extract(conn, epoch, upto)`, `upto` being the forecast and rules generations seen while the session ran | Weather model | Strategy search, proactive calls, analyst, answer path |
| Rival stop windows; pace and wear by compound and wetness, with confidence | Race estimators | Strategy search, answer path |
| **Settled** ([ENGINEER_V2_ANALYST.md](ENGINEER_V2_ANALYST.md)). Race digest sent per stateless wake (untrusted-telemetry framed): header/wake triggers + since-last-wake diff, `strategy_now`, `weather_now`, live car/rules/pit-menu state (`cmd_quick` + `LmuPit::read()` + static `tires_in_garage`), previous brief, recent pilot remarks, recent spotter calls, and last emitted proactive call. Brief published behind a short lock and mirrored into 1-row derived table `brief_now` (`posture`: `trust_engine` \| `override_engine` \| `wait_and_see`, `call`, `why`, `pilot_context`, `contingencies`, machine-checkable `invalidate_when` tags + note; no volatile live figures). Expects a lightweight `wake_analyst` flag + 1-line remark summary from Answer Path when the pilot reports car feel, intent, or constraints | Analyst and brief | Answer path, proactive calls |
| The analysis catalogue, Jev's options and the fallback's tools | Answer path | Evaluation |
| A call candidate: text, priority, deadline, expiry | Proactive calls | Analyst |
| Saved recordings in Bono Cloud: for which accounts, when they upload, how history is found and read across them | This page (see **Race history**) | Race estimators |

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

The parent brainstorm: [Race engineer alternative designs](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/44c6d7d5-15b7-48ec-abb8-14cdbd548ae1).

- Weather model:
  [Engineer v2: weather model](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:9fbc682cac40e1d062532896f5f4202563919431b87eaaa07f170e05388b8f0f)
- Race estimators:
  [Race Estimators: Online Rival Data](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/131eb7a9-0a1d-43d3-90d3-864b1a3c2f8a)
- Strategy search:
  [Race Strategy Optimization via MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/725c1760-6e9b-43e0-b29b-17b0fbeb9582)
- Analyst and brief:
  [Engineer v2: analyst and brief](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:6c17c86607530742ccccf5c5a3654b89aa5494c8463b50632cf738e2af90ac85)
- Answer path:
  [Engineer v2: answer path](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:0e12421259d89ff5474e4a46575b0b2998ce794e8b35b3b1a7a30ab6dc144ff2)
- Proactive calls and speech scheduler:
  [Engineer v2: proactive calls and speech scheduler](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:bcf2138fb79291643f30c985fdfff800efcd9ecc5027305b205ca87930840e31)
- Evaluation:
  [Engineer v2: evaluation](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:9d4d7f952cf7d341df03a7872ea12b0c4696859943f1c1e6828263bb7216c261)
