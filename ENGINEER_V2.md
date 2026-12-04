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
  - **Laya and Jev:** Laya can't do the arithmetic and is weak without fine-tuning. Jev routing
    (previously planned for System #5) was also replaced in `ENGINEER_V2_ANSWER_PATH.md`: it
    cannot extract values from speech or produce the `wake_analyst` summary, is sensitive to JSON
    field order, and is unnecessary once `strategy_now` and `brief_now` cover routine race calls
    and a parallel zero-thinking LLM Orchestrator + Speculative Easy gives zero added routing
    latency.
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
4. **Analyst and brief.** A slow, high-effort model on Bono Cloud's server, woken by laps and
   events.
   - It reads the search's plans and a digest of the race.
   - It judges what the search doesn't model: damage, safety cars, how the pilot says the car
     feels.
   - It writes the brief: the chosen plan, why, what would change it, and its contingencies.
   - It writes the words of proactive calls.
5. **Answer path.** Designed in [ENGINEER_V2_ANSWER_PATH.md](ENGINEER_V2_ANSWER_PATH.md). Replaces
   the earlier Jev + compiled-analysis + prepared-answers sketch (`strategy_now` and `brief_now`
   already cover pre-computed race strategy and event calls):
   - **Parallel Orchestrator + Speculative Easy (`POST /api/cloud/v1/answer`):** on a pilot turn,
     `bono-web` starts a zero-thinking Orchestrator (`easy | hard`, tailored `ack`, `wake_analyst`)
     in parallel with a buffered Speculative Easy model reading an **enriched v2 snapshot**
     (`cmd_quick` + tyre wear/brakes, own/leader laps, damage/engine temps, `weather_now`,
     `strategy_now`, `brief_now`). If `easy` (~78% of all turns, ~82% in Race), Easy flushes with
     zero added latency (tools: `pit`, simple time/lap/session `schedule`, backup server-intercepted
     `escalate`).
   - **Hard route:** if `hard` (corner loss & coaching, setup/balance, rival/field/sector history,
     strategy what-ifs, 50 Hz incident traces, track layout, SQL conditional `schedule`, or
     stale-brief wrenches), `bono-web` aborts Easy, emits Orchestrator's tailored `ack` once Hard is
     admitted, and streams a stronger Hard model with `score_custom_plan`, derived + raw 50 Hz
     `sql`, `track`, `schema`, `pit`, and full `schedule`.
   - **Cross-model continuity:** desktop keeps a provider-neutral spoken transcript (including
     actually-played proactive calls) across turns and echoes signed `turn_state` within a turn's
     tool loop, preserving acknowledgements, mid-turn steering, reply-language rules, and scheduled
     turns (`mode: "scheduled"`).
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
- **The Answer Path owns live radio Q&A and driving/telemetry lookups.** Easy reads the enriched
  snapshot (`weather_now`, `strategy_now`, `brief_now`, `cmd_quick`) with zero SQL; Hard uses
  `score_custom_plan` (never inventing strategy figures by hand) and read-only derived + raw 50 Hz
  `sql` for corner loss, setup/balance, rival/field history, and incident traces.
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
| The race digest sent to the server, and the brief's format | Analyst and brief | Answer path, proactive calls |
| **Settled** ([ENGINEER_V2_ANSWER_PATH.md](ENGINEER_V2_ANSWER_PATH.md)). Answer Path contract (replaces Jev, compiled-analysis catalogue, and prepared answers): provider-neutral SSE `POST /api/cloud/v1/answer` running a parallel zero-thinking Orchestrator (`{ route, ack, wake_analyst }`) + buffered Speculative Easy; enriched v2 snapshot (`cmd_quick` + tyre wear/brakes, own/leader laps, damage/engine temps, `weather_now`, `strategy_now` with `STRATEGY` fallback, `brief_now`); Easy tools (`pit`, simple time/lap/session `schedule`, server-intercepted `escalate`); Hard tools (`score_custom_plan`, derived + raw 50 Hz `sql`, `track`, `schema`, `pit`, full `schedule`); `mode: "scheduled"` for fired requests; outgoing `wake_analyst` summary to Analyst; incoming actually-played proactive calls appended to the spoken transcript | Answer path | Evaluation, Analyst, Proactive calls |
| A call candidate: text, priority, deadline, expiry | Proactive calls | Analyst |
| Saved recordings in Bono Cloud: for which accounts, when they upload, how history is found and read across them | This page (see **Race history**) | Race estimators |

## Earlier findings to carry over

- **Jev's input (archived — Jev replaced by parallel LLM Orchestrator in `ENGINEER_V2_ANSWER_PATH.md`; kept for historical reference):**
  - The 2026-11-28 Jev experiments used the three earlier spoken exchanges, oldest first, with the
    new question last, a threshold of 0.9, and explicit field order (field order moved Jev's scores).
- **Recorded questions for routing work:** 1,524, plus 776 audited production turns from PostHog
  (2026-11-04 to 2026-12-04), used to benchmark the v2 Orchestrator, Easy, and Hard models.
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
