# Engineer v2: the analyst and brief (design)

This is the design for engineer v2's **analyst and brief**: the slow, high-judgment background
strategist on Bono Cloud that sits above the unified strategy engine, keeps a living race brief for
the fast answer path, and writes proactive race calls.

Read `ENGINEER_V2.md` (on the `engineer-v2` branch), `ENGINEER_V2_STRATEGY.md` (from
[Merging Race Estimator into MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/aa06ef20-f66d-48f2-9210-e38ff9dff230)),
and `ENGINEER_V2_WEATHER.md` first for why v2 exists, the settled upstream contracts
(`strategy_now`, `weather_now`, `score_custom_plan`), and how the other systems connect. Once this
design is approved and merged onto `engineer-v2`, it settles the **Race digest and brief format**
connection in `ENGINEER_V2.md` and updates the analyst's wake-up description there. Like the other
`ENGINEER_V2*.md` pages, it is deleted when `engineer-v2` merges into `master`.

## Intent and why

Today's pre-v2 engineer runs a single reactive `Haiku 5.5` conversation (`skill/SKILL.md`). Every
time the pilot speaks, that one turn has to query SQLite, do the racing arithmetic, make the
judgment call under a dense rulebook, and phrase a short spoken reply while the pilot is waiting on
the radio. At `low` effort it replies fast but fails hard and unplanned calls; at `high` effort it
reasons well but leaves the pilot waiting. It also cannot monitor the race unasked except via
pilot-created `schedule` reminders.

Engineer v2 splits **continuous local math** (weather model + strategy engine in Rust), **slow
background judgment** (this system), and **fast live answering** (the answer path reading the brief
and live numbers at `low` effort).

Because the unified strategy engine (`ENGINEER_V2_STRATEGY.md`) now models overtaking, conditional
`box opposite`/`mirror` moves, short fills, our tyre wear floor, `tire_flat`/`wheel_detached`
forced stops, live incident-lap damage sector residuals, and rival stop projections in Rust, the
analyst does **not** need to wake every lap on quiet green-flag racing. Instead, it acts as an
**inflection-point race strategist**, waking when something happens that requires judgment outside
the simulator:

- **Judge what the simulator doesn't model:** full-course yellows / safety cars, what the pilot says
  on the radio (car feel, risk appetite, intent), damage/reliability risks beyond raw pace loss
  (overheating, crash risk, pre-sector-completion incidents), deferred v1 limits (finite weekend tyre
  sets, 2-tyre/used/mixed compounds, human rival habits, penalties and track-limit margins),
  multi-step ideas past depth-1 (scored via `score_custom_plan`), and unlisted wrenches.
- **Keep a staleness-resistant living brief:** pre-bake the strategic verdict, overrides,
  contingencies, and expiry rules ahead of time so the fast answer model can reply at `low`-effort
  speed with high-effort judgment.
- **Write proactive calls:** turn unaccounted-for race changes and stable strategy flips into terse
  spoken radio calls in the pilot's language, without repeating the spotter, handed to the speech
  scheduler.

## Goals

- **Inflection-point judgment without per-lap waste:** wake only on meaningful race events,
  strategy flips/surprises, pit milestones, brief invalidation, or strategy-relevant pilot remarks
  *(decided with the pilot, 2026-12-04)*.
- **Escape hatch for unforeseen wrenches:** supply a self-contained race digest so most wakes need
  zero extra lookups, while giving the analyst both `score_custom_plan` and read-only `sql` over
  the local derived tables when a missing fact could flip its call *(decided with the pilot,
  2026-12-04)*.
- **Staleness-resistant brief:** store standing judgment, overrides, contingencies, and expiry
  conditions rather than volatile live numbers, so a brief stays valid across quiet laps while the
  answer path reads live numbers from `strategy_now`, `weather_now`, and telemetry.
- **Provider-agnostic server boundary:** let `bono-web` choose or swap the analyst model and
  provider (OpenAI, Google, Anthropic, or future models) without shipping desktop app updates
  *(Approach 1, decided with the pilot, 2026-12-04)*.
- **Evidence-driven model and tier choice:** select the winning model, effort setting, and Bono
  Cloud subscription tier from an internal benchmark over real and synthetic LMU races (including
  real `score_custom_plan` and derived-table `sql` execution, downstream fast-model answer grading,
  and strictly held-out wrenches).
- **Zero blocking on the UI thread or answer path** (`AGENTS.md`).

## Non-goals

- **Live non-strategy telemetry and driving questions:** questions like *"which corner is Ruiz
  faster in?"* or *"how does our top speed compare to the class?"* belong in the **Answer Path**
  (compiled Rust analyses over `corner_passes`/`lap_stats`, plus its SQL fallback for unlisted
  lookups), not the analyst *(decided with the pilot, 2026-12-04)*.
- **Computing strategy figures:** the analyst never invents or calculates fuel, lap counts, stop
  counts, or expected positions; it reads `strategy_now` or calls `score_custom_plan`
  (`ENGINEER_V2.md`).
- **Practice and Qualifying:** the analyst runs during **Race sessions only** (the strategy engine
  runs race search in Race sessions only, `ENGINEER_V2_STRATEGY.md`).
- **Budget / Haiku-tier models:** models with Haiku-equivalent intelligence (Artificial Analysis
  index ~37, including `Haiku 5.5`, `GPT-6 Luna`, `DeepSeek V4.1 Flash`, `GLM-5.3-Flash`) are ruled
  out for the analyst, even if that requires placing the analyst in a higher Bono Cloud tier
  *(decided with the pilot, 2026-12-03)*.
- **Timing spoken playback or replacing the spotter:** the proactive-calls thread owns the speech
  scheduler and final call-candidate schema; the spotter keeps calling raw facts (`ENGINEER_V2.md`).
- **Other sims and non-Bono-Cloud providers in v1:** LMU and Bono Cloud only (`ENGINEER_V2.md`).
- **Raw 50 Hz telemetry inspection (`telemetry` / `schema` tool):** sample-by-sample spin/lockup
  traces belong in the Answer Path, not the strategy analyst *(my call)*.

## Anti-goals

- **Waking every lap on calm green-flag racing:** wastes model spend rubber-stamping an unchanged
  `strategy_now`.
- **Hardcoding volatile live figures in the brief:** numbers baked into a brief go stale within a
  few quiet laps and cause the answer model to contradict live telemetry.
- **Tuning prompts or special cases to held-out wrenches:** wrench scenarios remain strictly held
  out and untested during prompt iteration (`ENGINEER_V2.md`).
- **Unbounded tool loops:** a confused model must never spiral through 10+ SQL turns on one wake.
- **Blocking the UI thread or the Answer Path:** an in-flight analyst wake never delays UI frames or
  a pilot's live radio answer.

## Constraints

- **Telemetry is local (`telemetry.db`, one weekend lifetime).** Both `score_custom_plan` (in-memory
  Rust strategy engine) and read-only `sql` (local derived SQLite connection in
  `src/engineer/tool/derived.rs`) execute on the pilot's PC.
- **Settled upstream interfaces (`ENGINEER_V2.md`):**
  - `strategy_now` and `score_custom_plan` (`ENGINEER_V2_STRATEGY.md`): top 3 moves + `stay out` +
    `best box now` always; paired `pos_lead ± err` and `time_lead_s ± err`; `P(dry)`; `held_for`;
    hinges on; what typically follows; calibrated pace/wear/fuel/residual/pit costs; per-rival stop
    windows + modelled stop chance on the lap a rival pitted. `score_custom_plan` scores a lap-1
    `Move` or fixed stop schedule (`stay out until lap N, then box with S; DefaultPolicy
    thereafter`) against the current root's drawn race batch (no condition AST or fuel-saving
    targets in v1).
  - `weather_now` (`ENGINEER_V2_WEATHER.md`): live weather state, forecast, and two surprise scores
    (forecast surprise and plan surprise).
- **`bono-web` architecture (`D:\Projects\bono-web`):**
  - Runs on Cloudflare Workers (`wrangler.jsonc`) with Durable Objects (`CLOUD_WALLETS`,
    `CLOUD_ROUTING`) and routes upstream AI calls through Cloudflare AI Gateway (`cloud-api.ts`).
  - Today's Bono Cloud plan is €3/month (€30/year) for ~8 radio hours/week with a €0.20/week
    model-cost budget (`cloud-plans.ts`, `cloud-api.ts`). Server code changes to support another
    provider do **not** count against a model *(decided with the pilot, 2026-12-03)*.
  - `bono-web` owns model, effort, `max_tokens`, provider credentials, tier entitlement,
    `CloudWallet` reserve/settle billing, and PostHog `$ai_generation` capture. Desktop owns the
    prompt and tool definitions so they stay aligned with the local derived tables
    (`cloud-protocol.ts`).
- **Existing desktop building blocks:** `cmd_quick` (`src/engineer/tool.rs`) already extracts live
  car/tyre/damage/alert/pit-window state; `derived.rs` maintains the derived tables with 10 s query
  timeouts and row/byte caps; `Spotter` (`src/spotter.rs`) emits `Raised` calls with `words(lang)`;
  `bono_cloud.rs` manages account bearer auth and session `Lease`s.
- **`AGENTS.md` applies:** simplest design that works, UI thread never blocked, documented library
  behavior only.

## Approaches considered

**Dropped up front — Server-driven analyst loop:** having the desktop upload digests and letting
`bono-web` orchestrate the wake loop and call back into the pilot's PC for tools. Ruled out by
Option B (`score_custom_plan` and `sql` live on the desktop) and `bono-web`'s stateless Cloudflare
Worker design; adding a bidirectional desktop callback adds complexity and fragility for no gain.

In all three viable approaches below, the desktop runs one background analyst worker (wake gate,
digest builder, local tool loop, `brief_now` publisher) and owns the prompt/tool schemas, while
`bono-web` owns auth, tier gating, `CloudWallet` billing, PostHog telemetry, model, effort, and
Cloudflare AI Gateway routing. They differ on the wire contract between desktop and `bono-web`:

1. **Dedicated provider-neutral endpoint (`POST /api/cloud/v1/analyst`) — chosen (2026-12-04).**
   Desktop sends small non-streaming JSON turns (`system`, `digest`, `tools`, `tool_results`, plus
   an opaque `turn_state` blob echoed back across tool turns of one wake). `bono-web` translates
   that to the active provider's native API behind Cloudflare AI Gateway and returns tool calls or a
   final brief. Only the single benchmark winner's provider adapter is built first in `bono-web`.
   - *For:* Switching providers or models later (OpenAI ↔ Google ↔ Anthropic) requires zero desktop
     updates; clean non-streaming JSON (no unused SSE parsing); keeps reasoning/thought signatures
     intact across providers via opaque `turn_state`; cleanly isolated from `/v1/messages`'s Jev
     routing and synthetic acknowledgements.
   - *Against:* Adds one small JSON endpoint and thin provider adapter in `bono-web` plus a small
     client module in `bono`.
2. **Reuse `/api/cloud/v1/messages` (Anthropic wire format) with server-side translation.**
   Desktop reuses `bono_cloud.rs` and `claude.rs` with an analyst flag; `bono-web` skips Jev/acks
   and translates Anthropic Messages ↔ OpenAI or Gemini inside the Worker.
   - *For:* Minimal new HTTP client code on the desktop.
   - *Against:* All three shortlisted finalists (`GPT-6.2 Sol`, `GPT-6.2 Astra`, `Gemini 4 Neon`)
     are non-Claude, forcing `bono-web` to maintain a lossy Anthropic-to-X translator including fake
     SSE framing and awkward mapping of reasoning items / thought signatures into Anthropic's
     `thinking.signature` schema.
3. **Single-provider native proxy.**
   Pick the winning provider in the benchmark first, then have desktop speak that provider's native
   JSON API to `/api/cloud/v1/analyst` while `bono-web` strips model/effort and forwards straight to
   Cloudflare AI Gateway (mirroring how `/v1/messages` proxies Anthropic today).
   - *For:* Zero translation layer in `bono-web`; full native fidelity for one provider.
   - *Against:* Locks the desktop binary to one provider; switching providers later forces a desktop
     release and legacy endpoint maintenance.

---

## The design

### System overview

```
derived tables + strategy_now + weather_now + Spotter + Answer Path (pilot radio flag)
                                    │
                                    ▼
              ┌───────────────────────────────────────────┐
              │    Desktop Analyst Worker (bg thread)     │
              │  1. Wake Gate (Race only; inflection pts) │
              │  2. Wait for strategy_now settled batch   │
              │  3. Digest Builder (stateless + prev brf) │
              │  4. Tool Loop (max 4 calls/wake)          │
              │     ├─ POST /api/cloud/v1/analyst ────────┼──▶ bono-web Worker
              │     ├─ score_custom_plan (Strategy Eng)   │    • auth + tier gate
              │     └─ read-only sql (derived tables)     │    • CloudWallet lease
              │  5. Validate & publish brief_now          │    • provider adapter
              └──────────┬─────────────────────┬──────────┘    • Cloudflare AI Gateway
                         │ brief_now           │ call          • PostHog $ai_generation
                         │ (lock + table)      │ candidate
                         ▼                     ▼
                    Answer Path       Proactive Calls &
                 (fast low model)     Speech Scheduler
```

The analyst worker runs on a dedicated background task/thread off the UI thread (`AGENTS.md`). It
copies snapshots under short locks and never blocks the UI, the Strategy Engine, or the Answer Path.

---

### 1. Wake Gate & Session Lifecycle

Active during **Race sessions only** *(my call, matching `ENGINEER_V2_STRATEGY.md`)*; idle in
Practice and Qualifying.

#### Activation & lease ownership *(decided with the pilot, 2026-12-04)*
- **Automatic from Lap 1 for entitled accounts, with a settings toggle (default on):** on joining
  an LMU Race, desktop checks the settings toggle and `/v1/entitlement`'s analyst capability flag
  **before** starting the analyst worker or opening a Bono Cloud `Lease`.
- Non-entitled accounts, disabled-toggle sessions, and accounts where trial analyst access is off
  never wake the analyst, never create empty `session_lease` rows, and never start a 14-day free
  trial clock passively during spotter-only races.
- When active, the shared session `Lease` lifecycle is decoupled from first push-to-talk
  (`src/engineer.rs:2411-2462`) so the analyst can run from Lap 1 and hand the same `Lease` to the
  Answer Path when the pilot later speaks.
- *As built:* the Engineer owns one Bono Cloud `Lease` per signed-in account, shared by the
  conversation and the analyst. It ends the lease when the game is over (the analyst is stopped
  first), the account changes, the app quits, or Bono Cloud isn't the Q&A model and the analyst
  no longer draws on it (not running, or halted by a `403`/`429`). The analyst's turns use the
  lease's background token, so they don't count as the pilot's requests for keeping the website
  warm.

The Strategy Engine continues re-rooting on every lap and event locally in Rust. The desktop's
**Wake Gate** is a separate, deterministic filter deciding when to spend a Cloud analyst call:

#### Trigger tiers
- **Urgent triggers** *(bypass cooldown; cancel or supersede any in-flight wake)*:
  1. `full_course_yellow` or session `phase` changes (start or end);
  2. new bodywork/mechanical damage above threshold, `parts_detached`, `tire_flat`,
     `wheel_detached`, or `engine_overheating` turns on;
  3. new penalty received, or `track_limit_points_left` drops to `1`;
  4. pilot radio remark flagged as strategy-relevant by the Answer Path (see below).
- **Standard triggers** *(subject to a short cooldown, e.g. 90–120 s, so clustered events batch into
  one wake)*:
  1. **Initial baseline:** once per race after the first strategy snapshot settles (after Lap 1, or
     on the grid if `strategy_now` is already populated);
  2. **Strategy flip that holds:** Strategy Engine's #1 move changes, stays ahead for `held_for >=
     N` consecutive re-roots, and differs from the current brief's call;
  3. **Weather surprise:** `weather_now` surprise trips on **both** the forecast score and the plan
     score (`ENGINEER_V2.md`);
  4. **Unexpected rival stop:** a class rival pits when the Strategy Engine's modelled stop
     probability for that rival on that lap was below threshold (`ENGINEER_V2.md`);
  5. **Pit-cycle milestones:** entering the mandatory pit window, approaching the projected stop
     (~2–3 laps out, once per stint), or completing our own pit stop;
  6. **Brief invalidation:** a machine-checkable `INVALIDATE_WHEN` tag on the current brief trips.

*(Builder-check call: live "tyre allocation squeeze" triggering is dropped in v1 because
`lmu/src/event.rs:176-179` only exposes the static weekend total rule `tires_in_garage` and
`LmuPit::read()` lists mountable/used options without a live remaining-sets counter, matching
`ENGINEER_V2_STRATEGY.md`'s deferral of finite tyre-allocation limits.)*

#### Pilot radio hook (cross-system input from Answer Path)
Instead of waking the analyst on every routine question (*"Gap behind?"*), the Answer Path emits a
lightweight `wake_analyst` flag plus a 1-line summary of the pilot's remark only when the pilot
reports new car feel, grip/visibility feedback, risk preference, traffic trouble, or strategic
intent (e.g. *"front left feels dead"*, *"can't pass him"*, *"play it safe for P3"*). Routine
telemetry/driving questions are answered by the Answer Path without waking the analyst.

*Not yet wired:* pilot remarks aren't forwarded until the Answer Path exists (the worker takes
them, but nothing sends them yet), and proactive calls are logged until the speech scheduler
exists. Spotter calls are forwarded to the analyst when they start playing.

#### Timing, concurrency & graceful degradation
- **Wait for Strategy Engine settle first:** when a trigger fires (except a pure pilot-radio remark
  where telemetry hasn't changed), wait until the Strategy Engine publishes its first settled batch
  for the post-event root so the analyst never reads stale pre-event plans. Bound this wait (e.g. a
  few seconds) so a slow re-root cannot stall urgent FCY calls indefinitely *(my call)*. *As built:*
  the wait ends on the engine's next plans re-rooted on a race state after the event (their
  snapshot's `at_s`), and at the latest after 3 s. The engine publishes a root's first snapshot
  after 64 races (`PUBLISH_RACES` in `src/engineer/strategy/worker.rs`; search sizes in
  `ENGINEER_V2_STRATEGY.md`, "Implementation notes"). Known window: "after the event" means after
  the last progress snapshot before the wake (about a second earlier), so an unrelated re-root on
  a state read in that second, before the event, also ends the wait; the digest then shows plans
  from just before the event until the next re-root.
- **Single-flight & coalescing:** at most one analyst wake runs at a time.
  - Non-urgent triggers arriving mid-wake set a pending flag and coalesce into one follow-up wake
    when the current wake finishes (after cooldown).
  - Urgent triggers cancel the in-flight HTTP request (aborting the wake) and immediately start a
    fresh wake with the newer state. Any brief committed from an aborted/superseded wake is
    discarded.
- **Non-blocking Answer Path reads:** the Answer Path **never** waits on an in-flight analyst wake.
  It reads the latest committed brief immediately; if any machine-checkable `INVALIDATE_WHEN` tag
  on that brief has already tripped (e.g. FCY ended 3 seconds ago while the new wake is still
  running), the brief's override is marked stale and ignored in favour of live `strategy_now`.
- **Budget & tier degradation:** if `bono-web` returns `403 analyst_not_entitled` or `429`
  allowance exhaustion, the analyst stops waking for the remainder of the session (or until reset)
  and publishes no stale brief. The Answer Path continues answering normally from live `strategy_now`
  and `weather_now` with zero radio interruption.

---

### 2. The Race Digest (connection owned here)

Every wake is **stateless across wakes** *(my call)* — no ever-growing race-long chat history — so
input token count stays bounded over multi-hour races and old snapshots cannot mislead the model.
Each wake receives one compact, deterministic plain-text **Race Digest** wrapped in untrusted
telemetry markers (`[BEGIN UNTRUSTED RACE DIGEST]` / `[END UNTRUSTED RACE DIGEST]`, carrying over
`skill/SKILL.md`'s prompt-injection boundary for simulator strings):

1. **Header & wake trigger:**
   - `track`, `session_type` (`race`), current `lap` & `sector`, `time_left` / `laps_left`,
     pilot's spoken language code (`Engineer::language`, e.g. `en`, `es`, `it`), wake trigger
     name(s) (all coalesced triggers since last wake), and a short **since-last-wake diff** (laps
     elapsed, flag/phase changes, weather step changes, rivals who pitted, our pit stops).
2. **Strategy Engine snapshot (`strategy_now`, from `ENGINEER_V2_STRATEGY.md`):**
   - Header: timestamp, wake-up event, races simulated.
   - Top 3 moves + `stay out` + **best `box now` service** (always present), each with move
     description (`box opposite` / `mirror`, compound, tyres kept/changed, fuel/short-fill, repair),
     expected class position & laps/time (p10–p90), `P(dry)`, paired `pos_lead ± err` and
     `time_lead_s ± err`, `held_for`, what it hinges on, and what typically follows.
   - Our calibrated pace by compound at current wetness (with spread, effective own-lap count, data
     source), fuel/energy per lap, our tyre life (laps to wear floor), recent pace residual
     (including live in-lap sector delta when damaged), and pit costs.
   - Nearby / relevant class rivals: position, gap to us, compound, estimated next stop lap
     (median, p10–p90), likely compound, and modelled stop chance on the lap if they just pitted.
3. **Weather snapshot (`weather_now`, from `ENGINEER_V2_WEATHER.md`):**
   - Live rain level, wetness step & trend, track/air temperature, forecast windows, and both
     surprise scores (forecast surprise + plan surprise) with label and timestamp.
4. **Live car & rules state (reusing `cmd_quick` in `src/engineer/tool.rs`):**
   - Flags, `full_course_yellow`, `phase`, fuel/VE, tyre surface/core temperatures, wear %, flats
     or detached wheels, bodywork/mechanical damage & engine overheating, penalties &
     `track_limit_points_left`, pit window status, current pit-menu selection, mountable new
     compounds and used tyre slots from `LmuPit::read()`, and the static weekend allocation rule
     (`event_rule.tires_in_garage`) *(Builder-check call)*.
5. **Continuity & radio context:**
   - **Previous brief** verbatim (or `none` on the first wake of the race), tagged with its age in
     laps and whether any `INVALIDATE_WHEN` condition tripped.
   - **Recent pilot radio remarks** (the last few flagged or recent spoken pilot inputs with lap &
     timestamp, so the analyst remembers what the pilot reported).
   - **Recent spotter calls** (recent `Spotter` `Raised` events since the last wake / last ~60 s,
     so proactive calls never repeat what the spotter already announced).
   - **Last proactive call emitted** (text, lap/time, and status: `played` / `pending` / `dropped`,
     so the analyst never repeats a call).

---

### 3. Tools (Option B — decided with the pilot, 2026-12-04)

The analyst has exactly **two** local tools, executed on the desktop off the UI thread:

1. **`score_custom_plan`** (direct wrapper over `ENGINEER_V2_STRATEGY.md`'s on-demand query):
   - Evaluates either a **lap-1 `Move`** (stay out, or box now with compound / tyres kept-vs-changed
     / fuel / repair / `box opposite <car>` / `mirror <car>`) **or** a **fixed stop schedule**
     (`stay out until lap N, then box with service S; DefaultPolicy thereafter`) against the current
     root's drawn race batch `#1..#M`.
   - Returns the same metrics as `strategy_now` (expected class pos & time p10–p90, `P(dry)`, paired
     `pos_lead ± err` and `time_lead_s ± err` vs the current #1 move, what typically follows).
   - No condition AST or fuel-saving targets in v1 (`ENGINEER_V2_STRATEGY.md`).
   - *As built:* the input is one flat JSON object (`analyst_tool_schemas` in
     `src/engineer/analyst/prompt.rs`): `plan` (`stay_out`, `box_now`, `box_opposite`, `mirror` or
     `stop_on_lap`), `target_car_number` for `box_opposite`/`mirror` (the worker maps it to a
     vehicle id), `lap` for `stop_on_lap`, and `service` for every plan but `stay_out`
     (`compound`, `change_tyres`, `fuel`: `to_flag` | `full` | `short_fill`, `short_fill_laps`,
     `repair_bodywork`).
2. **`sql` (read-only over derived tables only):**
   - Executes one read-only SQLite query against the derived tables (`lap_stats`, `lap_wheel_stats`,
     `lap_sector_stats`, `corner_passes`, `corner_pass_wheels`, `race_state`, `cars_now`,
     `wheels_now`, `sectors_now`, `drivers_now`, `stints`, `forecast_now`, `sessions_now`,
     `rules_now`, `earlier_laps`, `setup_now`, `setup_changes`, `weather_now`, `strategy_now`),
     reusing `derived.rs`'s existing 10 s timeout, row limit, and byte caps.
   - Raw 50 Hz recording tables (`telemetry`, `telemetry_wheel`, `car_state`, `scoring`) and the
     `schema` tool are **not** exposed to the analyst *(my call)*. *As built:* the query runs with
     the recording detached from the derived connection, so it can't reach the recording's tables.
   - **Tool-use rules in the analyst prompt:**
     - Call `sql` **only** when the digest lacks a specific fact that could flip strategic judgment
       (e.g. a rival's lap-by-lap pace drop after contact, tyre temperature trend over recent laps,
       or which corners lost time since damage). Never run `sql` to verify numbers already in the
       digest.
     - Never compute strategy figures by hand; use `score_custom_plan` for any unlisted option.
     - **Hard cap: 4 tool calls per wake** *(my call)* — enforced by the desktop loop (if the cap is
       reached, the final turn strips tools and requests the brief with what has been gathered).

---

### 4. The Living Brief & Proactive Call Output (connection owned here)

The analyst produces one structured payload containing **the living brief** (always) and an
**optional proactive call candidate** (`null` / `none` when nothing earns a call under
`ENGINEER_V2.md`'s proactive-call rules).

#### Logical schema (rendered as compact text for the Answer Path, stored structurally in Rust)

```text
BRIEF as_of=L23 trigger=fcy_change
POSTURE: override_engine   # trust_engine | override_engine | wait_and_see
CALL: Box now under FCY for Mediums + fuel to flag (skip bodywork repair).
WHY: Engine ranks stay out #1 under green assumptions, but FCY cuts effective pit loss and bunches the field; best box-now service in strategy_now reaches the flag on one stop. Minor front damage isn't slowing us enough to justify repair time.
PILOT_CONTEXT: Pilot reported front left feeling vague on L20; fresh Mediums also address that (clears on tyre change).
CONTINGENCIES:
- If FCY ends before pit entry: revert to engine #1 (stay out until fuel window).
- If rain rises to level 2+ before pit entry: fit Wets instead of Mediums.
- Track limits: one warning from penalty; advise margin if pilot asks about pushing.
INVALIDATE_WHEN: fcy_ends, our_pit_stop, wetness_step_change | note: if rain reaches level 2 before pit entry

PROACTIVE_CALL:            # or "none"
- text: "Full course yellow, cheap stop window is open. Box this lap for mediums and fuel to the flag."
- lang: en
- priority: urgent         # urgent | normal (settled in ENGINEER_V2_PROACTIVE.md)
- deadline: pit_entry_this_lap
- invalidate_when: fcy_ends, our_pit_stop
```

#### Rules on brief fields & publication
- **No volatile live figures in `BRIEF`:** `CALL`, `WHY`, and `CONTINGENCIES` express standing
  decisions, overrides, thresholds, and triggers — never hardcoded current fuel litres, live gaps,
  or laps remaining that go stale 5 laps later. The Answer Path reads live figures from
  `strategy_now`, `weather_now`, and telemetry alongside the brief.
- **Exact figures allowed in `PROACTIVE_CALL`:** because a proactive call is spoken immediately (or
  dropped on expiry), it may quote exact numbers directly from `strategy_now`, `score_custom_plan`,
  or `sql` results — never invented numbers.
- **Spoken radio rules for `PROACTIVE_CALL`:** written in the pilot's language from the digest's
  header, plain spoken TTS text (no markdown, symbols, or abbreviations, matching `skill/SKILL.md`'s
  speech rules), terse, stating *what the change means for us* without repeating recent spotter
  calls.
- **Machine-checkable `INVALIDATE_WHEN` tags *(my call)*:** a small fixed enum checked by the
  desktop wake gate and Answer Path: `fcy_ends`, `fcy_starts`, `our_pit_stop`,
  `wetness_step_change`, `rain_level_change`, `after_laps:<N>` — plus optional short free-text
  notes for the Answer Path model. The gate already wakes on race events, so `after_laps:<N>` is
  not a polling timer: the prompt asks for it only on `wait_and_see` or `override_engine` calls that
  wait on something the other tags can't see, and the desktop enforces this when it publishes a
  brief (`BriefStore::publish`): it drops `after_laps` from a `trust_engine` brief and raises a
  shorter one to 5 laps otherwise (`MIN_BRIEF_AFTER_LAPS`). Parsing still accepts any `N >= 1`, so
  a short timer never fails the wake's output. Proactive calls' own tags are checked as written.
- **Brief size budget *(my call)*:** keep the rendered brief compact (~150–250 words max) so the
  Answer Path's `low`-effort prompt stays fast and cheap.
- **Publication:** stored behind one short `Mutex` in the desktop app **and** mirrored into a
  single-row derived table **`brief_now`** (`as_of_lap`, `as_of_session_time_s`, `wake_trigger`,
  `posture`, `stale`, `brief_text`), so both compiled analyses and the Answer Path fallback can read
  it directly. `wake_trigger` (and the rendered brief's `trigger=`) is the wake's reasons by their
  gate names (`WakeReason::as_str`, e.g. `fcy_change`), joined by commas. Once a read finds the
  brief stale, it stays stale until the next brief is published, even if the change reverts (FCY
  ends, then a new one starts).
- **Proactive call handoff:** emitted over a channel to Proactive Calls & Speech Scheduler
  (`ENGINEER_V2_PROACTIVE.md`) using `ProactiveCallCandidate` (`text`, `lang`, `priority`,
  `deadline`, `invalidate_when`), wrapped in `QueuedCall` with the wake's `baseline`, `epoch`, and
  optional `strategy_move_id`. The scheduler reports `CallOutcome` (`pending` | `played` |
  `dropped`) back to update `LAST_PROACTIVE_CALL` and pushes played calls to `SpokenTranscript`.

---

### 5. Desktop ↔ `bono-web` Wire Contract (`POST /api/cloud/v1/analyst`)

Non-streaming JSON endpoint under `bono-web`'s existing `authenticated(...)` wrapper
(`D:\Projects\bono-web\src\lib\cloud-api.ts`), reusing desktop bearer tokens and session `Lease`s
(`src/provider/bono_cloud.rs`).

#### Request (Desktop → `bono-web`)
```json
{
  "request_id": "wake-uuid-turn-1",
  "session_id": "lease-id-optional",
  "wake_id": "wake-uuid",
  "system": "...analyst prompt + derived-table schema catalog...",
  "tools": [
    { "name": "score_custom_plan", "description": "...", "input_schema": { ... } },
    { "name": "sql", "description": "...", "input_schema": { ... } }
  ],
  "input": "[BEGIN UNTRUSTED RACE DIGEST]\n...\n[END UNTRUSTED RACE DIGEST]",
  "tool_results": [
    { "tool_call_id": "call_1", "name": "score_custom_plan", "content": "...", "is_error": false }
  ],
  "turn_state": null
}
```
- On turn 1 of a wake, `input` carries the Race Digest, `tool_results` is omitted/empty, and
  `turn_state` is `null`.
- On tool follow-up turns (turns 2..5 within the same wake), desktop echoes back the `turn_state`
  returned by `bono-web` on the prior turn alongside `tool_results`.
- On the final turn when the tool cap (4 calls) is hit, desktop sends `tools: []` so the model must
  emit its final brief.

#### Response (`bono-web` → Desktop)
- **Tool turn:**
```json
{
  "status": "tool_calls",
  "tool_calls": [
    { "id": "call_1", "name": "score_custom_plan", "input": { ... } }
  ],
  "turn_state": "<server-signed opaque blob>",
  "usage": { "input_tokens": 3800, "cached_input_tokens": 2400, "output_tokens": 620 }
}
```
- **Final turn:**
```json
{
  "status": "final",
  "brief": {
    "posture": "override_engine",
    "call": "...",
    "why": "...",
    "pilot_context": "...",
    "contingencies": ["..."],
    "invalidate_when": ["fcy_ends", "our_pit_stop"],
    "invalidate_note": "if rain reaches level 2 before pit entry"
  },
  "proactive_call": {
    "text": "...",
    "lang": "en",
    "priority": "urgent",
    "deadline": "pit_entry_this_lap",
    "invalidate_when": ["fcy_ends", "our_pit_stop"]
  },
  "usage": { "input_tokens": 4100, "cached_input_tokens": 3600, "output_tokens": 950 }
}
```
*(When staying quiet, `"proactive_call": null`. `bono-web` enforces structured output / JSON schema
on final turns using the active provider's documented structured-output API, so desktop validation
rarely fails; if validation still fails, desktop logs it and keeps the previous brief unchanged.)*

#### `bono-web` responsibilities
- **Provider isolation:** `bono-web` owns the winning model, reasoning effort, `max_tokens`,
  provider credentials, and Cloudflare AI Gateway URL (`wrangler.jsonc` vars, e.g.
  `CLOUD_ANALYST_PROVIDER`, `CLOUD_ANALYST_MODEL`, `CLOUD_ANALYST_EFFORT`). **Only the single
  winning provider's adapter is implemented in `bono-web` first** after the benchmark decides.
- **Opaque `turn_state` integrity *(my call)*:** `turn_state` carries provider-specific multi-turn
  history and reasoning state (OpenAI Responses items / previous response id, Gemini thought
  signatures, or Anthropic signed thinking blocks) across tool turns of one wake. `bono-web`
  HMAC-signs (or encrypts) `turn_state` with a server secret so clients cannot tamper with upstream
  provider payloads, and expires it after a few minutes.
- **Prompt caching:** the active provider adapter applies that provider's documented caching
  mechanism to the static `system` + `tools` prefix.
- **Wallet isolation & Q&A protection *(decided with the pilot, 2026-12-04)*:** extend
  `CloudWallet` (Durable Object, Postgres mirror, and `/v1/entitlement`) with a **separate analyst
  weekly cap / protected Q&A reserve floor** so exhausting analyst allowance (`429`) stops
  background wakes cleanly without ever starving or cutting off live push-to-talk radio Q&A.
- **Deferred multi-tier Stripe billing & TBD free trials *(decided with the pilot, 2026-12-04)*:**
  defer building the second Stripe plan and checkout/upgrade flows until the benchmark picks the
  winning model and tier price. Gate `/api/cloud/v1/analyst` behind a server-side entitlement flag
  / allowlist surfaced in `/v1/entitlement` (returning `403 analyst_not_entitled` for non-entitled
  accounts, without affecting Q&A). Leave free-trial analyst eligibility **TBD** behind a server
  config flag (e.g. `CLOUD_ANALYST_TRIALS_ENABLED`, defaulting to `false` until decided
  post-benchmark).
- **Analyst reservation hold sizing *(Builder-check call)*:** do not apply raw-byte
  `reservationCost` (`1 byte = 1 token`) against multi-turn JSON bodies plus large reasoning
  `max_tokens`, which would falsely fail with `413 request_too_large`. Size analyst holds against
  the analyst budget using a realistic token estimate (e.g. `ceil(inputBytes / 3)` or provider
  token count plus a bounded per-turn analyst output/thinking cap).
- **Cancelled-wake settlement *(Builder-check call)*:** when an urgent desktop trigger aborts an
  in-flight non-streaming analyst request, `bono-web` must **not** settle with
  `conservative = true` (which would charge the full worst-case hold on every superseded wake).
  Aborts before upstream dispatch settle at zero; once dispatched, either let the upstream fetch
  finish in `runInBackground` / `waitUntil` (discarding the response and settling reported usage)
  or stream upstream internally inside the Worker so `CloudWallet` settles exact tokens.
- **Telemetry:** log every turn to PostHog (`captureAiGeneration`, `$ai_span_name:
  'bono_cloud_analyst'`, grouped by `wake_id` / `session_id`).

---

### 6. Model Selection & Benchmarking Process (pre-deployment gate)

Before locking `CLOUD_ANALYST_MODEL`, `CLOUD_ANALYST_EFFORT`, and Bono Cloud tier pricing, we
benchmark the shortlisted models against this exact contract.

#### Shortlist (settled 2026-12-03 from official pricing & Artificial Analysis linear cost curves)
- **Ceiling (run once to calibrate the contract and set the quality reference):** `Claude Fable 5.2`.
- **Candidates (7 model × effort points, all sitting before the diminishing-returns bend):**
  - `GPT-6.2 Sol`: `medium`, `high` ($2 / $10 per 1M tokens);
  - `GPT-6.2 Astra`: `medium`, `high` ($8 / $40 per 1M tokens);
  - `Gemini 4 Neon`: `low`, `medium`, `high` ($3 / $15 per 1M tokens).
- **Ruled out:** Haiku-tier models (`Haiku 5.5`, `GPT-6 Luna`, `DeepSeek V4.1 Flash`,
  `GLM-5.3-Flash`); `Claude Opus 5.5`, `Claude Sonnet 5.5`, `GPT-6.1 Terra`, and `Gemini 4 Hydrogen`
  (dominated on cost/quality frontier on the Artificial Analysis Intelligence Index and
  AA-Omniscience charts).

#### Five-step benchmark workflow
1. **Measure baseline Q&A spend:** query PostHog `$ai_generation` events to measure today's Q&A cost
   per race hour, so we know how much of the existing €0.20/week budget is already used.
2. **Build three separated scenario sets (Option B — real SQLite + real Strategy Engine roots):**
   Pair cut/synthetic SQLite databases (`scripts/cut_recording.py` on recordings in `D:\LMUData\`
   and `scripts/generate_mock_telemetry.py` `dry`/`rain`/`drying`) with frozen Strategy Engine roots
   (fixed RNG seed) so every model can execute **real** `score_custom_plan` and derived-table `sql`
   calls and get deterministic, physically consistent numbers. Layer unmodeled cues (FCY, pilot
   radio, spotter log, static tyre-allocation rules / used-tyre menu options, penalties) on top. *(Optional: calibrate the digest
   and prompt early on a small mocked set with Fable 5.2 if the Strategy Engine hasn't merged yet,
   then run the full 7-point shortlist once the real engine lands.)*
   - **Dev / calibration set (~8–10 cases):** routine "trust engine, stay quiet" wakes, FCY pit
     calls, pilot feel contradicting telemetry, damage/overheating, `score_custom_plan` fixed stop
     schedules, SQL-needed rival/tyre checks, and non-English proactive calls. Used to iterate on
     the digest and prompt.
   - **Model-comparison set (~15–20 cases, untouched during prompt tuning):** same mix focused on
     the Strategy Engine's actual blind spots (`ENGINEER_V2_STRATEGY.md`), plus **3–4 multi-wake
     arcs** (2–4 wakes separated by quiet laps, testing brief persistence without stale numbers,
     avoiding flip-flops on noisy leads, and not repeating proactive calls).
   - **Held-out wrench set (~6–10 unforeseen cases):** stored outside the git repo (so builders and
     prompts never see or tune on them, per `ENGINEER_V2.md`) and run **once** on the finalists.
3. **Calibrate on `Claude Fable 5.2` first:** run Fable on the dev set. Any failure means the
   digest, tool contract, or prompt is lacking — fix the contract until Fable passes cleanly, then
   freeze the prompt and schemas.
4. **Run the 7-point shortlist side by side with repeats:** **3 repeats per case** (1 repeat for
   Fable ceiling) over identical frozen inputs, SQLite DBs, and seeded Strategy Engine roots. Record
   uncached input tokens, cached input tokens, output tokens, thinking tokens, tool-call counts,
   wall latency, and exact USD/wake from provider usage fields.
5. **Grade on three layers, then verify finalists on held-out wrenches:**
   - **Layer A (automated hard checks):** valid schema & brief word budget; **zero invented
     numbers** (every number in brief and call traces to digest, `sql` output, or
     `score_custom_plan` output); `score_custom_plan` used for unlisted options; **SQL restraint**
     (0 unnecessary SQL calls on routine wakes) and SQL validity; proactive call precision/recall,
     pilot language match, and zero spotter repetition.
   - **Layer B (blind judgment rubric):** anonymised outputs scored against per-case domain
     checklists (caught unmodeled factor, trusted engine when appropriate, useful contingencies and
     `INVALIDATE_WHEN` tags). Use blind human grading on finalists; calibrate an LLM judge against a
     human-graded sample to score all 7 × 3 repeats.
   - **Layer C (downstream Answer Path check):** attach 1–2 realistic pilot questions per case
     (including questions asked several quiet laps after a wake), feed each candidate's brief plus
     live `strategy_now` to `Haiku 5.5` at `low`, and grade the spoken reply.
   - Take the top 2–3 Pareto points (quality vs. USD/wake) once onto the **held-out wrench set**.
     Multiply measured USD/wake by realistic inflection-point wake counts per race hour (calm dry vs
     chaotic wet), add baseline Q&A spend, and pick the production model, effort, and Bono Cloud
     tier.

#### Benchmark outcome (settled 2026-12-05)
- **Production pick:** **`gpt-6.2-sol` at `medium` effort** through OpenAI's Responses API
  (`CLOUD_ANALYST_PROVIDER=openai`, `CLOUD_ANALYST_MODEL=gpt-6.2-sol`,
  `CLOUD_ANALYST_EFFORT=medium`). Upgrading to `high` later is a single server config change.
- **What was run:** 285 comparison wakes across 15 cases (19 wakes, including 3 multi-wake arcs,
  backed by 6 cuts of a real Imola LMP2 wet race and the real deterministic Strategy Engine at
  256 races): `gpt-6.2-sol` (`medium`, `high`, 3 repeats each), `gemini-4-neon` (`low` 3 repeats,
  `medium` 1 repeat, `high` 2 repeats), and `claude-sonnet-5-5` (`low`, `medium`, `high`, 1 repeat
  each). `dev/` calibration (7 wakes on `gemini-4-neon:high`) passed without prompt or schema
  changes. `Fable 5.2` and `GPT-6.2 Astra` were skipped to stay under budget.
- **Results summary:**
  - `gpt-6.2-sol:medium` (57 wakes): 57/57 valid, 24/24 expected calls, 0 invented digits, 2 SQL /
    14 `score_custom_plan` calls, p50 6.5 s / p90 9.6 s, **$0.0127/wake**, **#1 in blind Opus 5.5
    high Layer B grading (95.2% overall / 96.9% core-4)**.
  - `gpt-6.2-sol:high` (57 wakes): 57/57 valid, 24/24 expected calls, 0 invented digits, 4 SQL /
    11 `score_custom_plan` calls, p50 10.0 s / p90 17.8 s, **$0.0168/wake**, #2 in blind Layer B
    (94.3% / 95.8% core-4).
  - `gemini-4-neon:low` (57 wakes): 57/57 valid, 24/24 expected calls, 0 tool calls, p50 13.8 s /
    p90 18.9 s, **$0.0293/wake**, 91.1% overall in blind Layer B (strong on FCY box call, thinner
    briefs/contingencies). `neon:medium` ($0.0485/wake) scored 91.2%; `neon:high` ($0.0990/wake)
    hit 2 HTTP timeouts past production's 120 s turn limit (36/38 valid, p90 107.6 s, 90.0%).
  - `claude-sonnet-5-5` (`low`/`medium`/`high`, 19 wakes each): missed the FCY call at every
    effort, had invented digits (`low`, `high`) and 2 word-limit failures (`high`), leaked internal
    terms 15 times, and ranked last in blind Layer B (77.4% / 78.9% / 69.7%) at ~$0.024–$0.031/wake
    race-like cost.
- **Baseline Q&A spend (PostHog, 30 days):** `bono_cloud_message` + router totaled $0.75 across
  34 users (~$0.019 per active hour; per user-week p50 $0.0085, p90 $0.027, max $0.19 against
  €0.20/week). At an assumed 8–15 wakes/hr, `gpt-6.2-sol:medium` is ~$0.10–$0.19 per race hour —
  well above Q&A spend — confirming the need for the separate analyst budget/tier on
  `racebono/bono-web#172`.
- **Held-out wrenches:** `BONO_WRENCH_DIR` final check run separately on `gpt-6.2-sol:medium`.

---

### Module layout & threading *(my call)*

- **In `bono` (`src/engineer/analyst/`):**
  - `gate.rs` — deterministic Race-only wake gate, trigger tiers, cooldown/coalescing,
    `INVALIDATE_WHEN` evaluation.
  - `digest.rs` — pure formatter assembling the Race Digest from `strategy_now`, `weather_now`,
    `cmd_quick`/derived reads, previous brief, radio remarks, and recent spotter calls.
  - `brief.rs` — brief types, validation, and `brief_now` table mirroring (proactive call candidate
    types live in `src/engineer/proactive.rs`; see `ENGINEER_V2_PROACTIVE.md`).
  - `client.rs` — non-streaming HTTP client for `POST /api/cloud/v1/analyst` reusing
    `bono_cloud.rs` bearer auth, `/v1/entitlement` analyst check, and shared session `Lease`.
  - `worker.rs` — single background async task gated on the desktop settings toggle + entitlement,
    running the settle wait, single-flight tool loop (`score_custom_plan` + read-only derived-table
    `sql`, max 4 calls), cancellation on urgent triggers, and publication behind a short `Mutex`.
- **In `bono-web`** *(tracked in [racebono/bono-web#172](https://github.com/racebono/bono-web/issues/172))*:
  - `src/pages/api/cloud/v1/analyst.ts` + `src/lib/cloud-analyst.ts` — endpoint wiring into
    `authenticated`, entitlement flag/allowlist + `CLOUD_ANALYST_TRIALS_ENABLED` gate, analyst
    `CloudWallet` cap / Q&A reserve floor, token-estimated reservation holds, exact-usage
    settlement on client aborts, signed `turn_state`, and PostHog `$ai_generation` capture.
  - `src/lib/cloud-analyst-<provider>.ts` — single adapter for the benchmark-winning provider
    through Cloudflare AI Gateway.
  - `CloudWallet` Durable Object, Postgres mirror, and `/v1/entitlement` updates for the isolated
    analyst budget and capability flag (multi-tier Stripe plans/checkout deferred until after the
    benchmark).
- **Local benchmark runner** (lives under `benchmarks/`, already gitignored, or an ignored test/bin):
  reuses `digest.rs`, `brief.rs`, `derived.rs`, and the Strategy Engine's `score_custom_plan`
  directly, calling OpenAI, Google, and Anthropic APIs side by side for model selection.

---

### Changes needed in `ENGINEER_V2.md` once approved

- **System #3 (Analyst and brief):** update from "woken by laps and events" to inflection-point
  waking (Race only), note Option B tools (`score_custom_plan` + read-only derived-table `sql`),
  and state explicitly that live non-strategy comparisons (corners, top speed) stay in the Answer
  Path.
- **Connections table:**
  - Mark **The race digest sent to the server, and the brief's format** as **Settled**, pointing to
    `ENGINEER_V2_ANALYST.md` (digest sections, `brief_now` derived table + lock, `POSTURE` enum,
    machine-checkable `INVALIDATE_WHEN` tags, and no volatile live figures in the brief).
  - Split the Strategy Engine's wake-event row note to distinguish every-lap Strategy Engine
    re-rooting from the Analyst's inflection-point wake gate.
  - Add a note under Answer Path's outgoing signals: lightweight `wake_analyst` flag + 1-line pilot
    remark summary when the pilot shares new car feel, intent, or constraints.

---

## Left to the builder

- **Exact gate constants & thresholds:** standard cooldown duration (default 90–120 s), `held_for`
  flip threshold and rival-surprise threshold (aligned with Proactive Calls once settled), damage
  delta threshold, Strategy Engine settle wait cap, and digest truncation bounds for long rival
  grids.
- **Exact `turn_state` signing & TTL** in `bono-web` (HMAC key binding, max payload size, expiry
  window) and pricing-table refresh for the winning provider.
- **Exact JSON schema details** for `POST /api/cloud/v1/analyst`, structured output decoding, and
  `brief_now` columns.
- **Prompt wording & derived-table catalog condensation** (starting from `skill/SKILL.md`'s derived
  table catalog, minus raw tables, tuned only on the dev set with Fable 5.2).
- **Benchmark runner CLI, result JSONL format, and automated Layer A / Layer C grading scripts.**
- **Tests:**
  - unit tests for `gate.rs` (urgent supersede, standard cooldown coalescing, `INVALIDATE_WHEN`
    tripping, Practice/Quali silence, graceful `403`/`429` stop);
  - unit tests for `digest.rs` & `brief.rs` (untrusted framing, staleness marking, schema
    validation, tool-cap enforcement);
  - `bono-web` tests for `/api/cloud/v1/analyst` (auth, `analyst_not_entitled` `403`,
    `CLOUD_ANALYST_TRIALS_ENABLED` gating, isolated analyst cap protecting Q&A allowance,
    token-estimated reservation holds, exact-usage settlement on client aborts, tampered/expired
    `turn_state` rejection, provider adapter request/response mapping, PostHog capture).
