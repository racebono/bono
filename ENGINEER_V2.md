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

- **Other providers:** BYOK providers (Claude, Ollama, and OpenAI-compatible) run v2 Easy + Style
  + Race commentary over the same stateless `SpokenTranscript` and enriched snapshot path, without
  `escalate`. Orchestrator, Hard, and the Race Analyst remain Bono Cloud-only.
- **Other sims:** the first version is LMU only, because it is the only sim with a forecast.
  iRacing and RaceRoom come later. Without a forecast, the strategy engine still plans fuel and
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
- **One recording file covers one weekend.** Each weekend rotates to a fresh `bono-vfs` container
  under `%LOCALAPPDATA%\bono\recordings\<sim>\` (or a user-chosen folder), finalized after the
  simulator exits and managed through the Recordings window. Cross-weekend history still needs a
  multi-recording reader or cloud store (see **Race history**).
- **Bono Cloud's request settings live in bono-web**, not in this repo:
  - the request code: `src/lib/cloud-protocol.ts` and `src/lib/cloud-api.ts`;
  - the effort: `CLOUD_REASONING_EFFORT` in `wrangler.jsonc`;
  - the docs: `docs/cloud-ai.md`.

  A server-side part is designed together with that repo.
- **`AGENTS.md` applies:**
  - Nothing blocks the UI thread. The strategy engine and the scheduler run on background threads
    and share results behind short locks.
  - Only documented library behaviour is relied on.
  - Every design is the simplest one that works.

## The systems

```
recorder SQLite ──▶ derived tables (exist: src/engineer/tool/derived.rs)
                         │
          ┌──────────────┼──────────────────┐
          ▼              ▼                  ▼
    weather model ──▶ strategy engine ◀── event detector
                         │ plans and reads  │ (wakes the engine and the analyst)
                         ▼                  ▼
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
2. **Strategy engine.** Designed in [ENGINEER_V2_STRATEGY.md](ENGINEER_V2_STRATEGY.md). It
   replaces the race estimators and the strategy search, so that one race simulation gives every
   strategy number. It runs on one background thread on the desktop:
   - Calibration, in every session and with no simulation: pace by compound, wetness, tyre age
     and load; fuel or energy use; pit costs; our tyre life; passing chance; and LMU rivals'
     hidden fuel and tyre age. It borrows from shipped priors, earlier sessions and the class while
     our own laps are few, and carries the spread.
   - Simulation and search, in races: one full-field simulator in track order, driven by the
     weather model's scenarios and a fitted rival stop model. Each of our moves for the end of this
     lap (stay out, box now, `box opposite` or `mirror` a car) is scored on the same simulated
     races, with a paired lead and error. It re-roots at each lap and on events.
   - Rival stop projections, and how surprising a rival's stop was, come from the same
     simulations.
3. **Analyst and brief.** Designed in [ENGINEER_V2_ANALYST.md](ENGINEER_V2_ANALYST.md). A slow,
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
4. **Answer path.** Designed in [ENGINEER_V2_ANSWER_PATH.md](ENGINEER_V2_ANSWER_PATH.md). Replaces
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
5. **Proactive calls and speech scheduler.** Designed in
   [ENGINEER_V2_PROACTIVE.md](ENGINEER_V2_PROACTIVE.md).
   - Shared thresholds (`ProactiveThresholds`) drive weather surprise, rival stop surprise, and
     two-speed strategy flip detection (within-root convergence for this-lap moves/cancellations;
     multi-restart stability on `follows` for near-term shifts while staying out).
   - `Urgent` calls play immediately anywhere on track; `Normal` calls and fired pilot-scheduled
     turns wait for reference-lap quiet windows from `derived.rs` (`Trace::braking_zones()`) long
     enough for their exact pre-synthesized audio length.
   - Gives way to the spotter (urgent and queued non-urgent), keeps pilot Q&A immediate, drops
     expired/invalidated/superseded calls, and feeds true `played`/`dropped` outcomes back to the
     Analyst and Answer Path's `SpokenTranscript`.
6. **Commentary and session mood.** Lives in `src/engineer/commentary/`. The engineer's unasked
   remarks (rivals, pace, the car, the race's milestones), in every simulator and kind of session,
   and the mood that colours how he talks with the `Spicy` style. Two settings, both on by default:
   `proactive_commentary` and `engineer_style` (`Spicy` or `Neutral`). Runs on Bono Cloud and BYOK
   providers.
   - `derived.rs` publishes a `PulseSample` with each progress snapshot. `PulseTracker` picks the
     moments worth a word and keeps the mood, with no I/O: a routine remark at most every 90 s, none
     on a race's first lap, under caution or on a qualifying flying lap. A mistake is only held
     against the pilot when nobody else can have had a hand in it.
   - A background worker has Easy write each moment: on Bono Cloud through `POST /api/cloud/v1/answer`
     with `mode: "motivation"` (sharing the account's lease, never starting a trial), and on BYOK
     through the provider's stateless Easy client with zero tool rounds and zero retries. Easy may
     answer `[SILENCE]`, and an active pilot turn cancels any in-flight remark.
   - It's the speech scheduler's last lane, behind the spotter, the pilot, the Analyst's calls and
     scheduled turns. A remark waits for a straight long enough for it for at most 45 s, or 90 s
     if it's a warning (fuel, tyres, track limits), and Easy is told 16 words so most straights do.
     A warning goes alone. An Analyst call drops a remark, as does a change of place for one about a
     pass or a battle; one cut into by the spotter resumes after if it still holds, while pilot
     speech or an urgent Analyst call drops the rest. Played, it's in `SpokenTranscript` like a
     proactive call.
7. **Evaluation.** It decides when the branch is fully implemented. It measures p90 and graded
   accuracy against today's engineer on recorded races and the synthetic fixtures, with the
   wrench scenarios held out.

The build order follows the arrows: weather model, then the strategy engine, then the analyst,
then the answer path and proactive calls. Evaluation runs throughout.

## Ownership rules

- **The strategy engine owns every strategy number:** stops, fuel to add, tyre choice, timing,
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
- **A strategy change must hold before it is called.** Two-speed stability
  ([ENGINEER_V2_PROACTIVE.md](ENGINEER_V2_PROACTIVE.md)): this-lap moves and cancellations require
  within-root convergence (`>= 256` races across `>= 2` snapshots) with a clear paired lead over
  the best distinct unconditional call; near-term future-stop shifts while staying out (`follows`
  within ~5 laps) require `>= 2` consecutive re-roots. A small timing shift waits until the pilot
  asks or the stop gets close (`ApproachingStop` allows one short pit-wall heads-up per stint;
  `TrackLimitWarning` stays silent in `brief_now`).
- **Rival estimates are never calls by themselves.** They are said only when they change our plan.
- **The analyst writes the call and the scheduler picks the moment.** `Urgent` calls play
  immediately anywhere on track (yielding to the spotter and pilot speech); `Normal` calls and
  fired pilot-scheduled turns wait for a quiet stretch long enough for their exact spoken length.
  If the moment passes or the plan changes again first, the call is dropped.

## Race history (planned, still open)

**Decided:**
- **What's saved.** Bono Cloud accounts will be able to save Bono's whole telemetry recordings
  (the finalized `.db` containers), not just race results.
- **How they're stored.** Recordings are stored with `bono-vfs`
  (`github.com/racebono/bono-vfs`), a SQLite VFS backed by a log-structured compressed container
  using the `Spec::bono_split(0, -2)` precision profile (~45–58× smaller than plain SQLite, around
  0.7 GiB per 24 h of racing). While a simulator is running, Bono optimizes closed chunks in the
  background; once idle, it finalizes `.live.db` containers to `.db` and keeps them locally under
  `%LOCALAPPDATA%\bono\recordings\<sim>\` (or the custom folder chosen in the Recordings window)
  until the pilot deletes them.
- **Which accounts.** It may not be offered to every account; that is still to be decided.
- **Reading without downloading (planned).** `bono-vfs` containers can be paired with HTTP range
  reads so a query fetches only the byte ranges it reads from a saved recording, not the whole file.

**What it's for in v2.** Where an account has saved recordings, the engineer's history comes from
them. Each recording holds every car in the session, not just ours. The strategy engine can then
take earlier pace, wear and fuel use by car, track, compound and wetness, for us and for rivals and
the class. It needs it when the current weekend has few laps on a compound.

**The other candidate source** is LMU's own DuckDB files in `UserData\Telemetry`. They cover the
player's car only.

**Who decides what:**
- **The strategy engine thread** settles which source it reads, and how it falls back when there is
  no history.
- **This page** owns the cloud store itself, for now:
  - which accounts get it, and whether the pilot opts in;
  - when a finalized local `.db` recording uploads (now that recordings are kept locally under
    `%LOCALAPPDATA%\bono\recordings\` rather than deleted on game exit, upload can happen after
    idle finalization without racing simulator shutdown);
  - how the engineer finds and reads history across many recordings, and the server-side API that
    serves it;
  - how a saved recording records its `bono-vfs` container format version (`bono-vfs` is at 0.1,
    and its file format may still change).

## Connections still to settle

Each one is owned by one thread and read by the others.

| Connection | Owner | Read by |
|---|---|---|
| Events that wake the search and the analyst (contact, flat, damage, flag change, rain onset, rival stop, …) and how they are detected | Strategy engine | Analyst, proactive calls |
| **Settled and built** ([ENGINEER_V2_STRATEGY.md](ENGINEER_V2_STRATEGY.md#outputs--connections-owned-here-to-replace-two-rows-in-engineer_v2md); the history digests from Bono Cloud aren't built yet). Plans, in races: the top 3 moves, plus `stay out` and the best `box now` always, each with the expected class position and laps or time at the flag (p10–p90), the chance of running dry, the paired lead over the next move ± error in positions and in seconds (plus `lead_over_distinct_call` on rank 1 over the best distinct unconditional call, [ENGINEER_V2_PROACTIVE.md](ENGINEER_V2_PROACTIVE.md)), how many restarts it has led, what it hinges on and what typically follows. `score_custom_plan` scores a lap-1 move or a fixed stop schedule for the analyst on the same simulated races. Reads, in every session: our pace by compound at the current wetness (with spread and source), fuel or energy per lap, tyre life, the recent pace residual and pit costs. Per class rival, in races and from the same simulations: the next stop lap (median, p10–p90), the likely compound, and the modelled stop chance on the lap a rival actually pitted. Behind one short lock, mirrored into the `strategy_now` derived table | Strategy engine | Analyst, answer path, proactive calls |
| **Settled and built** ([ENGINEER_V2_WEATHER.md](ENGINEER_V2_WEATHER.md#connections-owned-here-mirrored-in-engineer_v2md)). Weather scenarios: the engineer tool's `weather()` gives a `WeatherNow`, holding the live `WeatherState`, the `Forecast` and the fitted numbers. The search's rollouts call `scenario::advance` on them, after `start_scenario`, with their own random source. The state and the outlook are on the forecast's clock (session time minus the green flag's in races, else session time); `at`, the state's time, is a session time. Surprise: in the same `WeatherNow`, a forecast score, a plan score (none when the change isn't judged: no scenarios drawn before it, or past their horizon), a short label and the change's session time, scored at each rain change that holds 10 s and each wetness step change, against scenarios drawn at each of the player's lap starts. LMU only. The `weather_now` derived table for the analyst and the answer path. Learning: each LMU session's log is read with `history::extract(conn, epoch, upto)`, `upto` being the forecast and rules generations seen while the session ran | Weather model | Strategy engine, proactive calls, analyst, answer path |
| **Settled** ([ENGINEER_V2_ANALYST.md](ENGINEER_V2_ANALYST.md)). Race digest sent per stateless wake (untrusted-telemetry framed): header/wake triggers + since-last-wake diff, `strategy_now`, `weather_now`, live car/rules/pit-menu state (`cmd_quick` + `LmuPit::read()` + static `tires_in_garage`), previous brief, recent pilot remarks, recent spotter calls, and last emitted proactive call. Brief published behind a short lock and mirrored into 1-row derived table `brief_now` (`posture`: `trust_engine` \| `override_engine` \| `wait_and_see`, `call`, `why`, `pilot_context`, `contingencies`, machine-checkable `invalidate_when` tags + note; no volatile live figures). Expects a lightweight `wake_analyst` flag + 1-line remark summary from Answer Path when the pilot reports car feel, intent, or constraints | Analyst and brief | Answer path, proactive calls |
| **Settled** ([ENGINEER_V2_ANSWER_PATH.md](ENGINEER_V2_ANSWER_PATH.md)). Answer Path contract (replaces Jev, compiled-analysis catalogue, and prepared answers): provider-neutral SSE `POST /api/cloud/v1/answer` running a parallel zero-thinking Orchestrator (`{ route, ack, wake_analyst }`) + buffered Speculative Easy; enriched v2 snapshot (`cmd_quick` + tyre wear/brakes, own/leader laps, damage/engine temps, `weather_now`, `strategy_now` with `STRATEGY` fallback, `brief_now`); Easy tools (`pit`, simple time/lap/session `schedule`, server-intercepted `escalate`); Hard tools (`score_custom_plan`, derived + raw 50 Hz `sql`, `track`, `schema`, `pit`, full `schedule`); `mode: "scheduled"` for fired requests; outgoing `wake_analyst` summary to Analyst; incoming actually-played proactive calls appended to the spoken transcript | Answer path | Evaluation, Analyst, Proactive calls |
| **Settled** ([ENGINEER_V2_PROACTIVE.md](ENGINEER_V2_PROACTIVE.md)). `ProactiveCallCandidate`: `text` (single-line plain TTS, `<= 40` words), `lang`, `priority` (`urgent` \| `normal`), `deadline` (`pit_entry_this_lap` \| `end_of_lap` \| `after_laps:<N>` \| `after_seconds:<N>`), `invalidate_when` (reusing `InvalidateTag`). Desktop wraps in `QueuedCall` with `id`, `baseline` (`BriefCheckState` + time), `epoch`, and optional `strategy_move_id` (`TrustEngine` depth-1 flips only); reports `CallOutcome` (`pending` \| `played` \| `dropped`) back to the Analyst for `LAST_PROACTIVE_CALL`, and invokes the played-call hook only on `played` (for Answer Path's `SpokenTranscript`). Shared `ProactiveThresholds` read by `feed.rs`, `analyst/gate.rs`, and `analyst/worker.rs` | Proactive calls | Analyst, answer path, strategy engine |
| **Settled and built**. Session mood: `MoodNow` (level, score, reasons and the epoch it's about) on the engineer tool, with the `Spicy` style only. `cmd_quick` has it as one `MOOD` line and the race digest as `MOOD:`. Urgent calls ignore it | Commentary | Answer path, analyst |
| Saved recordings in Bono Cloud: for which accounts, when they upload, how history is found and read across them | This page (see **Race history**) | Strategy engine |

## Earlier findings to carry over

- **Jev's input (archived — Jev replaced by parallel LLM Orchestrator in `ENGINEER_V2_ANSWER_PATH.md`; kept for historical reference):**
  - The 2026-11-28 Jev experiments used the three earlier spoken exchanges, oldest first, with the
    new question last, a threshold of 0.9, and explicit field order (field order moved Jev's scores).
- **Recorded questions for routing work:** 1,524, plus 776 audited production turns from PostHog
  (2026-11-04 to 2026-12-04), used to benchmark the v2 Orchestrator, Easy, and Hard models.
- **Existing evaluation tools:**
  - the eval cases/notes (`skill/evals/`) and `answer_tools_stdio` in `src/engineer/tool.rs`;
  - synthetic fixtures, including races that change between dry and wet:
    `scripts/generate_mock_telemetry.py`;
  - a tool that cuts a recording to a moment in it: `scripts/cut_recording.py`.

## To revisit once v2 is implemented and tested

Choices made to keep the first version simple. Each is checked once the full system runs end to
end and the evaluation has scored it.

- **Rival stop behaviour for people** (race estimators, decided 2026-12-03). The rival stop model's
  parameters are fitted on AI cars (`control` = `ai`) plus one online race, and used for every
  rival, people included. Revisit: test how well it predicts people's stops in online races
  (`control` = `remote`), and fit people separately if it doesn't.
- **Rivals' habits** (race estimators, decided 2026-12-03). The stop model has one habit term,
  running close to empty, plus a bias. Other habits, such as always filling to full or pitting a
  lap late for wets, are ignored. Revisit if the stop model's misses show a pattern.
- **A second decision level** (strategy engine, decided 2026-12-04). The search decides only our
  move for the end of this lap; later laps follow a default policy. Revisit: test on recorded and
  synthetic races whether observation-branched MCTS with a second level changes the chosen move
  often enough to adopt it.
- **Rivals' tyre wear floor** (strategy engine, decided 2026-12-04). LMU hides rivals' tyre wear
  online, so only our car is held to a wear floor; rivals' tyres age by laps alone. Revisit if
  rivals often stop for tyres before fuel in high-wear races.

## Threads

The parent brainstorm: [Race engineer alternative designs](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/44c6d7d5-15b7-48ec-abb8-14cdbd548ae1).

- Weather model:
  [Engineer v2: weather model](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:9fbc682cac40e1d062532896f5f4202563919431b87eaaa07f170e05388b8f0f)
- Strategy engine, merged from two threads:
  - race estimators:
    [Race Estimators: Online Rival Data](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/131eb7a9-0a1d-43d3-90d3-864b1a3c2f8a)
  - strategy search:
    [Race Strategy Optimization via MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/725c1760-6e9b-43e0-b29b-17b0fbeb9582)
- Analyst and brief:
  [Engineer v2: analyst and brief](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:6c17c86607530742ccccf5c5a3654b89aa5494c8463b50632cf738e2af90ac85)
- Answer path:
  [Engineer v2: answer path](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:0e12421259d89ff5474e4a46575b0b2998ce794e8b35b3b1a7a30ab6dc144ff2)
- Proactive calls and speech scheduler:
  [Engineer v2: proactive calls and speech scheduler](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:bcf2138fb79291643f30c985fdfff800efcd9ecc5027305b205ca87930840e31)
- Evaluation:
  [Engineer v2: evaluation](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:9d4d7f952cf7d341df03a7872ea12b0c4696859943f1c1e6828263bb7216c261)
