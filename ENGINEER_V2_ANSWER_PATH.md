# Engineer v2: the answer path (design)

This is the design for engineer v2's **answer path**: everything that happens when the pilot asks a
question on the radio (or a pilot-scheduled request fires), from local snapshot assembly through
`bono-web` orchestration and model execution back to streamed TTS playback.

Read `ENGINEER_V2.md`, `ENGINEER_V2_WEATHER.md`, `ENGINEER_V2_STRATEGY.md` (from
[Merging Race Estimator into MCTS](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/aa06ef20-f66d-48f2-9210-e38ff9dff230)),
and `ENGINEER_V2_ANALYST.md` (from
[Engineer v2: analyst and brief](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:6c17c86607530742ccccf5c5a3654b89aa5494c8463b50632cf738e2af90ac85))
first for why v2 exists and the upstream contracts (`weather_now`, `strategy_now`,
`score_custom_plan`, `brief_now`, `wake_analyst`). Once this design is approved and merged onto
`engineer-v2`, it updates `ENGINEER_V2.md` to settle the Answer Path connections and explicitly
replace the earlier Jev + compiled-analysis + prepared-answers plan. Like the other `ENGINEER_V2*.md`
pages, it is deleted when `engineer-v2` merges into `master`.

---

## Intent and why

Today's engineer runs a single reactive `Haiku 5.5` conversation (`skill/SKILL.md`). At `low` effort
it is fast (`p50 = 1.60 s`, `p90 = 2.85 s` total latency across 1,253 production calls in PostHog,
Nov–Dec 2026) but fails hard, unplanned, and vehicle-dynamics questions; at `high` effort it is
accurate but too slow on routine radio checks (`p50 = 6.31 s`, `p90 = 16.92 s` on staging, `n = 11`).

The original `ENGINEER_V2.md` sketch planned to route questions with **Jev** into a catalogue of
compiled Rust analyses plus pre-prepared post-event answers. Upstream v2 designs changed what the
Answer Path actually needs to do:

1. **Strategy, weather, and event judgment are already pre-computed before the pilot speaks.**
   The Strategy Engine continuously publishes `strategy_now` (top 3 moves, `stay out`, best `box now`
   service, rival stop windows, calibrated fuel/wear/pace, plus on-demand `score_custom_plan`). In
   Race sessions, the Analyst already wakes on inflection points (FCY, damage, weather/rival
   surprises, pit milestones) and publishes a compact `brief_now` with machine-checkable
   `INVALIDATE_WHEN` tags. That replaces the separate "prepared answers after events" layer.
2. **Jev is the wrong router for the remaining split.** Jev cannot extract arguments (lap numbers,
   corner names, custom race lengths), cannot split multi-part questions, is sensitive to JSON field
   order (`ENGINEER_V2.md`), and cannot emit the `wake_analyst` 1-line summary required by
   `ENGINEER_V2_ANALYST.md` when the pilot reports new car feel or strategic intent.
3. **Production traffic shows an enriched snapshot already covers ~78% of all turns (~82% in Race).**
   Auditing all **776** clean production pilot-spoken turns in PostHog (`posthog.ai_events`,
   2026-11-04 to 2026-12-04, 30 verified real pilots across 146 sessions; excluding staging,
   `is_test_user = true`, and cohort `298244` *Internal / Test users*):
   - **37.6% (292 turns)** is radio overhead (20.6% radio checks / greetings / Whisper silence
     hallucinations, 7.9% chit-chat & preferences, 5.2% garbled STT, 4.0% status callouts).
   - **62.4% (484 turns)** are substantive racing questions and commands:
     - Session / flags / penalties / status: `58` (`12.0%` subst; Race `25`)
     - Position / car ahead-behind / traffic: `56` (`11.6%`; Race `30`)
     - Tyres (temps, wear, pressures, window): `53` (`11.0%`; Race `10`) — triggered `23` SQL calls
       only because today's snapshot omits wear % and brake temps
     - Live fuel / VE / battery / pit-now: `46` (`9.5%`; Race `20`) — triggered `17` SQL calls,
       replaced by `strategy_now` + `brief_now`
     - Corner loss / driving coaching: `45` (`9.3%`; Race `4`, **91% Practice/Quali**)
     - Rival pace / leader / standings / rival pits: `42` (`8.7%`; Race `19`) — `18` of `42` only
       asked for overall/class leader, gap to leader, or session fastest lap
     - Car setup & balance advice: `39` (`8.1%`; Race `2`, **95% Practice/Quali**) — real prod logs
       showed `Haiku 5.5` at `low` contradicting itself three turns in a row on rear ARB direction
     - Own lap times / pace / sectors / stint avg: `38` (`7.9%`; Race `11`) — `14` of `38` only asked
       for own last or best lap
     - Strategy what-ifs / race planning: `27` (`5.6%`; Race `10`)
     - Damage & engine water/oil temps: `22` (`4.5%`; Race `11`) — triggered `12` SQL calls only
       because today's snapshot omits explicit zero/unreported damage and water/oil temps
     - Weather / rain / track temp / grip: `22` (`4.5%`; Race `2`)
     - Track layout / corner names / pit loss: `12` (`2.5%`; Race `2`)
     - Scheduled reminder requests: `9` (`1.9%`; Race `2`)
     - 50 Hz incident traces (spin / lockup / ABS / shake): `8` (`1.7%`; Race `4`)
     - Pit menu commands: `7` (`1.4%`; Race `2`, shipped late in the 30-day window)

The cleanest architecture is a **two-tier LLM answer path** behind a **parallel Orchestrator**:
- An **enriched v2 snapshot** lets a fast **Easy** model answer ~78% of all turns (~82% in Race) in
  one pass with zero SQL and zero routing delay (via parallel speculation).
- A dedicated zero-thinking **Orchestrator** prevents Easy from ever overconfidently winging a
  subtle wrench, setup question, corner coaching question, or multi-table lookup — routing those
  ~22% of turns (~18% in Race) to a stronger **Hard** model with full telemetry tools and
  `score_custom_plan`, while speaking a tailored acknowledgement immediately.

---

## Goals

- **Fast routine answers:** p90 reply time on Easy turns at or below today's `Haiku 5.5` `low`
  baseline (`~2.85 s` total), with **zero added serial routing latency** on Easy turns.
- **High-accuracy hard answers:** graded accuracy at or above `Haiku 5.5` `high` on wrenches,
  custom strategy what-ifs, driving coaching, car setup, and raw 50 Hz diagnostics, with median
  reply time `<= 5 s` (`ENGINEER_V2.md`).
- **Safe escalation, no small-model winging:** never rely on a small answer model to self-police
  whether it understands a subtle wrench; a dedicated classifier decides `easy` vs `hard` and biases
  uncertain cases to `hard`.
- **Provider-agnostic server boundary:** `bono-web` can pick and swap Orchestrator, Easy, and Hard
  independently across providers (Anthropic, OpenAI, Google, etc.) with zero desktop updates.
- **Keep every working radio behaviour from today's engineer:** acknowledgements without double-acks,
  mid-turn pilot steering, misheard speech handling, strict reply-language enforcement, scheduled
  requests (`schedule`), and pit-menu control (`pit`).
- **Benchmark quality first, price tiers second** *(decided with the pilot, 2026-12-04)*: pick the
  best model for each role empirically before deciding Bono Cloud's pricing/tier layout.
- **Zero blocking on the UI thread** (`AGENTS.md`).

## Non-goals

- **Jev routing and a compiled-analysis catalogue:** explicitly superseded by this design (reopening
  and replacing those `ENGINEER_V2.md` items; see **Changes to `ENGINEER_V2.md`**).
- **Separate "prepared answers after events" cache:** superseded by `strategy_now` + `brief_now`.
- **Non-Bono-Cloud providers (Claude BYOK, Ollama, OpenAI-compatible) and non-LMU sims in v1:**
  Bono Cloud and LMU first (`ENGINEER_V2.md`).
- **Proactive speech scheduling:** timing unasked speech against straights and spotter calls stays in
  the Proactive Calls & Speech Scheduler thread.
- **Pricing / Stripe tier plumbing:** deferred until the model benchmark settles the cost per radio
  hour for Orchestrator + Easy + Hard *(decided with the pilot, 2026-12-04)*.

## Anti-goals

- **Paying a serial LLM router hop on routine questions:** adding `+0.7–1.2 s` before Easy starts
  breaks the `low` p90 speed target.
- **Letting Speculative Easy execute side effects:** `pit` or `schedule` must never fire on the
  desktop before the Orchestrator approves `easy`.
- **Putting SQL or vehicle-dynamics advice on Easy:** keeps Easy's prompt small and avoids
  small-model SQL mistakes and contradictory setup advice.
- **Tuning prompts or routing rules to held-out wrenches:** wrench scenarios stay strictly held out
  (`ENGINEER_V2.md`).
- **Charging full conservative max-holds when Speculative Easy is cancelled on Hard turns.**

---

## Constraints

- **Telemetry and tools live on the pilot's PC (`telemetry.db`, one weekend lifetime).** All read
  and write tools (`pit`, `schedule`, `score_custom_plan`, `sql`, `track`, `schema`) execute locally
  off the UI thread.
- **Upstream v2 contracts & build sequencing (`ENGINEER_V2.md:147-148`):**
  Answer Path builds **after** the Weather Model, Strategy Engine, and Analyst (plus `bono-web`'s
  `/api/cloud/v1/analyst`) merge onto `engineer-v2` — not against long-lived stubs. Upstream systems
  own their derived tables and locks:
  - `weather_now` (`ENGINEER_V2_WEATHER.md`, settled and built);
  - `strategy_now` (Strategy Engine owns both the short lock and the derived table) and
    `score_custom_plan` (Strategy Engine's on-demand evaluator: lap-1 `Move` or fixed stop schedule
    `stay out until lap N, then box with service S; DefaultPolicy thereafter`, returning
    `strategy_now`'s metric fields; `ENGINEER_V2_STRATEGY.md:541-569`,
    `ENGINEER_V2_ANALYST.md:329-336`);
  - `brief_now` (Analyst owns both the short lock and the single-row derived table with columns
    `as_of_lap`, `as_of_session_time_s`, `wake_trigger`, `posture`, `stale`, `brief_text`, and
    evaluates `INVALIDATE_WHEN` tags itself so Answer Path only reads the already-evaluated
    `FRESH` / `STALE` / `ABSENT` status; `ENGINEER_V2_ANALYST.md:395-404`) and the `wake_analyst`
    urgent wake channel (Analyst owns the entitlement check and settings toggle; Answer Path
    forwards `(summary, lap, session_time_s)` non-blockingly and never waits on an in-flight wake,
    `ENGINEER_V2_ANALYST.md:211-216, 250-255, 269`).
- **Coexistence with v1 & fallback when `strategy_now` is absent *(Builder-check call)*:**
  - Non-Bono-Cloud providers (`Claude`, `Ollama`, `OpenAi`) stay on the existing v1 `Box<dyn Model>`
    path (`src/provider.rs`, `skill/SKILL.md`), untouched by v2 (`ENGINEER_V2.md:39-40`).
  - Bono Cloud sessions use the v2 Answer Path (`POST /api/cloud/v1/answer`) via a dedicated v2
    session runner rather than forcing structured routing/ack/`turn_state` events through
    `Box<dyn Model>`. When `strategy_now` is absent (Practice, Qualifying, Race lap 1 before the
    first settled batch, or future non-LMU sims on Bono Cloud), `cmd_quick` **keeps** today's
    `STRATEGY` line (`src/engineer/tool.rs:3064-3070`, `derived.rs:6346-6425`) so Practice and
    Qualifying fuel/lap checks remain fast on Easy; `STRATEGY_NOW` replaces `STRATEGY` only once
    populated.
- **Shared `bono-web` conventions (`D:\Projects\bono-web`):**
  - Runs on Cloudflare Workers (`wrangler.jsonc`) with `CloudWallet` Durable Objects, `authenticated`
    middleware, and Cloudflare AI Gateway (`src/lib/cloud-api.ts`).
  - Reuses the provider-neutral infrastructure built first for `/api/cloud/v1/analyst`
    (`ENGINEER_V2_ANALYST.md:481-516`): HMAC-signed opaque `turn_state`, token-estimated reservation
    holds, multi-provider `model_price` refresh/billing for the winning non-Anthropic providers
    within `cloud-protocol.ts`'s 4-bucket `tokenCost` model (`input`, `cacheRead`, `cacheWrite`,
    `output` + `longContext`, using only implicit/ephemeral prompt caching — no Gemini explicit
    cache-storage time billing), and PostHog `$ai_generation` capture.
  - Desktop owns prompts, snapshot formatting, and tool schemas; `bono-web` owns auth, entitlement,
    wallet reserve/settle, provider/model/effort selection, and Cloudflare AI Gateway routing.
  - Disjoint internal ledger IDs per client `request_id` use colon prefixes (`orch:<id>`,
    `easy:<id>`, `hard:<id>`, `cont:<id>`, matching `cloud-api.ts:329-332`).
- **Existing desktop building blocks:** `src/engineer.rs` (`Engineer`, `Steer`, `ScheduledTurn`,
  `LanguageDetector`), `src/engineer/acknowledgement.rs`, `src/engineer/pit.rs`,
  `src/engineer/schedule.rs`, `src/engineer/tool.rs` (`cmd_quick`, `cmd_track`, `cmd_schema`,
  `cmd_sql`), `src/provider/bono_cloud.rs` (auth and shared `Lease`).
- **`AGENTS.md` applies:** simplest design that works, UI thread never blocked, documented library
  behavior only.

---

## Approaches considered

### Routing & execution architecture

1. **Approach A — Fast front-line agent = "Answer or Escalate" (1 hop easy, 2 hops hard).**
   Every turn goes straight to Easy (with snapshot + `pit` + `schedule` + `escalate(reason)`). Easy
   either answers directly or emits a short ack and calls `escalate` to hand off to Hard.
   - *For:* Simplest control flow; zero speculative waste; single warm cache.
   - *Against:* Relies on the small Easy model to recognize when a subtle wrench or nuance is beyond
     it — high risk of overconfident wrong answers instead of escalating. Also delays Hard start by
     ~`0.9–1.2 s`.
2. **Approach B — Dedicated Orchestrator in parallel with Speculative Easy — chosen (2026-12-04).**
   At `t = 0`, `bono-web` starts both a tiny zero-thinking Orchestrator (`easy | hard`, tailored
   `ack`, `wake_analyst`) and Speculative Easy (buffered inside `bono-web`). If Orchestrator picks
   `easy` (~`0.4–0.7 s`, before Easy's ~`1.2 s` TTFT), Easy's buffer flushes straight to desktop
   with zero added latency. If Orchestrator picks `hard`, `bono-web` aborts Easy, streams
   Orchestrator's `ack` immediately, and starts Hard.
   - *For:* Eliminates small-model "winging it" risk (Orchestrator cannot answer, only classify, and
     biases safe toward `hard`); keeps Easy p90 at `low` speed; starts Hard ~`0.5 s` sooner with an
     instant tailored ack; negligible wasted Easy spend on ~22% Hard turns (Haiku-tier input with
     warm cache).
   - *Against:* More `bono-web` orchestration (buffering Easy until Orchestrator resolves, abort-safe
     exact-usage wallet settlement) and 3 prompts instead of 2.
3. **Approach C — Serial Orchestrator -> Easy or Hard.**
   Run Orchestrator first, then dispatch to Easy or Hard.
   - *For:* Simplest branching and zero speculative calls.
   - *Against:* Adds `+0.7–1.2 s` to 100% of routine questions, breaking the `low` p90 speed target.

### Easy vs Hard tool split

1. **Option 1 — Enriched v2 snapshot + `pit` + simple `schedule` on Easy; all deeper lookups,
   coaching, setup, and what-ifs on Hard — chosen (2026-12-04).**
   - *For:* Zero new Rust read tools; tiny Easy prompt (no SQL schema); razor-sharp Orchestrator
     boundary; PostHog production data shows the enriched snapshot alone already keeps **~78% of all
     turns** and **~82% of Race turns** on Easy; avoids splitting driving questions across Easy/Hard
     (where real logs showed `Haiku 5.5` mixing up turns and contradicting itself on ARB direction).
   - *Against:* Practice/Qualifying corner-loss and rival-lap lookups pay Hard's latency (`~3–5 s`)
     and token price (~`8 pp` more Hard traffic overall, ~`6 pp` in Race, vs Option 2).
2. **Option 2 — Same enriched snapshot + 2–3 typed Rust read tools on Easy (`corners`,
   `laps_and_rivals`, `track`).**
   - *For:* Reduces Hard share from ~`22%` to ~`14%` overall (~`18%` to ~`12%` in Race) by keeping
     mechanical single-driver corner diffs and rival lap checks on Easy.
   - *Against:* Adds Rust query helpers to maintain and creates a fuzzy Orchestrator boundary inside
     driving coaching (*"where am I losing time?"* vs *"how do I get below 1:30?"*).
3. **Option 3 — Give Easy read-only derived-table `sql`.**
   - *For:* Zero new Rust read helpers.
   - *Against:* Bloats Easy's prompt with the full SQL schema and caveats, and keeps small-model SQL
     errors alive.

---

## The design

### System overview

```text
Pilot speaks (or ScheduledTurn fires)
        │
        ▼
┌──────────────────────────────────────────────────────────┐
│ Desktop Answer Path (bg task off UI thread)              │
│  1. Resolve reply_language + assemble Enriched Snapshot  │
│     (cmd_quick + 4 lines + weather_now + strategy_now    │
│      + brief_now + pit_menu + pending schedules)         │
│  2. Build compact spoken transcript (last 6–10 turns)    │
│  3. POST /api/cloud/v1/answer (SSE stream) ──────────────┼──▶ bono-web Worker
│     ├─ on "ack"          -> Acknowledgement + TTS        │     Turn 1 (mode="pilot"):
│     ├─ on "wake_analyst" -> Analyst urgent trigger       │       ├─ Orchestrator (JSON, no thinking)
│     ├─ on "text_delta"   -> Acknowledgement + TTS        │       └─ Speculative Easy (buffered!)
│     └─ on "tool_calls"   -> run local tools + drain      │       If "easy": flush Easy stream
│                             Steer -> POST continuation   │         (backup escalate -> switch to Hard)
│                             with signed turn_state       │       If "hard": abort Easy (exact settle),
│  4. Apply staged Schedule changes + keep PitTool state   │         emit "ack", stream Hard model
└──────────────────────────────────────────────────────────┘     Continuations (turn_state != null):
                                                                   skip Orchestrator -> pinned route
```

---

### 1. Turn Flow, Speculation & Cross-Model History

#### Round 1 — Pilot-spoken turn (`mode: "pilot"`)
At `t = 0`, `bono-web` launches two upstream calls concurrently:
1. **Orchestrator** (non-streaming JSON, zero/minimal thinking, bounded by a `1.5 s` timeout
   *(my call)*).
2. **Speculative Easy** (streaming upstream, **buffered in memory inside the Worker**).

Nothing from Speculative Easy — neither text chunks nor tool calls — is written to the client SSE
stream until the Orchestrator resolves:
- **Orchestrator returns `route: "easy"`:**
  - Open HTTP `200 text/event-stream`, emit SSE `meta` (`{ route: "easy", escalated: false, wake_analyst }`),
    flush Easy's buffered chunks, and pipe the remaining Easy stream straight through. Because
    Orchestrator (`~0.4–0.7 s`) normally finishes before Easy's TTFT (`~1.2 s`), Easy streams with
    zero added latency.
  - **Defense-in-depth `escalate` interception *(Builder-check call)*:** Easy is **never** buffered
    past Orchestrator resolution (preserving zero added Easy latency), and Easy's prompt instructs it
    to emit zero text before calling `escalate(reason)`. If Easy calls `escalate`:
    - `bono-web` intercepts `escalate` server-side (never sends it to desktop), settles Easy's usage,
      reserves and dispatches **Hard**, and emits `event: meta` (`{ route: "hard", escalated: true, wake_analyst }`).
    - **Clean `escalate` (zero non-whitespace text emitted yet):** `bono-web` emits **no** `event: ack`;
      desktop speaks its own localized `acknowledgement::phrase(&lang)` immediately on seeing
      `escalated: true` (reusing desktop's 45+ voice-language table at
      `src/engineer/acknowledgement.rs:138-157` without duplicating i18n in `bono-web`).
    - **Spoken-prefix `escalate` (Easy already streamed non-whitespace text before calling
      `escalate`):** `bono-web` still dispatches Hard and appends Easy's already-emitted text to
      Hard's turn input (`[Prior assistant text already heard by pilot: "..."]`) so Hard continues or
      corrects it cleanly without repeating it.
- **Orchestrator returns `route: "hard"` *(Builder-check call on admission order)*:**
  - Immediately cancel Speculative Easy's upstream request and release/settle its `CloudWallet` hold
    **before** reserving Hard (so `easy` and `hard` holds never overlap and cause a false `429`
    near budget exhaustion).
  - Reserve `hard:<requestId>` and open Hard's upstream streaming request, waiting for Hard's HTTP
    `200 OK` response headers (which arrive before model thinking finishes, typically `~0.2–0.5 s`).
    This keeps auth `401`, lease `409`, allowance `429`, `413`, and upstream `503` failures as
    clean **pre-SSE HTTP status codes** — matching `cloud-api.ts:408-416`, preserving desktop's
    transparent `401`/`409`/`503` retry/renewal flow (`bono_cloud.rs:738-753`), and guaranteeing no
    false `ack` is spoken before a refused or failed turn.
  - As soon as Hard's `200 OK` headers arrive (`~0.8–1.2 s` total, ahead of desktop's `1.75 s`
    fallback timer at `src/engineer.rs:436-440`), open HTTP `200 SSE`, immediately emit `event: meta`
    (`{ route: "hard", escalated: false, wake_analyst }`) and `event: ack` (`{ text: orchestrator.ack }`),
    then pipe Hard's stream through.
- **Orchestrator timeout (`> 1.5 s`) or upstream error *(my call)*:**
  - Fail-safe to **Hard**: cancel and release Speculative Easy, reserve and dispatch Hard, emit
    `meta` (`{ route: "hard", escalated: false, wake_analyst: null }`) with **no** synthetic `ack`
    (letting desktop's `2 s` `ACKNOWLEDGE_AFTER` timer fire cleanly), and pipe Hard's stream. Never
    let an Orchestrator outage allow Easy to wing a subtle wrench.

#### Round 1 — Fired scheduled turn (`mode: "scheduled"`) *(my call)*
The pilot is not waiting on push-to-talk, so `bono-web` **skips Speculative Easy** completely (zero
wasted spend):
- Run Orchestrator alone (without requesting an `ack`), then dispatch to the winning route (`easy`
  or `hard`) and return the answer (streaming or buffered JSON, no `ack` event).
- `[SILENCE]` remains supported on both Easy and Hard so a fired request with nothing worth saying
  stays quiet.

#### Tool continuation rounds (`turn_state != null`)
- Continuations carry the HMAC-signed opaque `turn_state` from the previous round plus
  `tool_results` and any mid-turn `steer` messages.
- `bono-web` skips both the Orchestrator and Speculative Easy and routes directly to the model pinned
  in `turn_state` (preserving native provider reasoning/thought signatures and tool blocks across
  the tool loop within that turn).
- **Round caps *(my call)*:** Easy max `2` tool rounds (e.g. `pit` / `schedule` -> confirm); Hard
  max `5` tool rounds, with a final no-tools wrap-up round when the cap is reached (mirroring
  `LAST_ROUND` in `src/provider/claude.rs:694`).

#### Cross-turn conversation history (provider-neutral)
Because Turn `N` may run on Easy (e.g. Anthropic) and Turn `N+1` on Hard (e.g. OpenAI or Google),
desktop maintains a **provider-neutral spoken transcript** across turns rather than one provider's
raw message array:
- Keeps the last **6–10 spoken exchanges** (`user` question + `assistant` final spoken reply) plus
  **actually-played proactive calls** fed back from the Proactive Calls / Speech Scheduler
  (tagged as an assistant radio entry, e.g. `[Proactive call] ...`, only when actually played over
  the radio — never for calls that expired unplayed — so follow-ups like *"Copy, do it"* or *"Why
  box now?"* have verbatim context for both Orchestrator and Easy/Hard *(Builder-check call)*), plus
  any pending desktop briefing notes (unheard answers, prior-turn pit changes whose history was
  dropped via `PitTool::begin`, scheduled requests that fired since the last pilot turn).
- **No old snapshots and no old tool-result dumps** are carried into subsequent turns. Only the
  current turn carries the fresh live Enriched Snapshot.
- Reset automatically on new game session / weekend / manual reset (`follow_game_session`), matching
  today's `Engineer` lifecycle.
- This keeps Easy's system + tools + transcript prefix compact and cache-warm while letting Hard use
  a completely different provider.

---

### 2. Enriched v2 Snapshot (owned here; read by Easy, Hard & Evaluation)

Attached to the current turn's user message inside `[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]` /
`[END UNTRUSTED TELEMETRY SNAPSHOT]` (preserving `skill/SKILL.md`'s prompt-injection boundary for
simulator strings). Built off the UI thread from `cmd_quick` (`src/engineer/tool.rs:2872-3214`) plus
four compact additions and the three v2 upstream blocks:

1. **Existing `cmd_quick` core lines:** `QUICK` (lap, sector, delta, invalid, pos/class pos, gaps
   ahead/behind, data staleness), `SESSION`, `WEATHER`, `FORECAST`, `CONDITIONS`, `SESSIONS`,
   `TRACK`, `SETUP` status line, `TRAFFIC`, `ENERGY`, `ALERTS (act now)`, `INFO`, plus `PIT MENU NOW`
   / `PIT OPTIONS` (when available) and `Scheduled requests:`.
2. **Compact additions to `cmd_quick` *(eliminating ~80+ SQL turns/month)*:**
   - **`TYRES` (live sims):** add `life_left_pct` (`tread left`) + `stint_wear_pct_per_lap` + brake
     temps (`brake_c` and optimal) alongside centre temps and pressures. (Non-live sims already print
     tread left at `src/engineer/tool.rs:3113`.)
   - **`LAPS`:** own `last <mm:ss.s> (valid|invalid)` and `best <mm:ss.s>`, plus class leader
     surname, best lap, and gap to leader (and overall leader when multiclass).
   - **`DAMAGE & ENGINE`:** explicit damage summary even when clean (`damage none`, naming unreported
     parts, carrying over `damage_info` from `src/engineer/tool.rs:893`) plus `water_c` and `oil_c`.
3. **v2 upstream blocks:**
   - **`WEATHER_NOW`** (from `weather_now`, `ENGINEER_V2_WEATHER.md`): live rain level / continuous
     rain, hidden water & wetness step, 10m/30m rain and dry probabilities, surprise scores.
   - **`STRATEGY_NOW`** (from `strategy_now`, `ENGINEER_V2_STRATEGY.md`): top 3 moves + `stay out` +
     best `box now` service (with paired leads, `P(dry)`, `held_for`, hinges-on), calibrated
     pace/fuel/tyre life, and nearby class rivals' estimated stop windows. Replaces today's
     `STRATEGY` line when populated; when `strategy_now` is absent (Practice, Qualifying, Race lap 1
     before MCTS settles, or non-LMU), `cmd_quick` keeps today's `STRATEGY` line
     (`src/engineer/tool.rs:3064-3070`) *(Builder-check call)*.
   - **`BRIEF_NOW`** (from `brief_now`, `ENGINEER_V2_ANALYST.md`): tagged `FRESH`, `STALE` (if any
     machine-checkable `INVALIDATE_WHEN` tag tripped while a new wake is in flight), or `ABSENT`
     (Practice/Quali or non-entitled/disabled). When `STALE`, its override is ignored in favour of
     live `strategy_now` (`ENGINEER_V2_ANALYST.md:270-272`).

---

### 3. Tool Catalogue & Prompt Boundaries (Option 1 — owned here)

#### Easy tools (3 total — zero SQL, zero database schema in Easy's prompt)
| Tool | Runs on | Scope |
|---|---|---|
| `pit` | Desktop | Unchanged `PitTool` (`read`, `change`, `request_stop`, `cancel_stop`, `src/engineer/pit.rs`). |
| `schedule` (simple subset) | Desktop | `add` / `replace` / `cancel` accepting **`time`, `laps`, and `session` triggers only**. The SQL `condition` trigger is omitted from Easy's schema so Easy cannot invent SQL. |
| `escalate` | `bono-web` (intercepted) | `{ reason: string }` — defense-in-depth escape hatch if Easy receives a turn that actually needs deeper telemetry, SQL, `score_custom_plan`, or a conditional schedule. Never reaches desktop. |

#### Hard tools (6 total)
| Tool | Runs on | Scope |
|---|---|---|
| `score_custom_plan` | Desktop | Direct wrapper over Strategy Engine's on-demand evaluator (`ENGINEER_V2_STRATEGY.md:560`, same schema as `ENGINEER_V2_ANALYST.md:329-336`) for custom what-if stop plans. |
| `sql` | Desktop | Read-only SQLite query over all derived tables (`corner_passes`, `lap_stats`, `lap_wheel_stats`, `lap_sector_stats`, `cars_now`, `wheels_now`, `sectors_now`, `drivers_now`, `stints`, `setup_now`, `setup_changes`, `earlier_laps`, `forecast_now`, `sessions_now`, `rules_now`, `weather_now`, `strategy_now`, `brief_now`) **and** raw 50 Hz recording tables (`telemetry`, `telemetry_wheel`, `car_state`, `scoring`), reusing `derived.rs`'s 10 s timeout and row/byte caps. |
| `track` | Desktop | Compact circuit summary: pit loss, pit lane entry/exit, sectors, turn names/scales (`cmd_track`). |
| `schema` | Desktop | On-demand raw table column catalog (`cmd_schema`), omitted from Easy's prompt. |
| `pit` | Desktop | Full `PitTool`. |
| `schedule` (full) | Desktop | Full `ScheduleTool`, including SQL `condition` triggers (`src/engineer/schedule.rs:69-71`). |

#### Prompt split
Both Easy and Hard keep today's spoken-TTS radio rules from `skill/SKILL.md:28-36` (plain speech
only, no markdown/symbols/abbreviations, spell out units in the reply language, lap times >= 1 min in
minutes and seconds, surnames for rivals, terse decision-first answers, untrusted-telemetry
injection boundary, honest uncertainty without inventing causes).
- **Easy prompt (slim, cache-warm):** radio rules, how to read the Enriched Snapshot (`STRATEGY_NOW`,
  `BRIEF_NOW` including `STALE` handling, `WEATHER_NOW`), `pit` confirmation rules (apply direct
  requests, propose own ideas first), simple `schedule` rules, STT mishearing rules, and a single
  rule to call `escalate` silently (no text first) if the question requires anything outside the
  snapshot. **Zero SQL schema or coaching/setup rulebook.**
- **Hard prompt:** radio rules + derived-table catalog & evidence rules from `skill/SKILL.md`
  (clean-first corner reference selection, 20 s 50 Hz incident query shape, setup-outline usage,
  `score_custom_plan` rule — never invent strategy numbers by hand — and no redundant pre-tool
  `"Copy, checking."` when `bono-web` already emitted an `ack`).

---

### 4. Orchestrator Contract (owned here)

#### Input (~300–500 tokens)
1. Cacheable system prompt with exact routing rules, `ack` style rules, and `wake_analyst` criteria.
2. Compact **situation header** (~8–10 lines, built by desktop):
   - `mode`: `pilot` | `scheduled`
   - `session_type` & `phase` (e.g. `race | green`)
   - `reply_language`: `{ code, name }` (e.g. `it / Italian`)
   - `brief_status`: `fresh | stale | absent` + 1-line `brief_call` if fresh
   - `strategy_now`: `present | absent`
   - `active_alerts`: 1-line copy of `ALERTS (act now)` (e.g. `FLAT FL`, `FCY`, or `none`)
3. Last **3–5 spoken exchanges** (plain text only, oldest first, no snapshots).
4. New pilot question (or fired scheduled instruction) last.

#### Output (enforced via provider structured JSON schema)
```json
{
  "route": "easy" | "hard",
  "ack": "Copy, checking your corners.",
  "wake_analyst": null
}
```
- `ack`: required non-empty string (`<= 8` words, plain spoken text in `reply_language`, no markdown)
  **only** when `route == "hard"` and `mode == "pilot"`; `null` otherwise.
- `wake_analyst`: `null` on routine questions; a 1-line English summary (e.g.
  `"Pilot reports front left feels dead and losing entry grip"`) **only in Race sessions** when the
  pilot shares new car feel, grip/visibility feedback, risk preference, traffic trouble, or
  strategic intent that `strategy_now` cannot see (`ENGINEER_V2_ANALYST.md:250-255`).

#### Routing criteria (explicitly biased safe: *"when unsure, pick `hard`"*)
- **Route `easy`** only when clearly covered by:
  - Enriched Snapshot / `WEATHER_NOW` / `STRATEGY_NOW` / fresh `BRIEF_NOW`: position, gaps ahead &
    behind, leader / class leader & gap to leader, own last/best lap & live delta, tyre temps / wear /
    pressures / brake temps, damage & engine temps, weather & forecast, live fuel/VE/battery &
    current pit-now/stay-out call, session time/laps/flags/penalties/track limits.
  - Radio checks, greetings, acknowledgements, chit-chat, unit/language/app questions, driver status
    callouts, or genuinely garbled/unintelligible STT (unless clearly asking a deep question despite
    a typo).
  - Direct `pit` actions with explicit or snapshot-known targets (*"box this lap"*, *"set 90 litres"*,
    *"cancel box"*).
  - Simple `time` / `laps` / `session` / `cancel` `schedule` requests (*"remind me in 3 laps"*,
    *"update every lap"*).
- **Route `hard`** for everything else, including:
  - All corner-loss & driving coaching questions (*"where am I losing time?"*, *"entry to T5"*,
    *"how do I get under 1:30?"*).
  - All car setup & balance advice (*"rear is loose"*, *"understeer on throttle"*, *"ARB / brake
    bias / ride height?"*).
  - Rival pace, closing rates, rival pit history, multiclass closing, or arbitrary standings lookups
    beyond leader / car ahead & behind.
  - Own sector times, multi-lap pace trends, stint averages, or pit-stop timing.
  - Ad-hoc strategy what-ifs & race-distance planning (*"30-min race how much fuel?"*, *"if I put
    90 L now?"*, *"gap needed to stay P1 after pit?"*).
  - Raw 50 Hz incident / handling diagnosis (*"why did I spin?"*, *"locking up?"*, *"ABS
    triggering?"*, *"wheel shaking?"*).
  - Track layout / corner names / pit-loss lookups.
  - Conditional `schedule` triggers requiring SQL (*"tell me when tyres hit 70°C"*, *"when pit
    window opens"*, *"when I enter the final lap"*).
  - Any Race strategy / pit decision while `brief_status == "stale"` or a major new alert (`FLAT`,
    `PARTS DETACHED`, `FCY`) is active without a fresh brief.

---

### 5. Desktop <-> `bono-web` Wire Contract (`POST /api/cloud/v1/answer`)

Provider-neutral SSE endpoint under `bono-web`'s existing `authenticated(...)` wrapper
(`D:\Projects\bono-web\src\lib\cloud-api.ts`), reusing desktop bearer auth and the shared session
`Lease` (shared with the Analyst worker per `ENGINEER_V2_ANALYST.md:217-219`).

#### Request (Desktop -> `bono-web`)
```json
{
  "request_id": "turn-uuid-r1",
  "turn_id": "turn-uuid",
  "session_id": "lease-id",
  "mode": "pilot",
  "reply_language": { "code": "it", "name": "Italian", "explicit": true },
  "situation": {
    "session_type": "race",
    "phase": "green",
    "brief_status": "fresh",
    "brief_call": "Stay out until L28 fuel window.",
    "strategy_now_present": true,
    "active_alerts": "none"
  },
  "transcript": [
    { "role": "user", "text": "Gap behind?" },
    { "role": "assistant", "text": "Ruiz is 1.4 seconds behind." }
  ],
  "question": "Dove sto perdendo tempo nell'ultimo giro?",
  "snapshot": "[BEGIN UNTRUSTED TELEMETRY SNAPSHOT]\n...\n[END UNTRUSTED TELEMETRY SNAPSHOT]",
  "prompts": {
    "orchestrator": "...",
    "easy": "...",
    "hard": "..."
  },
  "tools": {
    "easy": [ ... ],
    "hard": [ ... ]
  },
  "turn_state": null,
  "tool_results": null,
  "steer": null,
  "last_round": false
}
```
- On **Round 1**, `turn_state` and `tool_results` are `null`. Desktop sends `prompts` and `tools`
  so desktop owns prompt/schema alignment with local derived tables (`bono-web` validates sizes and
  strips unknown fields, matching `cloud-protocol.ts`). *(Alternative left to builder: hash-keyed or
  server-pinned static prompts if payload size ever matters, though prompts are only a few KB.)*
- On **tool continuations (Round 2+)**, desktop sends `turn_id`, `session_id`, `reply_language`,
  `turn_state` (echoed verbatim), `tool_results`, and optional `steer: string[]` (drained from
  `Steer::take()`). `snapshot` and `prompts.orchestrator` are omitted; everything else from Round 1
  is sent again. On the final wrap-up round (round cap hit), desktop sends `last_round: true` with
  empty `tools.easy` / `tools.hard`.
- **`reply_language.explicit`** is v1's "told" flag: `true` when desktop would tell a v1 model
  `[Reply in <Name>.]` (a reply language is selected, the pilot was heard speaking it, or the turn is
  scheduled); `false` when the language is only the last one the pilot used, and the engineer
  replies in the question's own language.
- **`question`** carries the pilot's words, any one-off notes (unheard answers, lost pit changes),
  then v1's `[Asked at <UTC time>]` line. A failed telemetry read still sends `snapshot` between
  its markers, holding one `SNAPSHOT UNAVAILABLE` line, with an `unknown` `situation`.

#### SSE Response (`bono-web` -> Desktop)
Normalized provider-neutral SSE events:
- `event: meta` — `{ "route": "easy" | "hard", "escalated": false, "wake_analyst": null | "..." }`
- `event: ack` — `{ "text": "Copio, controllo le curve." }` (only on `hard`, `mode: "pilot"`)
- `event: text_delta` — `{ "text": "..." }` (streamed directly to `Acknowledgement` -> TTS)
- `event: tool_calls` — `{ "calls": [{ "id": "...", "name": "...", "input": { ... } }], "turn_state": "<hmac-signed opaque blob>" }`
- `event: done` — `{ "stop_reason": "end_turn" | "max_tokens" | "refusal", "limit"?: "plan_limit" | "hard_limit", "usage": { "input_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0 } }`
- `event: error` — `{ "code": "...", "message": "..." }`

`usage` counts the tokens of every inference this response ran (Orchestrator, Easy, Hard):
`input_tokens` excludes cache reads and writes. A missing field counts as `0`. A response ending in
`tool_calls` may also end with `done` (its `stop_reason` is ignored) to report its usage; desktop
adds up every response's usage for the turn's chat detail and log.

`done.limit` (`plan_limit` or `hard_limit`) ends a turn whose `escalate` the server intercepted
because the account can't have Hard; `done.stop_reason` stays `end_turn` there, so desktops from
before limits accept it. Without `limit` (missing or `null`), or with one desktop doesn't know, the
turn ends as `stop_reason` says. `plan_limit` and `hard_limit` mean: `plan_limit` when its plan doesn't include it (Base), `hard_limit` when this week's
Hard share is used up (Plus, Pro, trial). The server says nothing for them (`escalate.reason` is
never spoken); desktop ends the turn with its own radio line in `reply_language.code`
(`radio.plan_limit` / `radio.hard_limit`), handed out as text after anything said before. The turn
is answered with it: spoken, kept in the transcript, its `schedule` changes kept, never asked again.

The entitlement (`GET /v1/entitlement`) may carry the Hard share inside the week, as
`week.hard: { "budget": n, "used": n, "remaining": n, "exhausted": bool }` (`exhausted` optional,
`remaining` unread; numbers in the server's own units). Missing, `null` or unreadable, it's ignored;
Base sends `null`. The topbar keeps showing the one allowance, and
adds a line only from 80% of `budget` used ("running low") and once `exhausted` or `used >= budget`
("limit reached").

#### Server obligations (what desktop's client relies on)
- **`escalate` is intercepted on every round**, continuations included: Easy's refused tool calls
  tell it to escalate, so it can call `escalate` in round 2. Desktop never runs it.
- **An invalid or expired `turn_state`** is answered `400` with code `invalid_request` and no
  `x-should-retry` / `Retry-After` header, never `409` (desktop retries `409`s).
- **`last_round: true`:** keep the turn's tool definitions (the history holds tool calls) and send
  the provider's "no tool use" choice (e.g. Claude's `tool_choice: none`), rather than an empty tool
  list.
- **Tool results** are `[{ "id": "<the call's id>", "content": "...", "is_error": bool }]`, and
  `request_id` is desktop's own (`req-` and 32 hex digits), new for every inference including retries.
- **`reply_language.explicit: false`:** add no `[Reply in <Name>.]` to any model's messages (turn 1
  or after tool results); the engineer replies in the question's own language.
- **Repeated continuation fields:** the server takes the turn's messages from `turn_state` and
  ignores the repeated `question`, `transcript`, `situation` and `mode`; it uses each round's
  `prompts.easy` / `prompts.hard`, `tools`, `reply_language` and `steer`.
- **Retries after `200`:** desktop asks again (same body, new `request_id`, at most twice per round)
  when a stream ends early or sends `error` before any `ack`, `text_delta`, `tool_calls` or escalated
  `meta`, unless the code is `invalid_request`, `allowance_exhausted` or
  `daily_allowance_exhausted`. A repeated `meta` is fine; desktop forwards `wake_analyst` once per
  turn.

#### `bono-web` responsibilities & billing safeguards
- **Independent model config:** `wrangler.jsonc` owns provider, model, effort, and `max_tokens` for
  each role (`CLOUD_ORCH_PROVIDER/MODEL/EFFORT`, `CLOUD_EASY_*`, `CLOUD_HARD_*`), routed through
  Cloudflare AI Gateway. Only the benchmark-winning providers' adapters are implemented first.
- **Prompt caching:** each provider adapter applies that provider's documented prompt-caching
  mechanism to the static system + tools prefix (especially critical for Easy and Orchestrator).
- **Disjoint ledger rows & abort-safe settlement:**
  - Ledger keys per turn: `orch:<requestId>`, `easy:<requestId>`, `hard:<requestId>` (and
    `cont:<requestId>` for continuations), linked by `turn_id`.
  - **Token-estimated reservation holds** (not `1 byte = 1 token`), matching
    `ENGINEER_V2_ANALYST.md:504-508`.
  - **Speculative Easy abort settlement *(hard requirement; Builder-check call on policy)*:** when
    Orchestrator picks `hard` and `bono-web` aborts Speculative Easy:
    - Abort Easy immediately and **release/settle `easy:<requestId>` before calling `reserve()` for
      `hard:<requestId>`**, eliminating overlapping holds in `CloudWallet`.
    - Add a `speculative: true` flag to `CloudWallet` reservations (`cloud-wallet-core.ts`) so
      speculative holds **never** settle with `conservative = true` (including on DO alarm
      `recover()`). If the provider already emitted input-token usage before abort (e.g. Anthropic's
      `message_start`), settle those exact reported tokens; if aborted before any usage event arrived
      (or if the isolate died before settlement), settle at **`$0` (`usageReported: false`)** and
      absorb the negligible prefill cost (~`$0.00003–$0.00005`/question, ~`$0.005`/active user/week
      at Haiku-tier rates) rather than draining full Easy output tokens or billing users for an
      aborted speculation they never saw.
- **HMAC-signed `turn_state`:** carries the winning route + provider-specific multi-turn reasoning
  and tool blocks across continuation rounds of one turn, signed with a server secret and expired
  after a short TTL (e.g. 5 minutes).
- **Telemetry:** log each upstream call to PostHog (`captureAiGeneration`) with distinct
  `$ai_span_name`: `bono_cloud_orch`, `bono_cloud_easy`, `bono_cloud_hard`, linked by
  `$ai_trace_id = turn_id` and `$ai_session_id = session_id`, plus routing outcome properties
  (`answer_route`, `answer_escalated`, `answer_speculative_aborted`, `answer_wake_analyst`).

---

### 6. Preserved Engineer Behaviours (where each lives)

| Existing behaviour | Where it lives in v2 | Exact mechanics |
|---|---|---|
| **Acknowledgements before slow work** (`src/engineer/acknowledgement.rs`, `ACKNOWLEDGE_AFTER = 2 s`) | Orchestrator (`ack` on Hard) + Desktop `Acknowledgement` safety net | **Easy:** no upfront ack; desktop's 2 s timer stays active as fallback. **Hard:** `bono-web` emits SSE `ack` (~0.6 s); desktop feeds it into `Acknowledgement` as an already-spoken ack (cancelling the 2 s timer and suppressing any redundant pre-tool ack text if Hard writes one). Hard's prompt also suppresses pre-tool acks. **Scheduled:** zero acks. |
| **Pilot speaking again mid-turn ("Steering")** (`src/engineer.rs:1482-1491`) | Desktop `Steer` queue + `bono-web` continuation injection | Unchanged desktop `Steer` queue. During **Hard's tool loop**, desktop drains `Steer::take()` and passes `steer: [...]` alongside `tool_results` + `turn_state`; `bono-web` injects `[The pilot spoke again...]` before `[Reply in X.]`, staying on Hard without re-routing. Speech arriving during **Easy** or during final text streaming waits for the turn to end and runs immediately as the next normal turn (`src/engineer.rs:1967-2010`). |
| **Misheard speech / STT noise** (`skill/SKILL.md`) | Orchestrator routes to **Easy**; Easy applies STT rules | Garbled/truncated transcripts route to Easy (cheap & fast), unless a typo obviously masks a deep question (*"tragedy for next stint"*). Easy infers obvious racing mishearings in context, asks *"Say again?"* when unclear, and never executes `pit` or `schedule` on garbled speech. |
| **Reply-language rules** (`src/engineer.rs:1510-1515, 1644-1646`) | Desktop `LanguageDetector` + structured `reply_language` across all 3 models | Desktop owns language detection, fixed-language setting, voice availability, and `last_lang`, sending `reply_language: { code, name, explicit }`. `bono-web` passes it to Orchestrator (`ack` — desktop falls back to `acknowledgement::phrase(&lang)` if empty/unusable), Easy, and Hard, repeating `[Reply in <Name>.]` at the end of turn 1 and after every `tool_results` round when `explicit` (never when it's `false`; see §5). |
| **Scheduled requests (`schedule`)** (`src/engineer/schedule.rs`) | Desktop `Schedule` + Easy (simple) / Hard (SQL conditions) + `mode: "scheduled"` | **Creation:** `time`/`laps`/`session`/`cancel` live on Easy (and Hard); SQL `condition` triggers route to Hard (omitted from Easy's schema). Speculative Easy buffering prevents premature execution. **Firing:** desktop keeps gathering (`GATHER_SNAPSHOTS`), staleness (`DEFAULT_STALE`), and drop-on-pilot-speech; fired batches call `/api/cloud/v1/answer` with `mode: "scheduled"` (no speculation, no ack, `[SILENCE]` kept). Spoken output hands off to Proactive Calls & Speech Scheduler once built (keeping `speak_scheduled` until then). |
| **Pit-menu changes (`pit`)** (`src/engineer/pit.rs`) | Desktop `PitTool` + both Easy and Hard | Both Easy and Hard have `pit`. Speculative Easy buffering ensures `pit` never runs on a turn routed to Hard. Desktop preserves `PitTool::begin/keep` cross-turn change notes (`pit.rs:82-102`) inside the cross-turn briefing notes. |

#### Analyst `wake_analyst` handoff (`ENGINEER_V2_ANALYST.md:250-255`)
When SSE `meta` arrives with a non-null `wake_analyst` string during an active LMU Race (and the
Analyst worker is enabled/entitled), desktop immediately forwards the 1-line summary + lap/timestamp
to the Analyst's **urgent** wake queue without delaying or blocking the live radio reply.

---

### 7. Model Selection & Benchmark Plan (pre-pricing gate)

Per `ENGINEER_V2.md:30-31`, every benchmark batch runs candidates side by side on the same frozen
inputs so API speed drift doesn't skew comparisons. Pricing tiers are decided **only after** this
benchmark measures real quality, latency, and cost per radio hour *(decided with the pilot,
2026-12-04)*.

#### Two-wave execution schedule & datasets *(decided with the pilot, 2026-12-04)*
Rather than blocking all model selection on Strategy Engine and Analyst merging first, benchmarking
runs in **two waves** via a local direct-API runner (under gitignored `benchmarks/`, matching
`ENGINEER_V2_ANALYST.md:607-609`), before writing production `bono-web` adapters:

1. **Wave 1 — Component benchmarks (runs immediately, before Strategy Engine, Analyst, or `bono-web`
   adapters land):**
   - **Wave 1A — Orchestrator benchmark (zero Rust blockers):** small standalone script calling
     Anthropic, OpenAI, and Google structured-JSON APIs side by side on identical frozen inputs: the
     **776** audited PostHog production turns (2026-11-04 to 2026-12-04, reproducible from
     `posthog.ai_events` excluding staging, `is_test_user`, and cohort `298244`) plus the private
     **1,524** recorded routing questions (`ENGINEER_V2.md:240`), paired with realistic situation
     headers (`fresh` / `stale` / `absent` brief, active alerts). Immediately validates Approach B's
     routing accuracy, p90 latency (`<= 0.7 s`), `ack` language compliance, and `wake_analyst`
     precision.
   - **Wave 1B — Non-strategy Easy & Hard benchmark (once the enriched `cmd_quick` lines are built
     in Rust):** extends `src/engineer/tool.rs`'s existing `#[ignore]` `skill_evals` harness (or
     drives it from the local direct-API multi-provider runner) against real local SQLite fixtures
     (`skill/evals/evals.json`, `scripts/generate_mock_telemetry.py`, cut recordings from
     `D:\LMUData\` via `scripts/cut_recording.py`, plus sampled PostHog turns) covering status,
     tyres, damage, corner coaching, car setup, rival pace, 50 Hz traces, `pit`, `schedule`,
     steering, and multilingual replies. Narrows Easy and Hard finalists early against `Haiku 5.5`
     `low`/`high` baselines in the same batch.
2. **Wave 2 — Full end-to-end v2 benchmark & held-out wrench gate (once Strategy Engine's
   `strategy_now` / `score_custom_plan` and Analyst's `brief_now` land on `engineer-v2`,
   coordinated with
   [Engineer v2: evaluation](t3-thread://v2/b7076ab4-717e-47e3-9f0c-b4d620022524/mcp:launch:9d4d7f952cf7d341df03a7872ea12b0c4696859943f1c1e6828263bb7216c261)):**
   - Feeds real `weather_now`, `strategy_now`, `brief_now` (`FRESH` and `STALE`), and real
     `score_custom_plan` execution through the actual parallel Orchestrator + Speculative Easy +
     Hard flow (3 repeats/case on finalists, interleaved side by side with `Haiku 5.5` `low` and
     `high` baselines).
   - Runs the private, pilot-owned **held-out wrench scenarios once** on the finalists (stored
     outside git so prompts and builders never see or tune on them, per `ENGINEER_V2.md:33-34` and
     `ENGINEER_V2_ANALYST.md:555-556`).
   - Multiplies measured per-call token costs by the production mix (`~78%` Easy / `~22%` Hard
     overall; `~82%` / `~18%` in Race) + aborted speculative Easy tokens + Analyst wakes/hour ->
     locks the production triplet and Bono Cloud tier pricing, then implements **only** the winning
     providers' adapters in `bono-web` (reusing the provider adapter + `model_price` infrastructure
     built for `/api/cloud/v1/analyst`).

#### Three-layer grading
Matches `skill/evals/README.md` and `ENGINEER_V2_ANALYST.md:564-580`:
1. **Automated hard checks:** TTFT, `ack` arrival time, total p50/p90 latency, exact USD from
   provider usage, Orchestrator false-Easy / false-Hard confusion matrix, valid `pit`/`schedule`
   calls, zero SQL/schema errors, reply-language match, and TTS formatting (no markdown or
   abbreviations, lap times >= 1 min in minutes and seconds).
2. **Rubric grading (`skill/evals/*.md` + sampled PostHog turns):** anonymised LLM judge calibrated
   against a human-graded subset (zero invented numbers, clean-first corner references, setup/ARB
   physics accuracy, brevity and completeness).
3. **Human final check:** blind review of the top 2–3 finalists plus the single run on the held-out
   wrench scenarios.

#### Candidate shortlists & targets
1. **Orchestrator** (structured JSON, zero/minimal thinking):
   - Candidates: `Claude Haiku 5.5` (`thinking: disabled`), `GPT-6 Luna` / `GPT-6.1 Terra`
     (`reasoning: none/minimal`), `Gemini 4 Hydrogen` / Flash-Lite (`thinking: 0/minimal`).
   - Targets: **p90 latency <= `0.7 s`** (finishes inside Easy's TTFT window), **~0% false-Easy rate
     on held-out wrenches** and **< 3% false-Easy on Hard evals**, high `wake_analyst` precision,
     100% `ack` language compliance (`<= 8` words).
2. **Easy** (streaming, enriched snapshot + `pit` + simple `schedule` + `escalate`):
   - Candidates: `Claude Haiku 5.5` (`thinking: disabled` vs `low`), `Gemini 4 Hydrogen`
     (`minimal`/`low`), `GPT-6.1 Terra` (`minimal`/`low`).
   - Targets: **p90 total reply <= `2.85 s`** (today's prod `Haiku 5.5` `low`), zero hallucinated
     numbers outside snapshot/`strategy_now`/`brief_now`, accurate `pit` & simple `schedule` calls,
     strict TTS & reply-language compliance, clean `escalate` fallback when fed a deliberately
     misrouted Hard turn.
3. **Hard** (streaming, full tools including `score_custom_plan` + derived & raw 50 Hz `sql`):
   - Candidates: `GPT-6.2 Sol` (`low`, `medium`), `Gemini 4 Neon` (`low`), `Gemini 4 Hydrogen`
     (`low`, `medium`), `GPT-6.1 Terra` (`low`, `medium`), with `Claude Haiku 5.5` (`high`) as
     baseline.
   - Targets: **graded accuracy >= `Haiku 5.5` `high`** (especially on wrenches, car setup/balance,
     corner coaching, and raw 50 Hz diagnostics), **median total reply <= `5 s`** (`ENGINEER_V2.md`),
     measured uncached USD/turn (since Hard calls are ~18–22% of traffic and often cache-cold).

#### End-to-end validation gate (for the Evaluation thread)
Run the winning `(Orchestrator, Easy, Hard)` triplet end-to-end through the real parallel-speculation
path against today's `Haiku 5.5` (`low` and `high`) baselines in the same batch:
- Combined p90 reply time <= `low` baseline;
- Hard median <= `5 s`;
- Graded accuracy >= `high` baseline across routine, hard, and held-out wrench cases;
- Measured USD / radio hour (combining Orchestrator + Easy + aborted speculative Easy + Hard +
  Analyst) feeds the Bono Cloud tier/pricing decision.

---

### 8. Module Layout & Threading *(my call)*

- **In `bono` (`src/engineer/`):**
  - `src/engineer/tool.rs` — extend `cmd_quick` with the 4 enriched snapshot additions (`TYRES`
    wear/brake temps, `LAPS` own + leader, explicit `DAMAGE & ENGINE` water/oil, plus `WEATHER_NOW`,
    `STRATEGY_NOW`, `BRIEF_NOW` readers behind short locks); expose `score_custom_plan` alongside
    existing `sql`/`track`/`schema` tool handlers.
  - `src/engineer/answer/` — new v2 client & turn runner (off the UI thread):
    - `transcript.rs` — compact provider-neutral cross-turn spoken transcript + briefing notes
      (replacing provider-coupled message history for v2).
    - `prompt.rs` — slim Easy prompt, Hard prompt, Orchestrator rules, and situation-header builder
      (splitting Easy's simple `schedule` schema from Hard's full schema).
    - `client.rs` — streaming SSE client for `POST /api/cloud/v1/answer` (reusing `bono_cloud.rs`
      bearer auth and shared `Lease`), handling `meta` (`wake_analyst`), `ack`, `text_delta`,
      `tool_calls` + `turn_state` continuations, and `Steer` injection.
  - `src/engineer.rs` & `src/engineer/acknowledgement.rs` — accept server-emitted `ack` events
    cleanly (cancelling the 2 s fallback timer and marking `State::Acknowledged` with no double-ack);
    forward `wake_analyst` to the Analyst worker; route `ScheduledTurn` through `mode: "scheduled"`.
- **In `bono-web` (`D:\Projects\bono-web`):**
  - `src/pages/api/cloud/v1/answer.ts` + `src/lib/cloud-answer.ts` — endpoint under `authenticated`,
    parallel Orchestrator + buffered Speculative Easy race, server-side `escalate` interception,
    abort-safe exact-usage settlement, HMAC-signed `turn_state`, and PostHog `$ai_generation` capture
    (`bono_cloud_orch`, `bono_cloud_easy`, `bono_cloud_hard`).
  - Provider adapters (`src/lib/cloud-provider-<name>.ts`, shared with `/api/cloud/v1/analyst` where
    the same provider wins) behind Cloudflare AI Gateway.

---

### 9. Changes to `ENGINEER_V2.md`

This design explicitly reopens and replaces three assumptions in `ENGINEER_V2.md`:
1. **Drop Jev routing** (System #5, *Non-goals*, and *Earlier findings*): replaced by the parallel
   zero-thinking LLM **Orchestrator + Speculative Easy** (Approach B), because Jev cannot extract
   arguments or emit `wake_analyst` and is field-order sensitive, while parallel speculation keeps
   zero routing latency on Easy turns.
2. **Drop the compiled-analysis catalogue** (System #5 & *Ownership rules*): replaced by **Option 1**
   — the enriched v2 snapshot (`cmd_quick` + tyre wear/brakes, own/leader laps, damage/engine temps,
   `weather_now`, `strategy_now`, `brief_now`) for Easy (~78% all / ~82% Race) and full Hard tools
   (`score_custom_plan`, derived + raw 50 Hz `sql`, `track`, `schema`, `pit`, full `schedule`) for
   the remaining ~22% (~18% Race).
3. **Drop separate "prepared answers after events"** (System #5): superseded by `strategy_now` and
   `brief_now`.
4. **Update the Answer Path row in the Connections table** to **Settled**, pointing to
   `ENGINEER_V2_ANSWER_PATH.md` (Orchestrator contract, Enriched v2 Snapshot with `STRATEGY`
   fallback, Easy & Hard tool lists, `POST /api/cloud/v1/answer` SSE protocol, `wake_analyst`
   output, `mode: "scheduled"`, and incoming actually-played proactive calls appended to the spoken
   transcript).

---

## Left to the builder

- **Exact prompt wording** for Orchestrator, Easy, and Hard (iterated on the dev/calibration split
  only, never on held-out wrenches).
- **Exact Orchestrator timeout constant** (starting default `1.5 s`), transcript window length
  (starting default `6–10` exchanges), and Hard tool-round cap (starting default `5` + wrap-up).
- **Exact SSE payload schema details & `turn_state` HMAC signing/TTL** (aligned with
  `bono-web`'s `/api/cloud/v1/analyst` implementation).
- **Exact byte/token estimation constants** for `CloudWallet` reservation holds (aligned with
  `/api/cloud/v1/analyst`) and the `speculative: true` hold-release path in `cloud-wallet-core.ts`.
- **Benchmark harness scripts** for running the Orchestrator, Easy, and Hard shortlists side by side
  on the 1,524 recorded questions, the 776 PostHog turns, `skill_evals`, and held-out wrenches.
- **Tests:**
  - Desktop unit tests: enriched `cmd_quick` snapshot formatting (all 4 additions + `STALE`/`ABSENT`
    brief handling); Easy simple-`schedule` schema rejecting `condition` triggers; `Acknowledgement`
    accepting a server `ack` without double-acking or firing the 2 s timer; `Steer` injection on
    Hard tool continuations vs next-turn queueing on Easy; `mode: "scheduled"` skipping acks and
    supporting `[SILENCE]`; `wake_analyst` forwarding to the Analyst urgent queue.
  - `bono-web` tests: parallel Orchestrator + buffered Speculative Easy (verifying zero Easy text or
    `pit`/`schedule` tool calls leak before Orchestrator resolves); Easy flush on `easy`; Easy abort
    + exact-usage settlement (never `conservative = true`) + immediate `ack` + Hard dispatch on
    `hard`; fail-safe to Hard on Orchestrator timeout/error; server-side `escalate` interception;
    HMAC-signed `turn_state` validation/expiry; PostHog span capture (`bono_cloud_orch`,
    `bono_cloud_easy`, `bono_cloud_hard`).
